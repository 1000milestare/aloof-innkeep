//! Read-only report: for each upcoming booking, whether a guest count is known
//! and whether its calendar title already shows it. Changes nothing.

use crate::commands::sync::{guest_title, guest_total};
use crate::{google, mailbox, models::Config};

/// The Airbnb reservation code for a calendar event, falling back to its event ID.
fn key(event: &crate::models::CalendarEvent) -> &str {
    event.booking_id.as_deref().unwrap_or(&event.reservation_id)
}

/// How one booking's title compares with the guest count we know for it.
fn status(title: &str, reservation_id: &str, guests: Option<u32>) -> &'static str {
    match guests {
        None => "no guest count",
        Some(n) if guest_title(reservation_id, n) == title => "titled",
        Some(_) => "NEEDS TITLE",
    }
}

pub async fn title_report_command(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    let client = google::GoogleCalendarClient::new(
        config.google_calendar_id.clone(),
        &config.google_service_account_json,
        &config.endpoints,
    )
    .await?;
    let events = client.list_bookable_events().await?;

    let kv = mailbox::load_kv(config).await?;
    let mails = mailbox::collect_with(config, &kv).await?;
    // Mail and titles are keyed by the Airbnb reservation code, not the calendar's event ID.
    let ids: Vec<String> = events.iter().map(|e| key(e).to_string()).collect();
    let times = mailbox::reservation_times(
        &mails,
        &ids,
        &config.owner_emails,
        &config.checkin_time,
        &config.checkout_time,
    );

    let mut needs_title = 0;
    for event in &events {
        let guests = times
            .get(key(event))
            .and_then(|t| t.guest_count.as_deref())
            .and_then(guest_total);
        let state = status(&event.title, key(event), guests);
        if state == "NEEDS TITLE" {
            needs_title += 1;
        }
        println!(
            "{} | {} | {} | {}",
            key(event),
            event.checkin.format("%Y-%m-%d"),
            state,
            event.title
        );
    }
    println!("{} bookings, {} need a title", events.len(), needs_title);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        config, mock_google_token, mock_kv_mails, mock_list_events, service_account_json,
    };
    use wiremock::MockServer;

    #[test]
    fn the_airbnb_code_is_the_key_when_present() {
        let mut e = crate::test_support::booking("HMKEY00001");
        e.reservation_id = "_calendar-event-id".into();
        assert_eq!(key(&e), "HMKEY00001");
        e.booking_id = None;
        assert_eq!(key(&e), "_calendar-event-id");
    }

    #[test]
    fn status_covers_every_case() {
        assert_eq!(status("Reserved: HMX1", "HMX1", None), "no guest count");
        assert_eq!(
            status("Reserved (5 guests): HMX1", "HMX1", Some(5)),
            "titled"
        );
        assert_eq!(status("Reserved: HMX1", "HMX1", Some(5)), "NEEDS TITLE");
    }

    #[tokio::test]
    async fn reports_bookings_without_writing_anything() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_list_events(
            &server,
            serde_json::json!([{
                "id": "evt-1",
                "summary": "Reserved: HMRPT00001",
                "description": "Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMRPT00001",
                "start": { "dateTime": "2999-01-10T15:00:00-08:00" },
                "end": { "dateTime": "2999-01-12T10:00:00-08:00" },
            }]),
        )
        .await;
        mock_kv_mails(&server, &[]).await;
        let mut c = config(&server);
        c.google_service_account_json = service_account_json();
        title_report_command(&c).await.unwrap();
    }
}
