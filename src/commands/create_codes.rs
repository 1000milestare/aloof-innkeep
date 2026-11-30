use crate::models::CalendarEvent;
use crate::tz::format_local;
use crate::{event_filter, google, models::Config, seam};

/// Format checkin/checkout as "YYYY-MM-DD HH:MM" local time for logging.
fn fmt_range(event: &CalendarEvent) -> String {
    format!(
        "{} → {}",
        format_local(&event.checkin, "%Y-%m-%d %H:%M"),
        format_local(&event.checkout, "%Y-%m-%d %H:%M"),
    )
}

pub async fn create_codes_command(
    config: &Config,
    dry_run: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("Creating smart lock codes from calendar");
    if dry_run {
        tracing::info!("DRY RUN MODE - No codes will be created");
    }

    if config.seam_api_key.is_empty() || config.seam_device_id.is_empty() {
        tracing::warn!("Seam API not configured - skipping code creation");
        return Ok(());
    }

    // Fetch events: already filtered to "reserved"/has-phone + today-or-later
    let google_client = google::GoogleCalendarClient::new(
        config.google_calendar_id.clone(),
        &config.google_service_account_json,
        &config.endpoints,
    )
    .await?;

    // Includes stays in progress, so a changed checkout time reaches their code.
    let events = google_client.list_code_events().await?;
    tracing::info!(
        "Processing {} bookable and in-progress events",
        events.len()
    );

    let seam_client = seam::SeamClient::new(
        config.seam_api_key.clone(),
        config.seam_device_id.clone(),
        &config.endpoints,
    );

    // One read of the device's codes for the whole run, instead of one per event.
    // If it fails we can't tell create from update for any event, so skip them all.
    let snapshot = match seam_client.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(e) => {
            crate::fail!("✗ Could not read existing codes, skipping all: {}", e);
            return Ok(());
        }
    };

    for (idx, event) in events.iter().enumerate() {
        let name = event.booking_id.as_deref().unwrap_or(&event.reservation_id);
        let label = format!("[Code {}/{}] {}", idx + 1, events.len(), name);

        tracing::debug!(
            "{} | gcal_id={} | checkin={} | phone={:?} | desc={:?}",
            label,
            event.reservation_id,
            format_local(&event.checkin, "%Y-%m-%d %H:%M"),
            event_filter::extract_phone(&event.description, &event.title),
            &event.description[..event.description.len().min(200)]
        );

        let phone = event_filter::extract_phone(&event.description, &event.title);

        let Some(code) = phone else {
            tracing::info!("{} - No phone found, skipping", label);
            continue;
        };

        // Read-only lookup, so it runs in dry-run too and the preview is accurate.
        // If we can't read the device state we don't know whether to create or
        // update, so skip this event rather than guess.
        let existing = snapshot.find(event);

        match seam::plan_code_action(existing.as_ref(), event, &code) {
            seam::CodeAction::Unchanged => {
                tracing::info!("{} - Code up to date, skipping", label);
            }

            seam::CodeAction::Create => {
                // A stay already underway with no code is not given a new one here.
                let today = chrono::Local::now().date_naive();
                if event.checkin.with_timezone(&chrono::Local).date_naive() < today {
                    tracing::warn!(
                        "{} - In progress with no code on device, not creating",
                        label
                    );
                    continue;
                }
                if dry_run {
                    tracing::info!(
                        "{} - Would create code: {} ({})",
                        label,
                        code,
                        fmt_range(event)
                    );
                    continue;
                }
                match seam_client.create_access_code(event, &code).await {
                    Ok(()) => tracing::info!(
                        "{} - ✓ Created code: {} ({})",
                        label,
                        code,
                        fmt_range(event)
                    ),
                    Err(e) => crate::fail!("{} - ✗ Failed: {}", label, e),
                }
            }

            seam::CodeAction::Update {
                access_code_id,
                new_code,
                new_times,
            } => {
                let times_note = match new_times {
                    Some(_) => format!("times -> {}", fmt_range(event)),
                    None => "times unchanged".to_string(),
                };
                let code_note = match &new_code {
                    Some(c) => format!("PIN -> {}", c),
                    None => "PIN unchanged".to_string(),
                };

                if dry_run {
                    tracing::info!(
                        "{} - Would update code ({}, {})",
                        label,
                        code_note,
                        times_note
                    );
                    continue;
                }
                match seam_client
                    .update_access_code(&access_code_id, new_code.as_deref(), new_times)
                    .await
                {
                    Ok(()) => {
                        tracing::info!("{} - ✓ Updated code ({}, {})", label, code_note, times_note)
                    }
                    Err(e) => crate::fail!("{} - ✗ Update failed: {}", label, e),
                }
            }
        }
    }

    tracing::info!("✓ Code creation complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_shows_checkin_and_checkout_in_local_time() {
        use chrono::TimeZone;
        let event = CalendarEvent {
            title: String::new(),
            description: String::new(),
            checkin: chrono::Utc.with_ymd_and_hms(2026, 7, 4, 22, 0, 0).unwrap(),
            checkout: chrono::Utc.with_ymd_and_hms(2026, 7, 6, 17, 0, 0).unwrap(),
            reservation_id: String::new(),
            booking_id: None,
        };
        assert_eq!(fmt_range(&event), "2026-07-04 15:00 → 2026-07-06 10:00");
    }
}

#[cfg(test)]
mod mock_tests {
    use super::create_codes_command;
    use crate::test_support::{
        calendar_item, config, mock_google_token, mock_list_events, service_account_json,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PHONE: &str = "Phone Number (Last 4 Digits): 1234";
    const FUTURE_START: &str = "2999-01-10T15:00:00-08:00";
    const FUTURE_END: &str = "2999-01-12T10:00:00-08:00";

    /// Google config pointing at the mock, with a service account the mock accepts.
    fn cfg(server: &MockServer) -> crate::models::Config {
        let mut c = config(server);
        c.google_service_account_json = service_account_json();
        c
    }

    async fn setup(server: &MockServer, items: serde_json::Value) {
        mock_google_token(server).await;
        mock_list_events(server, items).await;
    }

    fn seam_list(codes: serde_json::Value) -> Mock {
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "access_codes": codes })),
            )
    }

    #[tokio::test]
    async fn creates_a_code_for_a_new_reservation() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMNEWCODE",
                "Reserved - x",
                PHONE,
                FUTURE_START,
                FUTURE_END
            )]),
        )
        .await;
        seam_list(serde_json::json!([])).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/access_codes/create"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        create_codes_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn an_up_to_date_code_is_left_alone() {
        let server = MockServer::start().await;
        let title = "Reserved - x";
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMSAMECODE",
                title,
                PHONE,
                FUTURE_START,
                FUTURE_END
            )]),
        )
        .await;
        let event = crate::test_support::booking("HMSAMECODE");
        seam_list(serde_json::json!([{
            "access_code_id": "ac-same",
            "name": "HMSAMECODE",
            "code": "1234",
            "starts_at": event.checkin.to_rfc3339(),
            "ends_at": event.checkout.to_rfc3339(),
        }]))
        .mount(&server)
        .await;
        // No create or update mock: either call would return 404 and fail the run.
        create_codes_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_changed_pin_or_time_updates_the_existing_code() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMUPD",
                "Reserved - x",
                PHONE,
                FUTURE_START,
                FUTURE_END
            )]),
        )
        .await;
        seam_list(serde_json::json!([{
            "access_code_id": "ac-upd",
            "name": "HMUPD",
            "code": "0000",
            "starts_at": "2999-01-10T20:00:00Z",
            "ends_at": "2999-01-12T18:00:00Z",
        }]))
        .mount(&server)
        .await;
        Mock::given(method("POST"))
            .and(path("/access_codes/update"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        create_codes_command(&cfg(&server), false).await.unwrap();
    }

    async fn update_mock(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/access_codes/update"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_pin_change_alone_leaves_the_times_unchanged() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMPINONLY",
                "Reserved - x",
                PHONE,
                FUTURE_START,
                FUTURE_END
            )]),
        )
        .await;
        seam_list(serde_json::json!([{
            "access_code_id": "ac-pin", "name": "HMPINONLY", "code": "0000",
            "starts_at": "2999-01-10T23:00:00Z", "ends_at": "2999-01-12T18:00:00Z",
        }]))
        .mount(&server)
        .await;
        update_mock(&server).await;
        create_codes_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_time_change_alone_leaves_the_pin_unchanged() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMTIMEONLY",
                "Reserved - x",
                PHONE,
                FUTURE_START,
                FUTURE_END
            )]),
        )
        .await;
        seam_list(serde_json::json!([{
            "access_code_id": "ac-time", "name": "HMTIMEONLY", "code": "1234",
            "starts_at": "2999-01-10T20:00:00Z", "ends_at": "2999-01-12T18:00:00Z",
        }]))
        .mount(&server)
        .await;
        update_mock(&server).await;
        create_codes_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn dry_run_reports_what_would_change_without_writing() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([
                calendar_item("HMDRYNEW", "Reserved - x", PHONE, FUTURE_START, FUTURE_END),
                calendar_item("HMDRYUPD", "Reserved - x", PHONE, FUTURE_START, FUTURE_END),
            ]),
        )
        .await;
        seam_list(serde_json::json!([{
            "access_code_id": "ac-d", "name": "HMDRYUPD", "code": "0000",
            "starts_at": "2000-01-01T00:00:00Z", "ends_at": "2000-01-02T00:00:00Z",
        }]))
        .mount(&server)
        .await;
        // Writes would hit these mocks; dry run must not call them.
        Mock::given(method("POST"))
            .and(path("/access_codes/create"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/access_codes/update"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        create_codes_command(&cfg(&server), true).await.unwrap();
    }

    #[tokio::test]
    async fn a_stay_in_progress_with_no_code_is_not_given_one() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMLATE",
                "Reserved - x",
                PHONE,
                "2000-01-01T15:00:00-08:00",
                FUTURE_END
            )]),
        )
        .await;
        seam_list(serde_json::json!([])).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/access_codes/create"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        create_codes_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn events_without_a_phone_are_skipped() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMNOPHONE",
                "Reserved - x",
                "no number",
                FUTURE_START,
                FUTURE_END
            )]),
        )
        .await;
        seam_list(serde_json::json!([])).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/access_codes/create"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        create_codes_command(&cfg(&server), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_device_read_skips_every_event_and_counts_a_failure() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([calendar_item(
                "HMREAD",
                "Reserved - x",
                PHONE,
                FUTURE_START,
                FUTURE_END
            )]),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        create_codes_command(&cfg(&server), false).await.unwrap();
        assert!(crate::logger::failure_count() > before);
    }

    #[tokio::test]
    async fn failed_create_and_update_writes_are_counted_not_fatal() {
        let server = MockServer::start().await;
        setup(
            &server,
            serde_json::json!([
                calendar_item("HMFAILC", "Reserved - x", PHONE, FUTURE_START, FUTURE_END),
                calendar_item("HMFAILU", "Reserved - x", PHONE, FUTURE_START, FUTURE_END),
            ]),
        )
        .await;
        seam_list(serde_json::json!([{
            "access_code_id": "ac-f", "name": "HMFAILU", "code": "0000",
            "starts_at": "2000-01-01T00:00:00Z", "ends_at": "2000-01-02T00:00:00Z",
        }]))
        .mount(&server)
        .await;
        Mock::given(method("POST"))
            .and(path("/access_codes/create"))
            .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/access_codes/update"))
            .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        let before = crate::logger::failure_count();
        create_codes_command(&cfg(&server), false).await.unwrap();
        assert!(crate::logger::failure_count() >= before + 2);
    }

    #[tokio::test]
    async fn a_failed_event_listing_is_an_error() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        assert!(create_codes_command(&cfg(&server), false).await.is_err());
    }

    #[tokio::test]
    async fn returns_early_when_seam_is_not_configured() {
        let server = MockServer::start().await;
        let mut c = cfg(&server);
        c.seam_api_key.clear();
        create_codes_command(&c, false).await.unwrap();
    }
}
