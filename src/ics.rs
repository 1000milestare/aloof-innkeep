use crate::models::{CalendarEvent, IcsReservation};
use crate::tz::local_to_utc;
use anyhow::{anyhow, Result};
use chrono::{NaiveDate, NaiveTime};
use regex::Regex;

pub async fn fetch_ics(url: &str) -> Result<String> {
    tracing::info!("Fetching ICS from: {}", url);
    let client = reqwest::Client::new();
    let response = client.get(url).send().await?;
    if !response.status().is_success() {
        return Err(anyhow!("Failed to fetch ICS: {}", response.status()));
    }
    let content = response.text().await?;
    tracing::info!("Fetched ICS ({} bytes)", content.len());
    Ok(content)
}

pub fn parse_reservations(ics_content: &str) -> Result<Vec<IcsReservation>> {
    let mut reservations = Vec::new();
    let lines: Vec<&str> = ics_content.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        if lines[i] == "BEGIN:VEVENT" {
            let mut event_lines = Vec::new();
            i += 1;
            while i < lines.len() && lines[i] != "END:VEVENT" {
                event_lines.push(lines[i]);
                i += 1;
            }
            if let Ok(res) = parse_vevent(&event_lines) {
                reservations.push(res);
            }
        }
        i += 1;
    }

    tracing::info!("Parsed {} reservations from ICS", reservations.len());
    Ok(reservations)
}

fn parse_vevent(lines: &[&str]) -> Result<IcsReservation> {
    let mut summary = String::new();
    let mut dtstart = String::new();
    let mut dtend = String::new();
    let mut description = String::new();

    for line in lines {
        if line.starts_with("SUMMARY:") {
            summary = line.strip_prefix("SUMMARY:").unwrap_or("").to_string();
        } else if line.starts_with("DTSTART") {
            dtstart = extract_date(line);
        } else if line.starts_with("DTEND") {
            dtend = extract_date(line);
        } else if line.starts_with("DESCRIPTION:") {
            description = line.strip_prefix("DESCRIPTION:").unwrap_or("").to_string();
        } else if line.starts_with(' ') && !description.is_empty() {
            description.push_str(line.trim());
        }
    }

    if !summary.contains("Reserved") {
        return Err(anyhow!("Not a reserved event"));
    }

    let id_regex = Regex::new(r"details/([A-Z0-9]+)")?;
    let reservation_id = id_regex
        .captures(&description)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| anyhow!("No reservation ID found"))?;

    let url_regex = Regex::new(r"(https://\S+/hosting/reservations/details/[A-Z0-9]+)")?;
    let reservation_url = url_regex
        .captures(&description)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string());

    let phone_regex = Regex::new(r"Phone Number \(Last 4 Digits\): (\d{4})")?;
    let phone_last_4 = phone_regex
        .captures(&description)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string());

    let checkin = NaiveDate::parse_from_str(&dtstart, "%Y%m%d")?;
    let checkout = NaiveDate::parse_from_str(&dtend, "%Y%m%d")?;

    Ok(IcsReservation {
        reservation_id,
        checkin_date: checkin,
        checkout_date: checkout,
        reservation_url,
        phone_last_4,
    })
}

fn extract_date(line: &str) -> String {
    line.find(':')
        .map(|i| line[i + 1..].to_string())
        .unwrap_or_default()
}

pub fn transform_to_calendar_events(
    reservations: Vec<IcsReservation>,
    checkin_time: &str,
    checkout_time: &str,
) -> Result<Vec<CalendarEvent>> {
    let checkin_time_parsed = NaiveTime::parse_from_str(checkin_time, "%H:%M")?;
    let checkout_time_parsed = NaiveTime::parse_from_str(checkout_time, "%H:%M")?;
    let mut events = Vec::new();

    for res in &reservations {
        let checkin_naive = chrono::NaiveDateTime::new(res.checkin_date, checkin_time_parsed);
        let checkout_naive = chrono::NaiveDateTime::new(res.checkout_date, checkout_time_parsed);

        let checkin = local_to_utc(checkin_naive)
            .ok_or_else(|| anyhow!("Invalid or ambiguous checkin datetime (DST transition)"))?;
        let checkout = local_to_utc(checkout_naive)
            .ok_or_else(|| anyhow!("Invalid or ambiguous checkout datetime (DST transition)"))?;

        let mut description = format!("Reservation: {}", res.reservation_id);
        if let Some(url) = &res.reservation_url {
            description.push_str(&format!("\n\nReservation URL: {}", url));
        }
        if let Some(phone) = &res.phone_last_4 {
            description.push_str(&format!("\nPhone (Last 4): {}", phone));
        }

        events.push(CalendarEvent {
            title: format!("Reserved: {}", res.reservation_id),
            description,
            checkin,
            checkout,
            reservation_id: res.reservation_id.clone(),
            booking_id: Some(res.reservation_id.clone()),
        });
    }

    tracing::info!(
        "Transformed {} reservations to calendar events",
        reservations.len()
    );
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, TimeZone, Utc};

    fn reservation(id: &str, checkin: NaiveDate, checkout: NaiveDate) -> IcsReservation {
        IcsReservation {
            reservation_id: id.to_string(),
            checkin_date: checkin,
            checkout_date: checkout,
            reservation_url: None,
            phone_last_4: None,
        }
    }

    #[test]
    fn standard_time_checkin_is_not_an_hour_early() {
        // Regression test for the DST bug: a reservation checking in
        // during PST (standard time, UTC-8) used to be converted with a
        // hardcoded UTC-7 offset, landing an hour early.
        let checkin_date = NaiveDate::from_ymd_opt(2026, 11, 2).unwrap();
        let checkout_date = NaiveDate::from_ymd_opt(2026, 11, 5).unwrap();
        let reservations = vec![reservation("ABC123", checkin_date, checkout_date)];

        let events = transform_to_calendar_events(reservations, "15:00", "10:00").unwrap();
        assert_eq!(events.len(), 1);

        // 15:00 PST (UTC-8) on Nov 2, 2026 is 23:00 UTC, not 22:00 UTC.
        assert_eq!(
            events[0].checkin,
            Utc.with_ymd_and_hms(2026, 11, 2, 23, 0, 0).unwrap()
        );
        // 10:00 PST (UTC-8) on Nov 5, 2026 is 18:00 UTC.
        assert_eq!(
            events[0].checkout,
            Utc.with_ymd_and_hms(2026, 11, 5, 18, 0, 0).unwrap()
        );
    }

    #[test]
    fn daylight_time_checkin_uses_utc_minus_7() {
        let checkin_date = NaiveDate::from_ymd_opt(2026, 7, 15).unwrap();
        let checkout_date = NaiveDate::from_ymd_opt(2026, 7, 18).unwrap();
        let reservations = vec![reservation("XYZ789", checkin_date, checkout_date)];

        let events = transform_to_calendar_events(reservations, "15:00", "10:00").unwrap();
        assert_eq!(events.len(), 1);

        // 15:00 PDT (UTC-7) on Jul 15, 2026 is 22:00 UTC.
        assert_eq!(
            events[0].checkin,
            Utc.with_ymd_and_hms(2026, 7, 15, 22, 0, 0).unwrap()
        );
        // 10:00 PDT (UTC-7) on Jul 18, 2026 is 17:00 UTC.
        assert_eq!(
            events[0].checkout,
            Utc.with_ymd_and_hms(2026, 7, 18, 17, 0, 0).unwrap()
        );
    }

    #[test]
    fn straddles_the_fall_back_dst_boundary() {
        // Checkin before the Nov 1, 2026 fall-back (still PDT), checkout
        // after it (now PST) — makes sure each leg uses its own correct
        // offset rather than one offset for the whole reservation.
        let checkin_date = NaiveDate::from_ymd_opt(2026, 10, 30).unwrap();
        let checkout_date = NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let reservations = vec![reservation("STRADDLE1", checkin_date, checkout_date)];

        let events = transform_to_calendar_events(reservations, "15:00", "10:00").unwrap();
        assert_eq!(events.len(), 1);

        // Checkin: Oct 30 is still PDT (UTC-7).
        assert_eq!(
            events[0].checkin,
            Utc.with_ymd_and_hms(2026, 10, 30, 22, 0, 0).unwrap()
        );
        // Checkout: Nov 3 is PST (UTC-8).
        assert_eq!(
            events[0].checkout,
            Utc.with_ymd_and_hms(2026, 11, 3, 18, 0, 0).unwrap()
        );
    }

    #[test]
    fn multiple_reservations_are_each_converted_independently() {
        let reservations = vec![
            reservation(
                "WINTER1",
                NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
                NaiveDate::from_ymd_opt(2026, 1, 13).unwrap(),
            ),
            reservation(
                "SUMMER1",
                NaiveDate::from_ymd_opt(2026, 8, 10).unwrap(),
                NaiveDate::from_ymd_opt(2026, 8, 13).unwrap(),
            ),
        ];

        let events = transform_to_calendar_events(reservations, "15:00", "10:00").unwrap();
        assert_eq!(events.len(), 2);

        // January: PST, UTC-8.
        assert_eq!(
            events[0].checkin,
            Utc.with_ymd_and_hms(2026, 1, 10, 23, 0, 0).unwrap()
        );
        // August: PDT, UTC-7.
        assert_eq!(
            events[1].checkin,
            Utc.with_ymd_and_hms(2026, 8, 10, 22, 0, 0).unwrap()
        );
    }
}

#[cfg(test)]
mod fetch_tests {
    use super::fetch_ics;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn fetches_the_feed_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n"),
            )
            .mount(&server)
            .await;
        let body = fetch_ics(&server.uri()).await.unwrap();
        assert!(body.starts_with("BEGIN:VCALENDAR"));
    }

    #[tokio::test]
    async fn a_failed_fetch_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = fetch_ics(&server.uri()).await.unwrap_err();
        assert!(err.to_string().contains("Failed to fetch ICS"), "{err}");
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    fn feed(events: &str) -> String {
        format!("BEGIN:VCALENDAR\r\n{events}END:VCALENDAR\r\n")
    }

    #[test]
    fn folded_description_lines_are_joined_before_the_id_is_read() {
        // UID is a property the parser ignores, so it exercises the "other line" path.
        let body = feed("BEGIN:VEVENT\r\nUID:fold-test\r\nSUMMARY:Reserved - Guest\r\nDTSTART;VALUE=DATE:29990110\r\nDTEND;VALUE=DATE:29990112\r\nDESCRIPTION:Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMFOLD12\r\n 34\r\nEND:VEVENT\r\n");
        let parsed = parse_reservations(&body).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].reservation_id, "HMFOLD1234");
    }

    #[test]
    fn events_that_are_not_reservations_are_skipped() {
        let body = feed("BEGIN:VEVENT\r\nSUMMARY:Blocked\r\nDTSTART;VALUE=DATE:29990110\r\nDTEND;VALUE=DATE:29990112\r\nDESCRIPTION:Owner block\r\nEND:VEVENT\r\n");
        assert!(parse_reservations(&body).unwrap().is_empty());
    }

    #[test]
    fn the_phone_line_is_carried_into_the_calendar_description() {
        let body = feed("BEGIN:VEVENT\r\nSUMMARY:Reserved - Guest\r\nDTSTART;VALUE=DATE:29990110\r\nDTEND;VALUE=DATE:29990112\r\nDESCRIPTION:Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMPHONE123\\nPhone Number (Last 4 Digits): 4321\r\nEND:VEVENT\r\n");
        let parsed = parse_reservations(&body).unwrap();
        let events = transform_to_calendar_events(parsed, "15:00", "10:00").unwrap();
        assert!(events[0].description.contains("Phone (Last 4): 4321"));
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;

    fn event_lines(start: &str, end: &str, description: &str) -> Vec<String> {
        vec![
            "SUMMARY:Reserved - Guest".to_string(),
            format!("DTSTART;VALUE=DATE:{start}"),
            format!("DTEND;VALUE=DATE:{end}"),
            format!("DESCRIPTION:{description}"),
        ]
    }

    fn parse_one(lines: &[String]) -> Result<IcsReservation> {
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        parse_vevent(&refs)
    }

    #[test]
    fn a_malformed_start_or_end_date_is_an_error() {
        let link =
            "Reservation URL: https://www.airbnb.com/hosting/reservations/details/HMDATE1234";
        assert!(parse_one(&event_lines("not-a-date", "29990112", link)).is_err());
        assert!(parse_one(&event_lines("29990110", "not-a-date", link)).is_err());
    }

    #[test]
    fn a_reservation_without_an_id_is_an_error() {
        assert!(parse_one(&event_lines("29990110", "29990112", "no link here")).is_err());
    }

    #[test]
    fn an_unparseable_checkout_time_is_an_error() {
        let body = feed_with_one_reservation("20990110", "20990112", "HMCKOT1234");
        let parsed = parse_reservations(&body).unwrap();
        assert!(transform_to_calendar_events(parsed, "15:00", "not a time").is_err());
    }

    #[test]
    fn check_in_or_checkout_in_the_spring_gap_is_refused() {
        // 2026-03-08 springs forward in Los Angeles, so 02:30 does not exist that day.
        let gap_in = feed_with_one_reservation("20260308", "20260310", "HMGAPIN123");
        let parsed = parse_reservations(&gap_in).unwrap();
        assert!(transform_to_calendar_events(parsed, "02:30", "10:00").is_err());

        let gap_out = feed_with_one_reservation("20260305", "20260308", "HMGAPOUT12");
        let parsed = parse_reservations(&gap_out).unwrap();
        assert!(transform_to_calendar_events(parsed, "15:00", "02:30").is_err());
    }

    fn feed_with_one_reservation(start: &str, end: &str, id: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Reserved - Guest\r\nDTSTART;VALUE=DATE:{start}\r\nDTEND;VALUE=DATE:{end}\r\nDESCRIPTION:Reservation URL: https://www.airbnb.com/hosting/reservations/details/{id}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    }
}
