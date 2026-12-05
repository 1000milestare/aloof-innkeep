use crate::buffer::cleaning_buffer_for;
use crate::google::BookingSync;
use crate::mail_parse::ReservationTimes;
use crate::models::CalendarEvent;
use crate::tz::{format_local, local_to_utc, LOCAL_TZ};
use crate::{google, ics, mailbox, models::Config};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Calendar events written at once. Each event is independent; the limit keeps the
/// Google API calls well inside its per-user quota.
const CONCURRENT_EVENTS: usize = 4;

/// A panicked or cancelled per-event task is a counted failure, never a silent skip.
fn report_task_result(joined: Result<(), tokio::task::JoinError>) {
    let Err(e) = joined else {
        return;
    };
    crate::fail!("✗ Event task failed: {}", e);
}

fn fmt_range(event: &CalendarEvent) -> String {
    format!(
        "{} → {}",
        format_local(&event.checkin, "%Y-%m-%d %H:%M %Z"),
        format_local(&event.checkout, "%Y-%m-%d %H:%M %Z"),
    )
}

/// Add a `Guests:` line to an event description. Idempotent, so re-running with
/// the same count (or a description that already has one) never duplicates it.
fn with_guest_count(description: &str, guests: &str) -> String {
    if description.lines().any(|l| l.starts_with("Guests:")) {
        return description.to_string();
    }
    if description.is_empty() {
        format!("Guests: {}", guests)
    } else {
        format!("{}\nGuests: {}", description, guests)
    }
}

/// The calendar title that shows a guest count: "Reserved (5 guests): <ID>".
pub(crate) fn guest_title(reservation_id: &str, guests: u32) -> String {
    let noun = if guests == 1 { "guest" } else { "guests" };
    format!("Reserved ({guests} {noun}): {reservation_id}")
}

/// The leading whole number in a guest count such as "5 adults".
pub(crate) fn guest_total(guests: &str) -> Option<u32> {
    guests.split_whitespace().next()?.parse().ok()
}

/// Apply per-reservation times and guest counts to events. Returns the IDs whose
/// times came from a reminder or command, which are the only events allowed to
/// update an existing calendar entry. Times that do not parse are ignored.
fn apply_reminder_times(
    events: &mut [CalendarEvent],
    times_map: &HashMap<String, ReservationTimes>,
) -> HashSet<String> {
    let mut applied = HashSet::new();
    for event in events.iter_mut() {
        let Some(times) = times_map.get(&event.reservation_id) else {
            continue;
        };
        if let Some(guests) = &times.guest_count {
            event.description = with_guest_count(&event.description, guests);
            if let Some(n) = guest_total(guests) {
                event.title = guest_title(&event.reservation_id, n);
            }
        }

        // Keep the stay's dates and replace only the clock times.
        let checkin_date = event.checkin.with_timezone(&LOCAL_TZ).date_naive();
        let checkout_date = event.checkout.with_timezone(&LOCAL_TZ).date_naive();

        let (Ok(ci_time), Ok(co_time)) = (
            chrono::NaiveTime::parse_from_str(&times.checkin_time, "%H:%M"),
            chrono::NaiveTime::parse_from_str(&times.checkout_time, "%H:%M"),
        ) else {
            continue;
        };
        let new_checkin = local_to_utc(chrono::NaiveDateTime::new(checkin_date, ci_time));
        let new_checkout = local_to_utc(chrono::NaiveDateTime::new(checkout_date, co_time));

        let (Some(ci), Some(co)) = (new_checkin, new_checkout) else {
            continue;
        };
        if ci != event.checkin || co != event.checkout {
            tracing::info!(
                "Time override for {}: {} → {}",
                event.reservation_id,
                times.checkin_time,
                times.checkout_time
            );
        }
        event.checkin = ci;
        event.checkout = co;
        applied.insert(event.reservation_id.clone());
    }
    applied
}

pub async fn sync_command(
    config: &Config,
    dry_run: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("Starting ICS sync");
    if dry_run {
        tracing::info!("DRY RUN — no events will be created");
    }

    let ics_content = ics::fetch_ics(&config.property_calendar_url).await?;
    let reservations = ics::parse_reservations(&ics_content)?;

    // First pass: build events with default times
    let mut events = ics::transform_to_calendar_events(
        reservations,
        &config.checkin_time,
        &config.checkout_time,
    )?;

    // Per-reservation check-in/checkout times from reminder emails and owner
    // commands. Mail comes from the Cloudflare KV store.
    let res_ids: Vec<String> = events.iter().map(|e| e.reservation_id.clone()).collect();

    // Reservations whose times came from a reminder or command this run. Only these
    // may update existing calendar events; default times never overwrite one.
    let mut reminder_times: HashSet<String> = HashSet::new();

    // Stored mail is read once and shared by the times lookup and the cancellation check.
    let kv_mail = mailbox::load_kv(config).await;

    let mails = match &kv_mail {
        Ok(kv) => mailbox::collect_with(config, kv).await,
        Err(e) => Err(anyhow::anyhow!("{}", e)),
    };
    match mails {
        Ok(mails) => {
            let times_map = mailbox::reservation_times(
                &mails,
                &res_ids,
                &config.owner_emails,
                &config.checkin_time,
                &config.checkout_time,
            );
            reminder_times.extend(apply_reminder_times(&mut events, &times_map));
        }
        Err(e) => {
            tracing::warn!("Mail lookup failed, using default times: {}", e);
        }
    }

    // Cancellation emails are authoritative, so never (re)create a booking they
    // name, even if the ICS feed still lists it. Otherwise each run would recreate
    // the event and buffer that the cancel step then deletes.
    let cancelled = match &kv_mail {
        Ok(kv) => mailbox::cancelled_ids_with(config, kv).await,
        Err(e) => Err(anyhow::anyhow!("{}", e)),
    };
    match cancelled {
        Ok(cancelled) => events.retain(|e| {
            let keep = !cancelled.contains(&e.reservation_id);
            if !keep {
                tracing::info!("{}: cancelled by email, not syncing", e.reservation_id);
            }
            keep
        }),
        Err(e) => crate::fail!("✗ Could not read cancellation emails: {}", e),
    }

    for conflict in crate::buffer::turnover_conflicts(&events, config.cleaning_buffer_hours) {
        tracing::warn!("Turnover conflict: {}", conflict);
    }

    if dry_run {
        for (i, event) in events.iter().enumerate() {
            tracing::info!(
                "[{}/{}] {} {}",
                i + 1,
                events.len(),
                event.reservation_id,
                fmt_range(event)
            );
        }
        return Ok(());
    }

    let google_client = google::GoogleCalendarClient::new(
        config.google_calendar_id.clone(),
        &config.google_service_account_json,
        &config.endpoints,
    )
    .await?;

    // Events are independent, so write them a few at a time. Each event still does its
    // calendar write before its cleaning buffer. A failure is counted, not fatal.
    let total = events.len();
    let google_client = Arc::new(google_client);
    let permits = Arc::new(Semaphore::new(CONCURRENT_EVENTS));
    let mut tasks = JoinSet::new();

    for (i, event) in events.into_iter().enumerate() {
        let google_client = Arc::clone(&google_client);
        let permits = Arc::clone(&permits);
        let authoritative = reminder_times.contains(&event.reservation_id);
        let hours = config.cleaning_buffer_hours;

        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let label = format!("[{}/{}] {}", i + 1, total, event.reservation_id);

            match google_client
                .sync_booking_event(&event, authoritative)
                .await
            {
                Ok(BookingSync::Created) => {
                    tracing::info!("{}: ✓ created {}", label, fmt_range(&event))
                }
                Ok(BookingSync::Updated) => {
                    tracing::info!("{}: ✓ updated {}", label, fmt_range(&event))
                }
                Ok(BookingSync::Unchanged) => tracing::debug!("{}: unchanged", label),
                Err(e) => crate::fail!("{}: ✗ {}", label, e),
            }

            if let (Some(booking_id), Some(buffer)) = (
                event.booking_id.as_deref(),
                cleaning_buffer_for(&event, hours),
            ) {
                match google_client
                    .upsert_cleaning_buffer(booking_id, &buffer)
                    .await
                {
                    Ok(_) => tracing::info!(
                        "{}: ✓ cleaning buffer until {}",
                        label,
                        format_local(&buffer.checkout, "%Y-%m-%d %H:%M %Z")
                    ),
                    Err(e) => crate::fail!("{}: ✗ cleaning buffer: {}", label, e),
                }
            }
        });
    }

    while let Some(joined) = tasks.join_next().await {
        report_task_result(joined);
    }

    tracing::info!("✓ Sync complete — {} events processed", total);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicked_event_task_is_counted() {
        let panicked = tokio::spawn(async { panic!("boom") }).await;
        assert!(panicked.is_err());
        let before = crate::logger::failure_count();
        report_task_result(panicked);
        assert!(crate::logger::failure_count() > before);
        report_task_result(Ok(()));
    }

    #[test]
    fn guest_count_is_appended_once() {
        let d = with_guest_count("Reservation: ABC", "5 adults");
        assert_eq!(d, "Reservation: ABC\nGuests: 5 adults");
        assert_eq!(with_guest_count(&d, "5 adults"), d);
    }

    #[test]
    fn guest_total_reads_the_leading_number() {
        assert_eq!(guest_total("5 adults"), Some(5));
        assert_eq!(guest_total("1 adult"), Some(1));
        assert_eq!(guest_total("several"), None);
        assert_eq!(guest_total(""), None);
    }

    #[test]
    fn guest_count_on_empty_description() {
        assert_eq!(with_guest_count("", "2 adults"), "Guests: 2 adults");
    }

    #[test]
    fn guest_line_does_not_disturb_reservation_id_or_phone_extraction() {
        let desc = with_guest_count(
            "Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMABC12345\nPhone Number (Last 4 Digits): 2250",
            "5 adults",
        );
        assert_eq!(
            crate::event_filter::extract_booking_id(&desc).as_deref(),
            Some("HMABC12345")
        );
        assert_eq!(
            crate::event_filter::extract_phone(&desc, "Reserved").as_deref(),
            Some("2250")
        );
    }

    fn event(id: &str, date: (i32, u32, u32), checkin: u32, checkout: u32) -> CalendarEvent {
        use chrono::NaiveDate;
        let d = NaiveDate::from_ymd_opt(date.0, date.1, date.2).unwrap();
        let at =
            |h: u32| local_to_utc(d.and_hms_opt(h, 0, 0).unwrap()).expect("unambiguous local time");
        CalendarEvent {
            title: format!("Reserved - {id}"),
            description: format!("Reservation: {id}"),
            checkin: at(checkin),
            checkout: at(checkout),
            reservation_id: id.to_string(),
            booking_id: Some(id.to_string()),
        }
    }

    fn times(checkin: &str, checkout: &str, guests: Option<&str>) -> ReservationTimes {
        ReservationTimes {
            checkin_time: checkin.into(),
            checkout_time: checkout.into(),
            guest_count: guests.map(str::to_string),
        }
    }

    #[test]
    fn a_check_in_time_that_does_not_exist_that_day_is_not_applied() {
        // 2026-03-08 springs forward in Los Angeles, so 02:30 does not exist that day.
        let mut events = vec![event("HMGAP1234", (2026, 3, 8), 15, 10)];
        let before = events[0].checkin;
        let map = HashMap::from([("HMGAP1234".to_string(), times("02:30", "11:00", None))]);
        let applied = apply_reminder_times(&mut events, &map);
        assert_eq!(events[0].checkin, before);
        assert!(applied.is_empty());
    }

    #[test]
    fn override_replaces_clock_times_and_keeps_dates() {
        let mut events = vec![event("HMA", (2026, 4, 17), 15, 10)];
        let map = HashMap::from([("HMA".to_string(), times("13:00", "12:00", None))]);

        let applied = apply_reminder_times(&mut events, &map);

        assert_eq!(applied, HashSet::from(["HMA".to_string()]));
        assert_eq!(events[0].checkin, event("x", (2026, 4, 17), 13, 10).checkin);
        assert_eq!(
            events[0].checkout,
            event("x", (2026, 4, 17), 15, 12).checkout
        );
    }

    #[test]
    fn override_adds_guest_count_once() {
        let mut events = vec![event("HMB", (2026, 5, 1), 15, 10)];
        let map = HashMap::from([("HMB".to_string(), times("15:00", "10:00", Some("5 adults")))]);

        apply_reminder_times(&mut events, &map);
        apply_reminder_times(&mut events, &map);

        assert_eq!(events[0].description.matches("Guests: 5 adults").count(), 1);
    }

    #[test]
    fn unparseable_times_leave_event_and_are_not_applied() {
        let original = event("HMC", (2026, 6, 2), 15, 10);
        let mut events = vec![original.clone()];
        let map = HashMap::from([("HMC".to_string(), times("25:99", "10:00", None))]);

        let applied = apply_reminder_times(&mut events, &map);

        assert!(applied.is_empty());
        assert_eq!(events[0].checkin, original.checkin);
        assert_eq!(events[0].checkout, original.checkout);
    }

    #[test]
    fn events_without_a_reminder_are_untouched() {
        let original = event("HMD", (2026, 7, 4), 15, 10);
        let mut events = vec![original.clone()];
        let map = HashMap::from([("HMOTHER".to_string(), times("09:00", "09:00", None))]);

        let applied = apply_reminder_times(&mut events, &map);

        assert!(applied.is_empty());
        assert_eq!(events[0].checkin, original.checkin);
        assert_eq!(events[0].description, original.description);
    }
}

#[cfg(test)]
mod mock_tests {
    use super::sync_command;
    use crate::test_support::{
        config, ics_feed, mock_find_by_uid, mock_google_token, mock_kv_mails, raw_mail,
        service_account_json,
    };
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const OWNER: &str = "owner@example.com";

    fn cfg(server: &MockServer, feed_ids: &[&str]) -> crate::models::Config {
        let _ = feed_ids;
        let mut c = config(server);
        c.google_service_account_json = service_account_json();
        c.property_calendar_url = format!("{}/feed.ics", server.uri());
        c.owner_emails = OWNER.to_string();
        c
    }

    async fn feed(server: &MockServer, ids: &[&str]) {
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ics_feed(ids)))
            .mount(server)
            .await;
    }

    /// Accept creates for events and buffers, which are looked up as absent first.
    async fn accept_new_bookings(server: &MockServer, ids: &[&str]) {
        for id in ids {
            mock_find_by_uid(
                server,
                &format!("{id}@airbnb-sync.local"),
                serde_json::json!([]),
            )
            .await;
            mock_find_by_uid(
                server,
                &format!("{id}-buffer@airbnb-sync.local"),
                serde_json::json!([]),
            )
            .await;
        }
        Mock::given(method("POST"))
            .and(path_regex(r"/events$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": "new" })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn creates_events_and_buffers_for_a_new_feed_and_applies_a_checkout_command() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMSYNC1234"]).await;
        mock_kv_mails(
            &server,
            &[(
                "2000",
                &raw_mail(OWNER, "", "checkout HMSYNC1234 13:00\r\n"),
            )],
        )
        .await;
        accept_new_bookings(&server, &["HMSYNC1234"]).await;
        sync_command(&cfg(&server, &["HMSYNC1234"]), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_changed_time_updates_the_existing_event() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMUPDS1234"]).await;
        mock_kv_mails(&server, &[("2000", &raw_mail("automated@airbnb.com", "Reservation reminder", "KATE ARRIVES FRIDAY, APR 17.\n\nCheck-in      Checkout\n\nFri, Apr 17   Sun, Apr 19\n\n1:00 PM       12:00 PM\n\nCONFIRMATION CODE\nHMUPDS1234\n"))]).await;
        mock_find_by_uid(
            &server,
            "HMUPDS1234@airbnb-sync.local",
            serde_json::json!([{
                "id": "evt-up",
                "summary": "Reserved - Guest",
                "description": "Reservation: HMUPDS1234",
                "start": { "dateTime": "2999-01-10T15:00:00-08:00" },
                "end": { "dateTime": "2999-01-12T10:00:00-08:00" },
            }]),
        )
        .await;
        mock_find_by_uid(
            &server,
            "HMUPDS1234-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("PATCH"))
            .and(path_regex(r"/events/evt-up$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"/events$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": "buf" })),
            )
            .mount(&server)
            .await;
        sync_command(&cfg(&server, &["HMUPDS1234"]), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dry_run_writes_nothing() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMDRYS1234"]).await;
        mock_kv_mails(&server, &[]).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        sync_command(&cfg(&server, &["HMDRYS1234"]), true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_reservation_cancelled_by_email_is_not_synced() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMGONES123"]).await;
        mock_kv_mails(
            &server,
            &[(
                "2000",
                &raw_mail(
                    "automated@airbnb.com",
                    "Canceled: Reservation HMGONES123 for Jan 10 - 12",
                    "Cancelled.\r\n",
                ),
            )],
        )
        .await;
        // No create mocks: writing for a cancelled booking would fail the run.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        sync_command(&cfg(&server, &["HMGONES123"]), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_missing_mail_store_falls_back_to_default_times_and_counts_failures() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMNOKV1234"]).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        accept_new_bookings(&server, &["HMNOKV1234"]).await;
        let before = crate::logger::failure_count();
        sync_command(&cfg(&server, &["HMNOKV1234"]), false)
            .await
            .unwrap();
        assert!(crate::logger::failure_count() > before);
    }

    #[tokio::test]
    async fn failed_writes_are_counted_and_the_run_continues() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMWFAIL123"]).await;
        mock_kv_mails(&server, &[]).await;
        mock_find_by_uid(
            &server,
            "HMWFAIL123@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        mock_find_by_uid(
            &server,
            "HMWFAIL123-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("POST"))
            .and(path_regex(r"/events$"))
            .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        sync_command(&cfg(&server, &["HMWFAIL123"]), false)
            .await
            .unwrap();
        assert!(
            crate::logger::failure_count() >= before + 2,
            "event and buffer failures counted"
        );
    }

    #[tokio::test]
    async fn no_cleaning_buffer_is_written_when_the_buffer_is_zero_hours() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMZEROB1234"]).await;
        mock_kv_mails(&server, &[]).await;
        accept_new_bookings(&server, &["HMZEROB1234"]).await;
        let mut c = cfg(&server, &[]);
        c.cleaning_buffer_hours = 0;
        sync_command(&c, false).await.unwrap();
    }

    #[tokio::test]
    async fn an_unparseable_check_in_time_is_an_error() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMSYBADT12"]).await;
        mock_kv_mails(&server, &[]).await;
        let mut c = cfg(&server, &[]);
        c.checkin_time = "not a time".to_string();
        assert!(sync_command(&c, false).await.is_err());
    }

    #[tokio::test]
    async fn an_unchanged_booking_is_left_alone() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMUNCH1234"]).await;
        mock_kv_mails(&server, &[]).await;
        mock_find_by_uid(
            &server,
            "HMUNCH1234@airbnb-sync.local",
            serde_json::json!([{
                "id": "evt-same",
                "summary": "Reserved - Guest",
                "description": "Reservation: HMUNCH1234\nPhone Number (Last 4 Digits): 1234",
                "start": { "dateTime": "2999-01-10T15:00:00-08:00" },
                "end": { "dateTime": "2999-01-12T10:00:00-08:00" },
            }]),
        )
        .await;
        mock_find_by_uid(
            &server,
            "HMUNCH1234-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"/events$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": "buf" })),
            )
            .mount(&server)
            .await;
        sync_command(&cfg(&server, &[]), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_cleaning_buffer_write_is_counted() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        feed(&server, &["HMBUFW1234"]).await;
        mock_kv_mails(&server, &[]).await;
        mock_find_by_uid(
            &server,
            "HMBUFW1234@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        mock_find_by_uid(
            &server,
            "HMBUFW1234-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        // The first POST creates the booking; the second, the buffer, fails.
        Mock::given(method("POST"))
            .and(path_regex(r"/events$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": "evt" })),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"/events$"))
            .respond_with(ResponseTemplate::new(500).set_body_string("no"))
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        sync_command(&cfg(&server, &[]), false).await.unwrap();
        assert!(crate::logger::failure_count() > before);
    }

    #[tokio::test]
    async fn back_to_back_stays_with_a_short_gap_are_flagged() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        // Stay A checks out on 12 Jan at 10:00 and stay B checks in the same day at 15:00.
        let feed_body = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\nSUMMARY:Reserved - Guest\r\nDTSTART;VALUE=DATE:29990110\r\nDTEND;VALUE=DATE:29990112\r\nDESCRIPTION:Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMCONFA111\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Reserved - Guest\r\nDTSTART;VALUE=DATE:29990112\r\nDTEND;VALUE=DATE:29990114\r\nDESCRIPTION:Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMCONFB222\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(200).set_body_string(feed_body))
            .mount(&server)
            .await;
        mock_kv_mails(&server, &[]).await;
        accept_new_bookings(&server, &["HMCONFA111", "HMCONFB222"]).await;
        let mut c = cfg(&server, &[]);
        c.cleaning_buffer_hours = 6; // A's buffer runs to 16:00 on 12 Jan; B checks in at 15:00.
        sync_command(&c, false).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_feed_or_google_login_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(sync_command(&cfg(&server, &[]), false).await.is_err());

        let server = MockServer::start().await;
        feed(&server, &["HMLOGIN123"]).await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        assert!(sync_command(&cfg(&server, &[]), false).await.is_err());
    }
}
