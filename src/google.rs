use crate::buffer::buffer_ical_uid;
use crate::event_filter;
use crate::models::{CalendarEvent, Endpoints};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Local, Utc};
use serde_json::json;

pub struct GoogleCalendarClient {
    calendar_id: String,
    access_token: String,
    api: String,
}

impl GoogleCalendarClient {
    pub async fn new(
        calendar_id: String,
        service_account_json: &str,
        endpoints: &Endpoints,
    ) -> Result<Self> {
        tracing::info!("Initializing Google Calendar client");

        // If the value looks like JSON (starts with '{'), treat it as inline JSON.
        // Otherwise treat it as a file path for backwards compatibility.
        let json_str = if service_account_json.trim_start().starts_with('{') {
            service_account_json.to_string()
        } else {
            std::fs::read_to_string(service_account_json)?
        };
        let key: serde_json::Value = serde_json::from_str(&json_str)?;

        let client_email = key["client_email"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing client_email in service account key"))?;
        let private_key = key["private_key"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing private_key in service account key"))?;

        let token = generate_jwt(client_email, private_key, &endpoints.google_token)?;
        let access_token = exchange_jwt_for_token(&token, &endpoints.google_token).await?;

        tracing::info!("Successfully authenticated with Google Calendar API");
        Ok(GoogleCalendarClient {
            calendar_id,
            access_token,
            api: endpoints.google_calendar.clone(),
        })
    }

    /// Fetch all events from Google Calendar and return only those that:
    /// - Have "reserved" (case-insensitive) in the title OR have a phone number in the description
    /// - Start today or later (by local date)
    pub async fn list_bookable_events(&self) -> Result<Vec<CalendarEvent>> {
        self.list_events(false).await
    }

    /// Like `list_bookable_events`, but also keeps stays already in progress (they
    /// started before today and check out today or later). Used for lock codes so a
    /// time change reaches the code of a guest who is already staying.
    pub async fn list_code_events(&self) -> Result<Vec<CalendarEvent>> {
        self.list_events(true).await
    }

    async fn list_events(&self, include_in_progress: bool) -> Result<Vec<CalendarEvent>> {
        tracing::info!("Fetching events from Google Calendar");

        let client = reqwest::Client::new();
        let today = Local::now().date_naive();

        // timeMin filters server-side to today-or-later; orderBy=startTime requires it
        let time_min = today.and_hms_opt(0, 0, 0).unwrap().and_utc().to_rfc3339();

        // Paginate: the API returns at most 250 items per page
        let mut all_items: Vec<serde_json::Value> = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let mut url = format!(
                "{}/calendar/v3/calendars/{}/events?maxResults=250&singleEvents=true&orderBy=startTime&timeMin={}",
                self.api,
                urlencoding::encode(&self.calendar_id),
                urlencoding::encode(&time_min),
            );
            if let Some(ref token) = page_token {
                url.push_str(&format!("&pageToken={}", urlencoding::encode(token)));
            }

            let response = client
                .get(&url)
                .bearer_auth(&self.access_token)
                .send()
                .await?;

            if !response.status().is_success() {
                let error_text = response.text().await.unwrap_or_default();
                return Err(anyhow!("Failed to list events: {}", error_text));
            }

            let body: serde_json::Value = response.json().await?;

            if let Some(items) = body["items"].as_array() {
                all_items.extend(items.clone());
            }

            match body["nextPageToken"].as_str() {
                Some(token) => {
                    tracing::info!("Fetching next page ({} events so far)...", all_items.len());
                    page_token = Some(token.to_string());
                }
                None => break,
            }
        }

        tracing::info!("API returned {} future events", all_items.len());
        let mut events: Vec<CalendarEvent> = Vec::new();

        for item in &all_items {
            let title = item["summary"].as_str().unwrap_or("").to_string();
            let raw_desc = item["description"].as_str().unwrap_or("").to_string();
            let description = unescape_ics_text(&raw_desc);

            // Parse start — try dateTime first, then date-only (all-day events)
            let start_str = item["start"]["dateTime"]
                .as_str()
                .or_else(|| item["start"]["date"].as_str())
                .unwrap_or("");

            let start_date = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(start_str) {
                dt.with_timezone(&Local).date_naive()
            } else if let Ok(d) = chrono::NaiveDate::parse_from_str(start_str, "%Y-%m-%d") {
                d
            } else {
                tracing::warn!(
                    "Skipping event with unparseable start \"{}\": {}",
                    start_str,
                    title
                );
                continue;
            };

            // Server-side timeMin returns stays that end today or later. Plain bookable
            // events must also start today or later; code events may already be in progress.
            if !include_in_progress && start_date < today {
                continue;
            }

            // Filter: title contains "reserved" (case-insensitive) OR description has a phone
            let is_reserved = title.to_lowercase().contains("reserved");
            let phone = event_filter::extract_phone(&description, &title);
            let has_phone = phone.is_some();

            if !is_reserved && !has_phone {
                tracing::debug!(
                    "Skipping (no reserved/phone): \"{}\" | desc: {:?}",
                    title,
                    &description[..description.len().min(120)]
                );
                continue;
            }

            // Parse full start datetime
            let start_utc = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(start_str) {
                dt.with_timezone(&Utc)
            } else {
                start_date.and_hms_opt(0, 0, 0).unwrap().and_utc()
            };

            let end_str = item["end"]["dateTime"]
                .as_str()
                .or_else(|| item["end"]["date"].as_str())
                .unwrap_or("");

            let end_utc = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(end_str) {
                dt.with_timezone(&Utc)
            } else if let Ok(d) = chrono::NaiveDate::parse_from_str(end_str, "%Y-%m-%d") {
                d.and_hms_opt(0, 0, 0).unwrap().and_utc()
            } else {
                tracing::warn!("Could not parse end time for \"{}\": {}", title, end_str);
                continue;
            };

            if include_in_progress && end_utc.with_timezone(&Local).date_naive() < today {
                continue;
            }

            let id = item["id"].as_str().unwrap_or("unknown").to_string();
            let booking_id = event_filter::extract_booking_id(&description);

            tracing::debug!(
                "Accepted: \"{}\" | booking_id: {:?} | phone: {:?} | gcal_id: {}",
                title,
                booking_id,
                phone,
                id
            );

            events.push(CalendarEvent {
                title,
                description,
                reservation_id: id,
                booking_id,
                checkin: start_utc,
                checkout: end_utc,
            });
        }

        tracing::info!("✓ {} bookable events", events.len());
        Ok(events)
    }

    /// Find the first non-deleted event with exactly this iCalUID, if any.
    async fn find_event_by_ical_uid(&self, ical_uid: &str) -> Result<Option<serde_json::Value>> {
        let url = format!(
            "{}/calendar/v3/calendars/{}/events?iCalUID={}",
            self.api,
            urlencoding::encode(&self.calendar_id),
            urlencoding::encode(ical_uid),
        );

        let response = reqwest::Client::new()
            .get(&url)
            .bearer_auth(&self.access_token)
            .send()
            .await?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Failed to look up event {}: {}",
                ical_uid,
                error_text
            ));
        }

        let body: serde_json::Value = response.json().await?;
        Ok(body["items"]
            .as_array()
            .and_then(|items| items.first().cloned()))
    }

    async fn insert_event(
        &self,
        title: &str,
        description: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        ical_uid: &str,
    ) -> Result<String> {
        let event_body = json!({
            "summary": title,
            "description": description,
            "iCalUID": ical_uid,
            "start": time_body(start),
            "end": time_body(end),
        });

        let url = format!(
            "{}/calendar/v3/calendars/{}/events",
            self.api,
            urlencoding::encode(&self.calendar_id)
        );

        let response = reqwest::Client::new()
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.access_token))
            .json(&event_body)
            .send()
            .await?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow!("Failed to create event: {}", error_text));
        }

        let response_body: serde_json::Value = response.json().await?;
        Ok(response_body["id"]
            .as_str()
            .unwrap_or("unknown")
            .to_string())
    }

    /// Bring the booking event in line with the desired state: create it if
    /// missing, otherwise patch whatever has drifted.
    ///
    /// `times_authoritative` is true only when the desired times came from a
    /// reservation reminder email. Default (config) times must never overwrite
    /// an existing event, since they may be replacing a reminder-derived time
    /// that was applied on an earlier run.
    pub async fn sync_booking_event(
        &self,
        event: &CalendarEvent,
        times_authoritative: bool,
    ) -> Result<BookingSync> {
        let ical_uid = format!("{}@airbnb-sync.local", event.reservation_id);

        let Some(existing) = self.find_event_by_ical_uid(&ical_uid).await? else {
            self.insert_event(
                &event.title,
                &event.description,
                event.checkin,
                event.checkout,
                &ical_uid,
            )
            .await?;
            return Ok(BookingSync::Created);
        };

        let Some(body) = booking_update_body(&existing, event, times_authoritative) else {
            return Ok(BookingSync::Unchanged);
        };

        let id = existing["id"].as_str().unwrap_or("").to_string();
        tracing::info!(
            "Updating booking event {} ({})",
            event.reservation_id,
            body.keys().cloned().collect::<Vec<_>>().join(", ")
        );
        let url = format!(
            "{}/calendar/v3/calendars/{}/events/{}",
            self.api,
            urlencoding::encode(&self.calendar_id),
            urlencoding::encode(&id),
        );
        let response = reqwest::Client::new()
            .patch(&url)
            .bearer_auth(&self.access_token)
            .json(&serde_json::Value::Object(body))
            .send()
            .await?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Failed to update event {}: {}",
                event.reservation_id,
                error_text
            ));
        }
        Ok(BookingSync::Updated)
    }

    /// Create or align the post-checkout cleaning buffer for one booking. The
    /// buffer's times are the source of truth, so an existing buffer is patched
    /// if they have drifted (for example after a checkout-time change).
    pub async fn upsert_cleaning_buffer(
        &self,
        booking_id: &str,
        buffer: &CalendarEvent,
    ) -> Result<String> {
        let ical_uid = buffer_ical_uid(booking_id);

        let Some(existing) = self.find_event_by_ical_uid(&ical_uid).await? else {
            return self
                .insert_event(
                    &buffer.title,
                    &buffer.description,
                    buffer.checkin,
                    buffer.checkout,
                    &ical_uid,
                )
                .await;
        };

        let id = existing["id"].as_str().unwrap_or("").to_string();
        if time_matches(&existing["start"], buffer.checkin)
            && time_matches(&existing["end"], buffer.checkout)
        {
            return Ok(id);
        }

        tracing::info!("Updating cleaning buffer times for {}", booking_id);
        let url = format!(
            "{}/calendar/v3/calendars/{}/events/{}",
            self.api,
            urlencoding::encode(&self.calendar_id),
            urlencoding::encode(&id),
        );
        let body = json!({
            "start": time_body(buffer.checkin),
            "end": time_body(buffer.checkout),
        });

        let response = reqwest::Client::new()
            .patch(&url)
            .bearer_auth(&self.access_token)
            .json(&body)
            .send()
            .await?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow!("Failed to update cleaning buffer: {}", error_text));
        }
        Ok(id)
    }

    /// Remove the cleaning buffer for a booking, if one exists. Missing is fine.
    pub async fn delete_cleaning_buffer(&self, booking_id: &str) -> Result<()> {
        if let Some(existing) = self
            .find_event_by_ical_uid(&buffer_ical_uid(booking_id))
            .await?
        {
            if let Some(id) = existing["id"].as_str() {
                self.delete_event(id).await?;
            }
        }
        Ok(())
    }

    /// Delete a Google Calendar event by its Google event ID (not the booking
    /// reservation ID). A 404/410 (already gone) counts as success so retries
    /// after a partial failure are safe.
    pub async fn delete_event(&self, gcal_event_id: &str) -> Result<()> {
        tracing::info!("Deleting Google Calendar event {}", gcal_event_id);

        let url = format!(
            "{}/calendar/v3/calendars/{}/events/{}",
            self.api,
            urlencoding::encode(&self.calendar_id),
            urlencoding::encode(gcal_event_id),
        );

        let response = reqwest::Client::new()
            .delete(&url)
            .bearer_auth(&self.access_token)
            .send()
            .await?;

        let status = response.status();
        if status.is_success() || status.as_u16() == 404 || status.as_u16() == 410 {
            return Ok(());
        }

        let text = response.text().await.unwrap_or_default();
        Err(anyhow!(
            "Failed to delete event {} ({}): {}",
            gcal_event_id,
            status,
            text
        ))
    }
}

/// What `sync_booking_event` did for one reservation.
#[derive(Debug, PartialEq, Eq)]
pub enum BookingSync {
    Created,
    Updated,
    Unchanged,
}

/// Build the PATCH body needed to bring an existing booking event in line with
/// `desired`, or `None` if nothing needs changing.
///
/// Times are compared and patched only when `times_authoritative` is set.
/// The guest line is appended if missing, but an existing one is never
/// rewritten, so manual edits to the description survive.
fn booking_update_body(
    existing: &serde_json::Value,
    desired: &CalendarEvent,
    times_authoritative: bool,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut body = serde_json::Map::new();

    if times_authoritative {
        if !time_matches(&existing["start"], desired.checkin) {
            body.insert("start".into(), time_body(desired.checkin));
        }
        if !time_matches(&existing["end"], desired.checkout) {
            body.insert("end".into(), time_body(desired.checkout));
        }
        // Only the guest-count title is written; the plain title is left alone.
        if desired.title.starts_with("Reserved (")
            && existing["summary"].as_str() != Some(desired.title.as_str())
        {
            body.insert("summary".into(), json!(desired.title));
        }
    }

    if let Some(guest_line) = desired
        .description
        .lines()
        .find(|l| l.starts_with("Guests:"))
    {
        // Stored descriptions can hold literal \n sequences, so unescape before checking.
        let current = unescape_ics_text(existing["description"].as_str().unwrap_or(""));
        if !current.lines().any(|l| l.starts_with("Guests:")) {
            let new_description = if current.is_empty() {
                guest_line.to_string()
            } else {
                format!("{}\n{}", current, guest_line)
            };
            body.insert("description".into(), json!(new_description));
        }
    }

    if body.is_empty() {
        None
    } else {
        Some(body)
    }
}

/// Google Calendar time object for an instant, in the calendar's zone.
fn time_body(t: DateTime<Utc>) -> serde_json::Value {
    json!({
        "dateTime": t.to_rfc3339(),
        "timeZone": "America/Los_Angeles"
    })
}

/// True when an event's start/end object is within the reconcile tolerance
/// of the expected instant.
fn time_matches(time: &serde_json::Value, expected: DateTime<Utc>) -> bool {
    time["dateTime"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| (dt.with_timezone(&Utc) - expected).num_minutes().abs() <= 1)
        .unwrap_or(false)
}

/// Unescape ICS text property values returned by the Google Calendar API.
/// The API returns descriptions with literal \n (backslash-n) for newlines
/// and \; for semicolons — not actual control characters.
fn unescape_ics_text(input: &str) -> String {
    input
        .replace("\\n", "\n")
        .replace("\\N", "\n")
        .replace("\\;", ";")
        .replace("\\,", ",")
        .replace("\\\\", "\\")
}

fn generate_jwt(client_email: &str, private_key: &str, audience: &str) -> Result<String> {
    use jsonwebtoken::{encode, Algorithm, EncodingKey};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    struct Claims {
        iss: String,
        scope: String,
        aud: String,
        exp: i64,
        iat: i64,
    }

    let now = Utc::now().timestamp();
    let claims = Claims {
        iss: client_email.to_string(),
        scope: "https://www.googleapis.com/auth/calendar".to_string(),
        aud: audience.to_string(),
        exp: now + 3600,
        iat: now,
    };

    let key = EncodingKey::from_rsa_pem(private_key.as_bytes())?;
    let header = jsonwebtoken::Header {
        alg: Algorithm::RS256,
        ..Default::default()
    };
    Ok(encode(&header, &claims, &key)?)
}

async fn exchange_jwt_for_token(jwt: &str, token_url: &str) -> Result<String> {
    let client = reqwest::Client::new();

    let params = [
        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
        ("assertion", jwt),
    ];

    let response = client.post(token_url).form(&params).send().await?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(anyhow!("Failed to authenticate: {}", error_text));
    }

    let body: serde_json::Value = response.json().await?;
    tracing::info!(
        "Successfully obtained access token (expires in {} seconds)",
        body["expires_in"].as_i64().unwrap_or(0)
    );

    body["access_token"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing access_token in response"))
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, hour, 0, 0).unwrap()
    }

    fn desired(
        checkin: DateTime<Utc>,
        checkout: DateTime<Utc>,
        description: &str,
    ) -> CalendarEvent {
        CalendarEvent {
            title: "Reserved: TEST".into(),
            description: description.into(),
            reservation_id: "HMTEST00001".into(),
            booking_id: Some("HMTEST00001".into()),
            checkin,
            checkout,
        }
    }

    /// A stored event as the Calendar API returns it.
    fn stored(start: DateTime<Utc>, end: DateTime<Utc>, description: &str) -> serde_json::Value {
        json!({
            "id": "gcal-1",
            "description": description,
            "start": time_body(start),
            "end": time_body(end),
        })
    }

    #[test]
    fn unchanged_event_needs_no_patch() {
        let d = desired(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 2 adults");
        let s = stored(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 2 adults");
        assert!(booking_update_body(&s, &d, true).is_none());
    }

    #[test]
    fn later_checkout_from_reminder_patches_end_only() {
        let d = desired(at(2, 23), at(5, 20), "Reservation URL: x");
        let s = stored(at(2, 23), at(5, 18), "Reservation URL: x");
        let body = booking_update_body(&s, &d, true).unwrap();
        assert_eq!(body.len(), 1);
        assert!(body.contains_key("end"));
        assert_eq!(body["end"]["dateTime"], json!(at(5, 20).to_rfc3339()));
    }

    #[test]
    fn default_times_never_overwrite_an_existing_event() {
        // Not from a reminder: the stored (possibly reminder-derived) times stay.
        let d = desired(at(2, 23), at(5, 18), "Reservation URL: x");
        let s = stored(at(2, 22), at(5, 20), "Reservation URL: x");
        assert!(booking_update_body(&s, &d, false).is_none());
    }

    #[test]
    fn missing_guest_line_is_appended_once() {
        let d = desired(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 3 adults");
        let s = stored(at(2, 23), at(5, 18), "Reservation URL: x");
        let body = booking_update_body(&s, &d, true).unwrap();
        assert_eq!(
            body["description"],
            json!("Reservation URL: x\nGuests: 3 adults")
        );
    }

    #[test]
    fn escaped_stored_guest_line_is_recognised() {
        // The API can hand back literal \n sequences; that must not read as "no guest line".
        let d = desired(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 3 adults");
        let s = stored(
            at(2, 23),
            at(5, 18),
            "Reservation URL: x\\nGuests: 3 adults",
        );
        assert!(booking_update_body(&s, &d, true).is_none());
    }

    #[test]
    fn guest_title_is_written_when_it_differs() {
        let mut d = desired(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 5 adults");
        d.title = "Reserved (5 guests): HMTEST00001".into();
        let s = stored(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 5 adults");
        let body = booking_update_body(&s, &d, true).unwrap();
        assert_eq!(body["summary"], json!("Reserved (5 guests): HMTEST00001"));
    }

    #[test]
    fn a_manually_edited_title_without_guest_count_is_kept() {
        let d = desired(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 5 adults");
        let mut s = stored(at(2, 23), at(5, 18), "Reservation URL: x\nGuests: 5 adults");
        s["summary"] = json!("Reserved (10 guests): HMTEST00001");
        assert!(booking_update_body(&s, &d, true).is_none());
    }

    #[test]
    fn existing_guest_line_is_not_rewritten() {
        let d = desired(at(2, 23), at(5, 18), "Guests: 4 adults");
        let s = stored(at(2, 23), at(5, 18), "Guests: 2 adults");
        assert!(booking_update_body(&s, &d, true).is_none());
    }
}

#[cfg(test)]
mod mock_tests {
    use super::GoogleCalendarClient;
    use crate::test_support::{endpoints, mock_google_token, service_account_json};
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn authenticates_and_lists_bookable_events() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/calendar/v3/calendars/.+/events$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{
                    "id": "evt1",
                    "summary": "Reserved - Jane",
                    "description": "Phone Number (Last 4 Digits): 1234",
                    "start": { "dateTime": "2999-01-10T15:00:00-08:00" },
                    "end": { "dateTime": "2999-01-12T10:00:00-08:00" }
                }]
            })))
            .mount(&server)
            .await;

        let client = GoogleCalendarClient::new(
            "cal@example.com".to_string(),
            &service_account_json(),
            &endpoints(&server),
        )
        .await
        .expect("auth succeeds");

        let events = client
            .list_bookable_events()
            .await
            .expect("listing succeeds");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reservation_id, "evt1");
    }
}

#[cfg(test)]
mod write_tests {
    use super::{BookingSync, GoogleCalendarClient};
    use crate::test_support::{
        booking, endpoints, mock_find_by_uid, mock_google_token, service_account_json,
    };
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> GoogleCalendarClient {
        mock_google_token(server).await;
        GoogleCalendarClient::new(
            "cal@example.com".into(),
            &service_account_json(),
            &endpoints(server),
        )
        .await
        .expect("auth succeeds")
    }

    fn ok_json(body: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    #[tokio::test]
    async fn sync_creates_a_missing_booking_event() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        mock_find_by_uid(&server, "HMNEW@airbnb-sync.local", serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path_regex(r"/events$"))
            .respond_with(ok_json(serde_json::json!({ "id": "new1" })))
            .expect(1)
            .mount(&server)
            .await;

        let result = c
            .sync_booking_event(&booking("HMNEW"), false)
            .await
            .unwrap();
        assert_eq!(result, BookingSync::Created);
    }

    #[tokio::test]
    async fn sync_reports_unchanged_when_the_event_matches() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        let b = booking("HMSAME");
        mock_find_by_uid(
            &server,
            "HMSAME@airbnb-sync.local",
            serde_json::json!([{
                "id": "evt-same",
                "summary": b.title,
                "description": b.description,
                "start": { "dateTime": "2999-01-10T15:00:00-08:00" },
                "end": { "dateTime": "2999-01-12T10:00:00-08:00" },
            }]),
        )
        .await;

        let result = c.sync_booking_event(&b, true).await.unwrap();
        assert_eq!(result, BookingSync::Unchanged);
    }

    #[tokio::test]
    async fn sync_patches_an_existing_event_whose_times_changed() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        mock_find_by_uid(
            &server,
            "HMMOVE@airbnb-sync.local",
            serde_json::json!([{
                "id": "evt-move",
                "summary": "Reserved - HMMOVE",
                "description": "Reservation: HMMOVE",
                "start": { "dateTime": "2999-01-10T14:00:00-08:00" },
                "end": { "dateTime": "2999-01-12T10:00:00-08:00" },
            }]),
        )
        .await;
        Mock::given(method("PATCH"))
            .and(path_regex(r"/events/evt-move$"))
            .respond_with(ok_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let result = c
            .sync_booking_event(&booking("HMMOVE"), true)
            .await
            .unwrap();
        assert_eq!(result, BookingSync::Updated);
    }

    #[tokio::test]
    async fn sync_surfaces_a_failed_patch() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        mock_find_by_uid(
            &server,
            "HMBAD@airbnb-sync.local",
            serde_json::json!([{
                "id": "evt-bad",
                "summary": "Reserved - HMBAD",
                "description": "Reservation: HMBAD",
                "start": { "dateTime": "2999-01-10T14:00:00-08:00" },
                "end": { "dateTime": "2999-01-12T10:00:00-08:00" },
            }]),
        )
        .await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server)
            .await;

        let err = c
            .sync_booking_event(&booking("HMBAD"), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Failed to update event HMBAD"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn sync_surfaces_a_failed_lookup_and_a_failed_insert() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let err = c
            .sync_booking_event(&booking("HMLOOK"), false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to look up event"), "{err}");

        let server = MockServer::start().await;
        let c = client(&server).await;
        mock_find_by_uid(&server, "HMINS@airbnb-sync.local", serde_json::json!([])).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad event"))
            .mount(&server)
            .await;
        let err = c
            .sync_booking_event(&booking("HMINS"), false)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("bad event") || err.to_string().contains("Failed"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn cleaning_buffer_is_created_then_left_alone_when_current() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        let b = booking("HMBUF");
        let buffer = crate::buffer::cleaning_buffer_for(&b, 3).expect("buffer");

        mock_find_by_uid(
            &server,
            "HMBUF-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(ok_json(serde_json::json!({ "id": "buf1" })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            c.upsert_cleaning_buffer("HMBUF", &buffer).await.unwrap(),
            "buf1"
        );
    }

    #[tokio::test]
    async fn cleaning_buffer_with_drifted_times_is_patched() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        let buffer = crate::buffer::cleaning_buffer_for(&booking("HMDRIFT"), 3).expect("buffer");
        mock_find_by_uid(
            &server,
            "HMDRIFT-buffer@airbnb-sync.local",
            serde_json::json!([{
                "id": "buf-drift",
                "start": { "dateTime": "2000-01-01T00:00:00Z" },
                "end": { "dateTime": "2000-01-01T01:00:00Z" },
            }]),
        )
        .await;
        Mock::given(method("PATCH"))
            .and(path_regex(r"/events/buf-drift$"))
            .respond_with(ok_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            c.upsert_cleaning_buffer("HMDRIFT", &buffer).await.unwrap(),
            "buf-drift"
        );
    }

    #[tokio::test]
    async fn cleaning_buffer_matching_times_skips_the_patch() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        let buffer = crate::buffer::cleaning_buffer_for(&booking("HMOK"), 3).expect("buffer");
        mock_find_by_uid(
            &server,
            "HMOK-buffer@airbnb-sync.local",
            serde_json::json!([{
                "id": "buf-ok",
                "start": { "dateTime": buffer.checkin.to_rfc3339() },
                "end": { "dateTime": buffer.checkout.to_rfc3339() },
            }]),
        )
        .await;
        // No PATCH mock: an unexpected patch would return 404 and fail the call.
        assert_eq!(
            c.upsert_cleaning_buffer("HMOK", &buffer).await.unwrap(),
            "buf-ok"
        );
    }

    #[tokio::test]
    async fn cleaning_buffer_patch_failure_is_reported() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        let buffer = crate::buffer::cleaning_buffer_for(&booking("HMPF"), 3).expect("buffer");
        mock_find_by_uid(
            &server,
            "HMPF-buffer@airbnb-sync.local",
            serde_json::json!([{ "id": "buf-pf", "start": {}, "end": {} }]),
        )
        .await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        let err = c.upsert_cleaning_buffer("HMPF", &buffer).await.unwrap_err();
        assert!(
            err.to_string().contains("Failed to update cleaning buffer"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn deleting_a_buffer_removes_it_and_tolerates_missing_or_gone_events() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        mock_find_by_uid(
            &server,
            "HMGONE-buffer@airbnb-sync.local",
            serde_json::json!([]),
        )
        .await;
        c.delete_cleaning_buffer("HMGONE").await.unwrap(); // nothing to delete

        let server = MockServer::start().await;
        let c = client(&server).await;
        mock_find_by_uid(
            &server,
            "HMDEL-buffer@airbnb-sync.local",
            serde_json::json!([{ "id": "buf-del" }]),
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"/events/buf-del$"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        c.delete_cleaning_buffer("HMDEL").await.unwrap();
    }

    #[tokio::test]
    async fn delete_event_treats_404_and_410_as_success_and_other_errors_as_failure() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        c.delete_event("gone").await.unwrap();

        let server = MockServer::start().await;
        let c = client(&server).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(410))
            .mount(&server)
            .await;
        c.delete_event("gone").await.unwrap();

        let server = MockServer::start().await;
        let c = client(&server).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server)
            .await;
        let err = c.delete_event("broken").await.unwrap_err();
        assert!(
            err.to_string().contains("Failed to delete event broken"),
            "{err}"
        );
    }
}

#[cfg(test)]
mod list_and_auth_tests {
    use super::GoogleCalendarClient;
    use crate::test_support::{
        endpoints, mock_google_token, service_account_json, TEST_PRIVATE_KEY,
    };
    use wiremock::matchers::{method, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const RESERVED: &str = "Reserved - Jane";
    const PHONE_DESC: &str = "Phone Number (Last 4 Digits): 1234";

    fn item(id: &str, title: &str, desc: &str, start: &str, end: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "summary": title,
            "description": desc,
            "start": { "dateTime": start },
            "end": { "dateTime": end },
        })
    }

    async fn client(server: &MockServer) -> GoogleCalendarClient {
        mock_google_token(server).await;
        GoogleCalendarClient::new(
            "cal@example.com".into(),
            &service_account_json(),
            &endpoints(server),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn lists_follow_pagination_and_keep_only_reservations() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        // Page 1 has a next token; page 2 is the last page.
        Mock::given(method("GET"))
            .and(path_regex(r"/events$"))
            .and(query_param("pageToken", "page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [item("p2", RESERVED, "", "2999-02-01T15:00:00-08:00", "2999-02-03T10:00:00-08:00")]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/events$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [
                    item("p1", RESERVED, "", "2999-01-10T15:00:00-08:00", "2999-01-12T10:00:00-08:00"),
                    item("personal", "Dentist", "no phone here", "2999-01-11T09:00:00-08:00", "2999-01-11T10:00:00-08:00"),
                    item("phone", "Booking", PHONE_DESC, "2999-01-13T15:00:00-08:00", "2999-01-14T10:00:00-08:00"),
                    item("past", RESERVED, "", "2000-01-01T15:00:00-08:00", "2000-01-03T10:00:00-08:00"),
                ],
                "nextPageToken": "page2"
            })))
            .mount(&server)
            .await;

        let ids: Vec<String> = c
            .list_bookable_events()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.reservation_id)
            .collect();
        assert_eq!(ids, vec!["p1", "phone", "p2"]);
    }

    #[tokio::test]
    async fn code_listing_keeps_stays_in_progress_but_bookable_listing_does_not() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/events$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [
                    item("current", RESERVED, "", "2000-01-01T15:00:00-08:00", "2999-01-03T10:00:00-08:00"),
                    item("ended", RESERVED, "", "2000-01-01T15:00:00-08:00", "2000-01-03T10:00:00-08:00"),
                ]
            })))
            .mount(&server)
            .await;

        let bookable: Vec<String> = c
            .list_bookable_events()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.reservation_id)
            .collect();
        assert!(bookable.is_empty());
        let codes: Vec<String> = c
            .list_code_events()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.reservation_id)
            .collect();
        assert_eq!(codes, vec!["current"]);
    }

    #[tokio::test]
    async fn all_day_and_unparseable_events_are_handled() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/events$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [
                    { "id": "allday", "summary": RESERVED, "description": "",
                      "start": { "date": "2999-03-01" }, "end": { "date": "2999-03-03" } },
                    { "id": "badstart", "summary": RESERVED, "description": "",
                      "start": { "dateTime": "not a time" }, "end": { "dateTime": "2999-03-03T10:00:00Z" } },
                    { "id": "badend", "summary": RESERVED, "description": "",
                      "start": { "dateTime": "2999-03-01T15:00:00Z" }, "end": { "dateTime": "not a time" } },
                ]
            })))
            .mount(&server)
            .await;

        let events = c.list_bookable_events().await.unwrap();
        let ids: Vec<&str> = events.iter().map(|e| e.reservation_id.as_str()).collect();
        assert_eq!(ids, vec!["allday"]);
    }

    #[tokio::test]
    async fn a_failed_list_is_reported() {
        let server = MockServer::start().await;
        let c = client(&server).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .mount(&server)
            .await;
        let err = c.list_bookable_events().await.unwrap_err();
        assert!(err.to_string().contains("Failed to list events"), "{err}");
    }

    #[tokio::test]
    async fn a_rejected_token_request_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex(r"/token$"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid_grant"))
            .mount(&server)
            .await;
        let err =
            GoogleCalendarClient::new("cal".into(), &service_account_json(), &endpoints(&server))
                .await
                .err()
                .expect("auth fails");
        assert!(err.to_string().contains("Failed to authenticate"), "{err}");
    }

    #[tokio::test]
    async fn a_token_response_without_an_access_token_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex(r"/token$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "expires_in": 3600 })),
            )
            .mount(&server)
            .await;
        let err =
            GoogleCalendarClient::new("cal".into(), &service_account_json(), &endpoints(&server))
                .await
                .err()
                .expect("auth fails");
        assert!(err.to_string().contains("Missing access_token"), "{err}");
    }

    #[tokio::test]
    async fn service_account_key_problems_are_reported() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        let ep = endpoints(&server);
        let cases = [
            ("{ not json", "line 1"),
            (r#"{"private_key": "x"}"#, "client_email"),
            (r#"{"client_email": "a@b"}"#, "private_key"),
        ];
        for (json, expect) in cases {
            let err = GoogleCalendarClient::new("cal".into(), json, &ep)
                .await
                .err()
                .expect("bad key is rejected");
            assert!(
                err.to_string().contains(expect) || format!("{err:?}").contains(expect),
                "{json}: {err}"
            );
        }
        // A key that is valid JSON but not a PEM signing key fails when signing.
        let bad_pem =
            serde_json::json!({ "client_email": "a@b", "private_key": "not a key" }).to_string();
        assert!(GoogleCalendarClient::new("cal".into(), &bad_pem, &ep)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn service_account_can_be_read_from_a_file_path() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/target/test-service-account.json"
        );
        let json = serde_json::json!({ "client_email": "bot@x", "private_key": TEST_PRIVATE_KEY })
            .to_string();
        std::fs::write(path, json).unwrap();
        GoogleCalendarClient::new("cal".into(), path, &endpoints(&server))
            .await
            .expect("file key authenticates");
        std::fs::remove_file(path).ok();
        assert!(
            GoogleCalendarClient::new("cal".into(), path, &endpoints(&server))
                .await
                .is_err()
        );
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::GoogleCalendarClient;
    use crate::test_support::{
        booking, endpoints, mock_find_by_uid, mock_google_token, service_account_json,
    };
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> GoogleCalendarClient {
        mock_google_token(server).await;
        GoogleCalendarClient::new(
            "test-calendar".to_string(),
            &service_account_json(),
            &endpoints(server),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_buffer_without_an_id_is_not_deleted() {
        let server = MockServer::start().await;
        let client = client(&server).await;
        mock_find_by_uid(
            &server,
            "HMNOID1234-buffer@airbnb-sync.local",
            serde_json::json!([{ "summary": "no id" }]),
        )
        .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        client.delete_cleaning_buffer("HMNOID1234").await.unwrap();
    }

    #[tokio::test]
    async fn a_guest_line_is_written_to_an_event_with_no_description() {
        let server = MockServer::start().await;
        let client = client(&server).await;
        let mut event = booking("HMGUEST1234");
        event.description.push_str("\nGuests: 2");
        mock_find_by_uid(
            &server,
            "HMGUEST1234@airbnb-sync.local",
            serde_json::json!([{
                "id": "evt-guest",
                "summary": "Reserved - HMGUEST1234",
                "start": { "dateTime": event.checkin.to_rfc3339() },
                "end": { "dateTime": event.checkout.to_rfc3339() },
            }]),
        )
        .await;
        Mock::given(method("PATCH"))
            .and(path_regex(r"/events/evt-guest$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        client.sync_booking_event(&event, false).await.unwrap();
    }
}
