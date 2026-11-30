//! Read-only comparison of every code on the lock against the calendar.

use crate::tz::format_local;
use crate::{google, models::Config, seam};

fn fmt_dt(dt: Option<chrono::DateTime<chrono::Utc>>) -> String {
    dt.map(|d| format_local(&d, "%Y-%m-%d %H:%M"))
        .unwrap_or_else(|| "-".to_string())
}

pub async fn seam_audit_command(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("Starting Seam audit — read-only lock code check");

    if config.seam_api_key.is_empty() || config.seam_device_id.is_empty() {
        return Err("Seam API not configured (SEAM_API_KEY / SEAM_DEVICE_ID)".into());
    }

    let google_client = google::GoogleCalendarClient::new(
        config.google_calendar_id.clone(),
        &config.google_service_account_json,
        &config.endpoints,
    )
    .await?;
    let events = google_client.list_bookable_events().await?;

    let seam_client = seam::SeamClient::new(
        config.seam_api_key.clone(),
        config.seam_device_id.clone(),
        &config.endpoints,
    );
    let codes = seam_client.list_codes().await?;

    tracing::info!(
        "Calendar: {} bookable events | Device: {} codes",
        events.len(),
        codes.len()
    );

    let report = seam::audit_codes(&events, &codes, chrono::Utc::now());

    for e in &report.in_sync {
        tracing::info!(
            "OK: {}",
            e.booking_id.as_deref().unwrap_or(&e.reservation_id)
        );
    }
    for e in &report.needs_create {
        tracing::warn!(
            "MISSING CODE: {} ({} → {})",
            e.booking_id.as_deref().unwrap_or(&e.reservation_id),
            fmt_dt(Some(e.checkin)),
            fmt_dt(Some(e.checkout))
        );
    }
    for d in &report.needs_update {
        tracing::warn!(
            "DRIFTED CODE: {} | PIN {} | window {}",
            d.event
                .booking_id
                .as_deref()
                .unwrap_or(&d.event.reservation_id),
            if d.pin_differs { "differs" } else { "ok" },
            if d.window_differs { "differs" } else { "ok" },
        );
    }
    for e in &report.no_phone {
        tracing::info!(
            "NO PHONE (cannot derive a code): {}",
            e.booking_id.as_deref().unwrap_or(&e.reservation_id)
        );
    }
    for c in &report.orphans {
        tracing::warn!(
            "ORPHAN CODE (no calendar event, not started — likely cancelled): {} ({} → {})",
            c.name.as_deref().unwrap_or("?"),
            fmt_dt(c.starts_at),
            fmt_dt(c.ends_at)
        );
    }
    for c in &report.in_progress {
        tracing::info!(
            "In progress (no future calendar event): {} ({} → {})",
            c.name.as_deref().unwrap_or("?"),
            fmt_dt(c.starts_at),
            fmt_dt(c.ends_at)
        );
    }
    for c in &report.unmanaged {
        tracing::info!(
            "Unmanaged code (no name or no window, ignored): {}",
            c.name.as_deref().unwrap_or("(unnamed)")
        );
    }

    let issues = report.issue_count();
    if issues == 0 {
        tracing::info!("✓ Seam audit passed — lock matches calendar");
    } else {
        tracing::warn!(
            "✗ Seam audit found {} issue(s): {} missing, {} drifted, {} orphan. `create-codes` fixes missing/drifted; `cancel` removes orphans for cancelled reservations.",
            issues,
            report.needs_create.len(),
            report.needs_update.len(),
            report.orphans.len()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_time_is_shown_as_a_dash() {
        assert_eq!(fmt_dt(None), "-");
    }
}

#[cfg(test)]
mod mock_tests {
    use super::seam_audit_command;
    use crate::test_support::{
        calendar_item, config, mock_google_token, mock_list_events, service_account_json,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const START: &str = "2999-01-10T15:00:00-08:00";
    const END: &str = "2999-01-12T10:00:00-08:00";

    fn cfg(server: &MockServer) -> crate::models::Config {
        let mut c = config(server);
        c.google_service_account_json = service_account_json();
        c
    }

    fn event(id: &str, desc: &str) -> serde_json::Value {
        calendar_item(id, "Reserved - Guest", desc, START, END)
    }

    async fn codes(server: &MockServer, list: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "access_codes": list })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn reports_every_kind_of_lock_code_discrepancy() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        let with_phone = "Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMSEAMOK1\nPhone Number (Last 4 Digits): 1234";
        mock_list_events(
            &server,
            serde_json::json!([
                event("evt-ok", with_phone),
                event("evt-miss", "Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMSEAMMS1\nPhone Number (Last 4 Digits): 5678"),
                event("evt-drift", "Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMSEAMDR1\nPhone Number (Last 4 Digits): 1234"),
                event("evt-nophone", "Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMSEAMNP1"),
            ]),
        )
        .await;
        codes(
            &server,
            serde_json::json!([
                { "access_code_id": "a1", "name": "HMSEAMOK1", "code": "1234", "starts_at": START, "ends_at": END },
                { "access_code_id": "a2", "name": "HMSEAMDR1", "code": "9999", "starts_at": START, "ends_at": END },
                { "access_code_id": "a3", "name": "HMORPHAN1", "code": "1111", "starts_at": "2999-02-01T00:00:00Z", "ends_at": "2999-02-03T00:00:00Z" },
                { "access_code_id": "a4", "name": "HMINPROG", "code": "2222", "starts_at": "2000-01-01T00:00:00Z", "ends_at": "2999-02-03T00:00:00Z" },
                { "access_code_id": "a5", "code": "3333" },
            ]),
        )
        .await;
        seam_audit_command(&cfg(&server)).await.unwrap();
    }

    #[tokio::test]
    async fn a_clean_device_passes() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_list_events(&server, serde_json::json!([])).await;
        codes(&server, serde_json::json!([])).await;
        seam_audit_command(&cfg(&server)).await.unwrap();
    }

    #[tokio::test]
    async fn needs_seam_configured_and_both_reads_to_succeed() {
        let server = MockServer::start().await;
        let mut c = cfg(&server);
        c.seam_device_id.clear();
        assert!(seam_audit_command(&c).await.is_err());

        let server = MockServer::start().await;
        mock_google_token(&server).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        assert!(seam_audit_command(&cfg(&server)).await.is_err());

        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_list_events(&server, serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        assert!(seam_audit_command(&cfg(&server)).await.is_err());
    }
}
