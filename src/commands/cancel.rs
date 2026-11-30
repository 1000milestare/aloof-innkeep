//! Remove calendar events and lock codes for cancelled reservations.
//!
//! A reservation counts as cancelled when either:
//! - platform cancellation emails name it (the source of truth), or
//! - it has dropped out of the ICS feed (`plan_cancellations`).
//!
//! Safety:
//! - only calendar events carrying a booking ID are candidates, and
//!   only stays starting today or later (list_bookable_events enforces this)
//! - only the lock code named after that same reservation is deleted; other
//!   codes on the device (owner, cleaner) are never touched
//! - the code is deleted first; if that fails the calendar event is kept so the
//!   next run retries
//! - the feed path is refused on an empty feed or a large batch; email-confirmed
//!   cancellations are not subject to that cap

use crate::models::CalendarEvent;
use crate::reconcile::plan_cancellations;
use crate::tz::format_local;
use crate::{google, ics, mailbox, models::Config, seam};
use std::collections::HashSet;

pub async fn cancel_command(
    config: &Config,
    dry_run: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("Checking for cancelled reservations");
    if dry_run {
        tracing::info!("DRY RUN MODE - nothing will be deleted");
    }

    let ics_content = ics::fetch_ics(&config.property_calendar_url).await?;
    let reservations = ics::parse_reservations(&ics_content)?;
    let expected = ics::transform_to_calendar_events(
        reservations,
        &config.checkin_time,
        &config.checkout_time,
    )?;

    let google_client = google::GoogleCalendarClient::new(
        config.google_calendar_id.clone(),
        &config.google_service_account_json,
        &config.endpoints,
    )
    .await?;
    let gcal_events = google_client.list_bookable_events().await?;

    // Feed-based cancellations. A refused guard (empty feed, too many) only stops
    // this path; email-confirmed cancellations below are still processed.
    let mut cancelled: Vec<&CalendarEvent> = match plan_cancellations(&expected, &gcal_events) {
        Ok(c) => c,
        Err(guard) => {
            crate::fail!("✗ Feed-based cancellations skipped: {}", guard);
            Vec::new()
        }
    };
    let mut seen: HashSet<String> = cancelled
        .iter()
        .filter_map(|e| e.booking_id.clone())
        .collect();

    // Cancellation emails are the source of truth (there is no booking platform API). Only
    // calendar events are candidates, and list_bookable_events has already dropped
    // stays that started before today, so this only acts on today-or-later stays.
    match mailbox::cancelled_ids(config).await {
        Ok(codes) => {
            for event in &gcal_events {
                let Some(bid) = event.booking_id.as_deref() else {
                    continue;
                };
                if codes.contains(bid) && seen.insert(bid.to_string()) {
                    tracing::info!("{} - cancellation confirmed by email", bid);
                    cancelled.push(event);
                }
            }
        }
        Err(e) => crate::fail!("✗ Could not read cancellation emails: {}", e),
    }

    if cancelled.is_empty() {
        tracing::info!("✓ No cancellations");
        return Ok(());
    }

    let seam_client = if config.seam_api_key.is_empty() || config.seam_device_id.is_empty() {
        tracing::warn!("Seam not configured - only calendar events will be removed");
        None
    } else {
        Some(seam::SeamClient::new(
            config.seam_api_key.clone(),
            config.seam_device_id.clone(),
            &config.endpoints,
        ))
    };

    for event in cancelled {
        let name = event.booking_id.as_deref().unwrap_or(&event.reservation_id);
        let when = format!(
            "{} → {}",
            format_local(&event.checkin, "%Y-%m-%d %H:%M"),
            format_local(&event.checkout, "%Y-%m-%d %H:%M"),
        );

        let mut code_ok = true;
        if let Some(seam_client) = &seam_client {
            match seam_client.find_existing_code(event).await {
                Ok(Some(code)) => {
                    if dry_run {
                        tracing::info!("{} - Would delete lock code ({})", name, when);
                    } else {
                        match seam_client.delete_access_code(&code.access_code_id).await {
                            Ok(()) => tracing::info!("{} - ✓ Deleted lock code", name),
                            Err(e) => {
                                crate::fail!("{} - ✗ Could not delete lock code: {}", name, e);
                                code_ok = false;
                            }
                        }
                    }
                }
                Ok(None) => tracing::info!("{} - No lock code on device", name),
                Err(e) => {
                    crate::fail!("{} - ✗ Could not read lock codes: {}", name, e);
                    code_ok = false;
                }
            }
        }

        if !code_ok {
            tracing::warn!("{} - Keeping calendar event so the next run retries", name);
            continue;
        }

        // Every cancelled event has a booking ID (plan_cancellations and the email
        // match both require one), so `name` is that ID.
        // Buffer goes first: if it can't be removed we keep the booking,
        // so the next run still sees the cancellation and retries.
        if dry_run {
            tracing::info!("{} - Would delete cleaning buffer", name);
        } else if let Err(e) = google_client.delete_cleaning_buffer(name).await {
            crate::fail!("{} - ✗ Could not delete cleaning buffer: {}", name, e);
            tracing::warn!("{} - Keeping calendar event so the next run retries", name);
            continue;
        } else {
            tracing::info!("{} - ✓ Deleted cleaning buffer", name);
        }

        if dry_run {
            tracing::info!("{} - Would delete calendar event ({})", name, when);
            continue;
        }
        match google_client.delete_event(&event.reservation_id).await {
            Ok(()) => tracing::info!("{} - ✓ Deleted calendar event ({})", name, when),
            Err(e) => crate::fail!("{} - ✗ Could not delete calendar event: {}", name, e),
        }
    }

    Ok(())
}

#[cfg(test)]
mod mock_tests {
    use super::cancel_command;
    use crate::test_support::{
        calendar_item, config, mock_find_by_uid, mock_google_token, mock_list_events,
        service_account_json,
    };
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PHONE: &str = "Phone Number (Last 4 Digits): 1234";
    const START: &str = "2999-01-10T15:00:00-08:00";
    const END: &str = "2999-01-12T10:00:00-08:00";
    const CANCEL_MAIL_RAW: &str = "From: Airbnb <automated@airbnb.com>\r\nSubject: Canceled: Reservation HMMAIL12345 for Jan 10 - 12\r\n\r\nCancelled.\r\n";

    /// An ICS feed listing the given reservation IDs as reserved stays.
    fn feed(ids: &[&str]) -> String {
        let mut s = String::from("BEGIN:VCALENDAR\r\n");
        for id in ids {
            s.push_str(&format!(
                "BEGIN:VEVENT\r\nSUMMARY:Reserved - Guest\r\nDTSTART;VALUE=DATE:29990110\r\nDTEND;VALUE=DATE:29990112\r\nDESCRIPTION:Reservation URL: https://www.airbnb.com/hosting/reservations/details/{id}\r\nEND:VEVENT\r\n"
            ));
        }
        s.push_str("END:VCALENDAR\r\n");
        s
    }

    /// A calendar event for a reservation, as Google lists it.
    fn gcal(event_id: &str, booking_id: &str) -> serde_json::Value {
        calendar_item(
            event_id,
            "Reserved - Guest",
            &format!("Reservation URL: https://www.airbnb.com/hosting/reservations/details/{booking_id}\n{PHONE}"),
            START,
            END,
        )
    }

    async fn mock_feed(server: &MockServer, body: String) {
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(server)
            .await;
    }

    async fn mock_kv(server: &MockServer, with_cancel_mail: bool) {
        let keys = if with_cancel_mail {
            serde_json::json!([{ "name": "mail:1000:x" }])
        } else {
            serde_json::json!([])
        };
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "result": keys, "result_info": { "cursor": "" } }),
            ))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/values/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(CANCEL_MAIL_RAW))
            .mount(server)
            .await;
    }

    /// A Seam device with one code named for the booking.
    async fn mock_seam_code(server: &MockServer, booking: &str) {
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_codes": [{ "access_code_id": format!("ac-{booking}"), "name": booking, "code": "1111" }]
            })))
            .mount(server)
            .await;
    }

    /// A Seam device with no codes, so cancellation goes straight to the calendar steps.
    async fn mock_seam_empty(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "access_codes": [] })),
            )
            .mount(server)
            .await;
    }

    /// A config whose ICS feed, Google, Seam and KV all point at the mock server.
    fn cfg(server: &MockServer) -> crate::models::Config {
        let mut c = config(server);
        c.google_service_account_json = service_account_json();
        c.property_calendar_url = format!("{}/feed.ics", server.uri());
        c
    }

    async fn base(server: &MockServer, feed_ids: &[&str], calendar: Vec<serde_json::Value>) {
        mock_google_token(server).await;
        mock_feed(server, feed(feed_ids)).await;
        mock_list_events(server, serde_json::Value::Array(calendar)).await;
        mock_kv(server, false).await;
    }

    #[tokio::test]
    async fn nothing_is_cancelled_when_feed_and_calendar_agree() {
        let server = MockServer::start().await;
        base(
            &server,
            &["HMKEEP1234"],
            vec![gcal("evt-keep", "HMKEEP1234")],
        )
        .await;
        cancel_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_reservation_dropped_from_the_feed_is_removed_everywhere() {
        let server = MockServer::start().await;
        base(
            &server,
            &["HMOTHER123"],
            vec![
                gcal("evt-drop", "HMDROP1234"),
                gcal("evt-other", "HMOTHER123"),
            ],
        )
        .await;
        mock_seam_code(&server, "HMDROP1234").await;
        Mock::given(method("POST"))
            .and(path("/access_codes/delete"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        mock_find_by_uid(
            &server,
            "HMDROP1234-buffer@airbnb-sync.local",
            serde_json::json!([{ "id": "buf-drop" }]),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/buf-drop$"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/evt-drop$"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        cancel_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_cancellation_email_removes_a_reservation_still_in_the_feed() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_feed(&server, feed(&["HMOTHER123"])).await;
        mock_list_events(
            &server,
            serde_json::json!([
                gcal("evt-mail", "HMMAIL12345"),
                gcal("evt-other", "HMOTHER123")
            ]),
        )
        .await;
        mock_kv(&server, true).await;
        mock_seam_code(&server, "HMMAIL12345").await;
        Mock::given(method("POST"))
            .and(path("/access_codes/delete"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        mock_find_by_uid(
            &server,
            "HMMAIL12345-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/evt-mail$"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        cancel_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn dry_run_deletes_nothing() {
        let server = MockServer::start().await;
        base(
            &server,
            &["HMOTHER123"],
            vec![
                gcal("evt-dry", "HMDRY12345"),
                gcal("evt-other", "HMOTHER123"),
            ],
        )
        .await;
        mock_seam_code(&server, "HMDRY12345").await;
        Mock::given(method("POST"))
            .and(path("/access_codes/delete"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        cancel_command(&cfg(&server), true).await.unwrap();
    }

    #[tokio::test]
    async fn without_seam_only_the_calendar_entries_are_removed() {
        let server = MockServer::start().await;
        base(
            &server,
            &["HMOTHER123"],
            vec![
                gcal("evt-nos", "HMNOSEAM12"),
                gcal("evt-other", "HMOTHER123"),
            ],
        )
        .await;
        mock_find_by_uid(
            &server,
            "HMNOSEAM12-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/evt-nos$"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut c = cfg(&server);
        c.seam_api_key.clear();
        cancel_command(&c, false).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_code_read_or_delete_keeps_the_calendar_entry_for_retry() {
        // Code read fails.
        let server = MockServer::start().await;
        base(
            &server,
            &["HMOTHER123"],
            vec![gcal("evt-r", "HMREADF123"), gcal("evt-o", "HMOTHER123")],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        cancel_command(&cfg(&server), false).await.unwrap();
        assert!(crate::logger::failure_count() > before);

        // Code delete fails.
        let server = MockServer::start().await;
        base(
            &server,
            &["HMOTHER123"],
            vec![gcal("evt-d", "HMDELF1234"), gcal("evt-o", "HMOTHER123")],
        )
        .await;
        mock_seam_code(&server, "HMDELF1234").await;
        Mock::given(method("POST"))
            .and(path("/access_codes/delete"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        cancel_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_buffer_delete_keeps_the_calendar_entry_for_retry() {
        let server = MockServer::start().await;
        base(
            &server,
            &["HMOTHER123"],
            vec![gcal("evt-b", "HMBUFF1234"), gcal("evt-o", "HMOTHER123")],
        )
        .await;
        mock_seam_empty(&server).await;
        mock_find_by_uid(
            &server,
            "HMBUFF1234-buffer@airbnb-sync.local",
            serde_json::json!([{ "id": "buf-x" }]),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/buf-x$"))
            .respond_with(ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/evt-b$"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        cancel_command(&cfg(&server), false).await.unwrap();
        assert!(crate::logger::failure_count() > before);
    }

    #[tokio::test]
    async fn a_failed_calendar_delete_is_counted() {
        let server = MockServer::start().await;
        base(
            &server,
            &["HMOTHER123"],
            vec![gcal("evt-c", "HMCALF1234"), gcal("evt-o", "HMOTHER123")],
        )
        .await;
        mock_seam_empty(&server).await;
        mock_find_by_uid(
            &server,
            "HMCALF1234-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/evt-c$"))
            .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        cancel_command(&cfg(&server), false).await.unwrap();
        assert!(crate::logger::failure_count() > before);
    }

    #[tokio::test]
    async fn an_event_without_a_booking_id_is_never_cancelled_by_email() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_feed(&server, feed(&["HMOTHER123"])).await;
        let no_booking = calendar_item("evt-nb", "Reserved - Guest", PHONE, START, END);
        mock_list_events(
            &server,
            serde_json::json!([no_booking, gcal("evt-o", "HMOTHER123")]),
        )
        .await;
        mock_kv(&server, true).await;
        // No delete mock: an unmatched DELETE would fail the run.
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        cancel_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn an_empty_feed_refuses_feed_cancellations_but_email_still_applies() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_feed(&server, feed(&[])).await;
        mock_list_events(&server, serde_json::json!([gcal("evt-e", "HMMAIL12345")])).await;
        mock_kv(&server, true).await;
        mock_seam_code(&server, "HMMAIL12345").await;
        Mock::given(method("POST"))
            .and(path("/access_codes/delete"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        mock_find_by_uid(
            &server,
            "HMMAIL12345-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/evt-e$"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        cancel_command(&cfg(&server), false).await.unwrap();
        assert!(
            crate::logger::failure_count() > before,
            "refused feed path is reported"
        );
    }

    #[tokio::test]
    async fn a_failed_cancellation_email_read_is_counted() {
        // Built without `base`, whose healthy KV mock would match first.
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_feed(&server, feed(&["HMOTHER123"])).await;
        mock_list_events(&server, serde_json::json!([gcal("evt-o", "HMOTHER123")])).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        cancel_command(&cfg(&server), false).await.unwrap();
        assert!(crate::logger::failure_count() > before);
    }

    #[tokio::test]
    async fn an_unparseable_check_in_time_is_an_error() {
        let server = MockServer::start().await;
        base(&server, &["HMOTHER123"], vec![]).await;
        let mut c = cfg(&server);
        c.checkin_time = "not a time".to_string();
        assert!(cancel_command(&c, false).await.is_err());
    }

    #[tokio::test]
    async fn a_failed_feed_or_calendar_read_is_an_error() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(cancel_command(&cfg(&server), false).await.is_err());

        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_feed(&server, feed(&["HMOTHER123"])).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/events$"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        assert!(cancel_command(&cfg(&server), false).await.is_err());
    }
}
