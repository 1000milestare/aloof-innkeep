use crate::reconcile::reconcile;
use crate::tz::format_local;
use crate::{google, ics, models::Config};

fn fmt_dt(dt: &chrono::DateTime<chrono::Utc>) -> String {
    format_local(dt, "%Y-%m-%d %H:%M")
}

pub async fn audit_command(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("Starting audit — read-only calendar sync check");

    // 1. Fetch and parse ICS (source of truth)
    let ics_content = ics::fetch_ics(&config.property_calendar_url).await?;
    let reservations = ics::parse_reservations(&ics_content)?;
    let expected = ics::transform_to_calendar_events(
        reservations,
        &config.checkin_time,
        &config.checkout_time,
    )?;

    tracing::info!("ICS: {} reservations", expected.len());

    // 2. Fetch Google Calendar events
    let google_client = google::GoogleCalendarClient::new(
        config.google_calendar_id.clone(),
        &config.google_service_account_json,
        &config.endpoints,
    )
    .await?;
    let gcal_events = google_client.list_bookable_events().await?;

    tracing::info!("Google Calendar: {} bookable events", gcal_events.len());

    // 3. Reconcile (shared with `fix-times`, so the two never disagree)
    let report = reconcile(&expected, &gcal_events);

    for event in &report.ok {
        tracing::info!(
            "OK: {} ({} → {})",
            event.reservation_id,
            fmt_dt(&event.checkin),
            fmt_dt(&event.checkout)
        );
    }

    for event in &report.missing {
        tracing::warn!(
            "MISSING in Google Calendar: {} ({} → {})",
            event.reservation_id,
            fmt_dt(&event.checkin),
            fmt_dt(&event.checkout)
        );
    }

    for m in &report.mismatched {
        tracing::warn!(
            "TIME MISMATCH: {} | ICS: {} → {} | GCal: {} → {}",
            m.reservation_id,
            fmt_dt(&m.expected.checkin),
            fmt_dt(&m.expected.checkout),
            fmt_dt(&m.actual.checkin),
            fmt_dt(&m.actual.checkout),
        );
    }

    for event in &report.extra {
        tracing::warn!(
            "EXTRA in Google Calendar (not in ICS): {} \"{}\" ({} → {})",
            event.booking_id.as_deref().unwrap_or(&event.reservation_id),
            event.title,
            fmt_dt(&event.checkin),
            fmt_dt(&event.checkout),
        );
    }

    // 4. Summary
    let issues = report.issue_count();
    if issues == 0 {
        tracing::info!(
            "✓ Audit passed — all {} reservations in sync",
            expected.len()
        );
    } else {
        tracing::warn!(
            "✗ Audit found {} issue(s) across {} reservations ({} missing, {} mismatched, {} extra). Run `fix-times` to correct mismatches.",
            issues,
            expected.len(),
            report.missing.len(),
            report.mismatched.len(),
            report.extra.len(),
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_times_are_shown_in_local_time() {
        use chrono::TimeZone;
        let winter = chrono::Utc
            .with_ymd_and_hms(2026, 1, 15, 23, 30, 0)
            .unwrap();
        assert_eq!(fmt_dt(&winter), "2026-01-15 15:30");
    }
}

#[cfg(test)]
mod mock_tests {
    use super::audit_command;
    use crate::test_support::{
        calendar_item, config, ics_feed, mock_google_token, mock_list_events, service_account_json,
    };
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const START: &str = "2999-01-10T15:00:00-08:00";
    const END: &str = "2999-01-12T10:00:00-08:00";

    fn cfg(server: &MockServer) -> crate::models::Config {
        let mut c = config(server);
        c.google_service_account_json = service_account_json();
        c.property_calendar_url = format!("{}/feed.ics", server.uri());
        c
    }

    /// A calendar entry for the reservation with this ID, as sync would have written it.
    fn gcal(reservation_id: &str, start: &str, end: &str) -> serde_json::Value {
        calendar_item(
            &format!("evt-{reservation_id}"),
            "Reserved - Guest",
            &format!("Reservation URL: https://www.airbnb.com/hosting/reservations/details/{reservation_id}\nPhone Number (Last 4 Digits): 1234"),
            start,
            end,
        )
    }

    async fn setup(server: &MockServer, feed_ids: &[&str], events: Vec<serde_json::Value>) {
        mock_google_token(server).await;
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ics_feed(feed_ids)))
            .mount(server)
            .await;
        mock_list_events(server, serde_json::Value::Array(events)).await;
    }

    #[tokio::test]
    async fn passes_when_every_reservation_matches() {
        let server = MockServer::start().await;
        setup(
            &server,
            &["HMAUDOK123"],
            vec![gcal("HMAUDOK123", START, END)],
        )
        .await;
        audit_command(&cfg(&server)).await.unwrap();
    }

    #[tokio::test]
    async fn reports_missing_mismatched_and_extra_events() {
        let server = MockServer::start().await;
        setup(
            &server,
            &["HMAUDMIS1", "HMAUDMIS2"],
            vec![
                gcal("HMAUDMIS1", "2999-01-10T13:00:00-08:00", END), // time differs from the feed
                gcal("HMAUDEXTRA", START, END),                      // not in the feed at all
            ],
        )
        .await;
        audit_command(&cfg(&server)).await.unwrap();
    }

    #[tokio::test]
    async fn an_unparseable_check_in_time_is_an_error() {
        let server = MockServer::start().await;
        setup(&server, &["HMAUDTIME12"], vec![]).await;
        let mut c = cfg(&server);
        c.checkin_time = "not a time".to_string();
        assert!(audit_command(&c).await.is_err());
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
        assert!(audit_command(&cfg(&server)).await.is_err());

        let server = MockServer::start().await;
        mock_google_token(&server).await;
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ics_feed(&["HMAUDX1234"])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/events$"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        assert!(audit_command(&cfg(&server)).await.is_err());
    }
}
