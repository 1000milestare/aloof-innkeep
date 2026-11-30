use chrono::{DateTime, NaiveDate, Utc};

/// A reservation parsed from an ICS feed
#[derive(Debug, Clone)]
pub struct IcsReservation {
    pub reservation_id: String,
    pub checkin_date: NaiveDate,
    pub checkout_date: NaiveDate,
    pub reservation_url: Option<String>,
    pub phone_last_4: Option<String>,
}

/// A timed calendar event (checkin/checkout, not all-day)
#[derive(Debug, Clone)]
pub struct CalendarEvent {
    pub title: String,
    pub description: String,
    pub checkin: DateTime<Utc>,
    pub checkout: DateTime<Utc>,
    /// Google Calendar event ID — fallback Seam code name
    pub reservation_id: String,
    /// Reservation ID extracted from description — preferred Seam code name
    pub booking_id: Option<String>,
}

/// Base URLs of the external APIs. Production values, unless a test points them at
/// a mock server.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub google_calendar: String,
    pub google_token: String,
    pub seam: String,
    pub cloudflare: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            google_calendar: "https://www.googleapis.com".to_string(),
            google_token: "https://oauth2.googleapis.com/token".to_string(),
            seam: "https://connect.getseam.com".to_string(),
            cloudflare: "https://api.cloudflare.com/client/v4".to_string(),
        }
    }
}

/// Configuration loaded from environment
#[derive(Debug, Clone)]
pub struct Config {
    pub endpoints: Endpoints,
    pub google_service_account_json: String,
    pub google_calendar_id: String,
    pub property_calendar_url: String,
    pub log_file: String,
    pub log_level: String,
    pub checkin_time: String,
    pub checkout_time: String,
    /// Hours of cleaning buffer after checkout; 0 disables the buffer.
    pub cleaning_buffer_hours: u32,
    pub seam_api_key: String,
    pub seam_device_id: String,
    /// Owner addresses allowed to send check-in/checkout commands (OWNER_EMAILS).
    /// Empty disables commands.
    pub owner_emails: String,
    /// Cloudflare KV (filled by the mail Worker). All three must be set to use it.
    pub cf_account_id: String,
    pub cf_kv_namespace_id: String,
    pub cf_api_token: String,
    /// Mail connectors that are switched on, from MAIL_SOURCES. Presence of
    /// credentials never enables a source; it must be listed explicitly.
    pub mail_sources: Vec<String>,
}

/// Connector names accepted in MAIL_SOURCES.
pub const KNOWN_MAIL_SOURCES: &[&str] = &["cloudflare"];

/// Parse MAIL_SOURCES. Unknown names, an empty list, or a listed source whose
/// credentials are missing are all errors, so a misconfigured run fails at startup
/// rather than quietly using fewer sources.
pub fn parse_mail_sources(raw: &str, cloudflare_ready: bool) -> Result<Vec<String>, String> {
    let mut sources: Vec<String> = Vec::new();
    for name in raw.split(',').map(|n| n.trim().to_lowercase()) {
        if name.is_empty() {
            continue;
        }
        if !KNOWN_MAIL_SOURCES.contains(&name.as_str()) {
            return Err(format!(
                "MAIL_SOURCES: unknown source \"{}\" (known: {})",
                name,
                KNOWN_MAIL_SOURCES.join(", ")
            ));
        }
        if !sources.contains(&name) {
            sources.push(name);
        }
    }
    if sources.is_empty() {
        return Err("MAIL_SOURCES is empty; list at least one source".to_string());
    }
    for source in &sources {
        match source.as_str() {
            "cloudflare" if !cloudflare_ready => {
                return Err("MAIL_SOURCES includes cloudflare but CF_ACCOUNT_ID, CF_KV_NAMESPACE_ID or CF_API_TOKEN is missing".to_string())
            }
            _ => {}
        }
    }
    Ok(sources)
}

impl Config {
    /// Warn about optional integrations that are only partly configured. A run
    /// still succeeds without them, but silently using default times or skipping
    /// lock codes is easy to miss in a scheduled job.
    pub fn warn_missing(&self) {
        let seam = [
            ("SEAM_API_KEY", &self.seam_api_key),
            ("SEAM_DEVICE_ID", &self.seam_device_id),
        ];
        let missing: Vec<&str> = seam
            .iter()
            .filter(|(_, v)| v.is_empty())
            .map(|(k, _)| *k)
            .collect();
        if !missing.is_empty() && missing.len() < seam.len() {
            tracing::warn!(
                "Seam lock codes partly configured — missing {}",
                missing.join(", ")
            );
        } else if missing.len() == seam.len() {
            tracing::warn!("Seam lock codes not configured — feature disabled");
        }
    }

    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        dotenv::dotenv().ok();

        let cloudflare_ready = !std::env::var("CF_ACCOUNT_ID")
            .unwrap_or_default()
            .is_empty()
            && !std::env::var("CF_KV_NAMESPACE_ID")
                .unwrap_or_default()
                .is_empty()
            && !std::env::var("CF_API_TOKEN").unwrap_or_default().is_empty();
        let mail_sources = parse_mail_sources(
            &std::env::var("MAIL_SOURCES").unwrap_or_else(|_| "cloudflare".to_string()),
            cloudflare_ready,
        )?;

        Ok(Config {
            endpoints: Endpoints::default(),
            mail_sources,
            google_service_account_json: std::env::var("GOOGLE_SERVICE_ACCOUNT_JSON")
                .unwrap_or_else(|_| "./service-account-key.json".to_string()),
            google_calendar_id: std::env::var("GOOGLE_CALENDAR_ID")?,
            property_calendar_url: std::env::var("PROPERTY_CALENDAR_URL")?,
            log_file: std::env::var("LOG_FILE").unwrap_or_else(|_| "./innkeep.log".to_string()),
            log_level: std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string()),
            checkin_time: std::env::var("CHECKIN_TIME").unwrap_or_else(|_| "15:00".to_string()),
            checkout_time: std::env::var("CHECKOUT_TIME").unwrap_or_else(|_| "10:00".to_string()),
            cleaning_buffer_hours: std::env::var("CLEANING_BUFFER_HOURS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(3),
            seam_api_key: std::env::var("SEAM_API_KEY").unwrap_or_default(),
            seam_device_id: std::env::var("SEAM_DEVICE_ID").unwrap_or_default(),
            owner_emails: std::env::var("OWNER_EMAILS")
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
            cf_account_id: std::env::var("CF_ACCOUNT_ID").unwrap_or_default(),
            cf_kv_namespace_id: std::env::var("CF_KV_NAMESPACE_ID").unwrap_or_default(),
            cf_api_token: std::env::var("CF_API_TOKEN").unwrap_or_default(),
        })
    }
}

#[cfg(test)]
impl Config {
    /// A config for tests: every field empty or at its default, with the given endpoints.
    pub fn for_tests(endpoints: Endpoints) -> Self {
        Config {
            endpoints,
            google_service_account_json: String::new(),
            google_calendar_id: "test-calendar".to_string(),
            property_calendar_url: String::new(),
            log_file: String::new(),
            log_level: "info".to_string(),
            checkin_time: "15:00".to_string(),
            checkout_time: "10:00".to_string(),
            cleaning_buffer_hours: 3,
            seam_api_key: "seam-key".to_string(),
            seam_device_id: "device-1".to_string(),
            owner_emails: String::new(),
            cf_account_id: "acct".to_string(),
            cf_kv_namespace_id: "ns".to_string(),
            cf_api_token: "cf-token".to_string(),
            mail_sources: vec!["cloudflare".to_string()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_mail_sources;

    #[test]
    fn cloudflare_is_accepted_when_ready() {
        assert_eq!(
            parse_mail_sources("cloudflare", true).unwrap(),
            vec!["cloudflare"]
        );
    }

    #[test]
    fn names_are_trimmed_lowercased_and_deduplicated() {
        assert_eq!(
            parse_mail_sources(" Cloudflare ,cloudflare ", true).unwrap(),
            vec!["cloudflare"]
        );
    }

    #[test]
    fn unknown_source_is_an_error() {
        let err = parse_mail_sources("cloudflare,imap", true).unwrap_err();
        assert!(err.contains("unknown source"), "{err}");
    }

    #[test]
    fn retired_gmail_source_is_an_error() {
        let err = parse_mail_sources("gmail", true).unwrap_err();
        assert!(err.contains("unknown source"), "{err}");
    }

    #[test]
    fn empty_list_is_an_error() {
        assert!(parse_mail_sources(" , ", true).is_err());
    }

    #[test]
    fn listed_source_without_credentials_is_an_error() {
        let err = parse_mail_sources("cloudflare", false).unwrap_err();
        assert!(err.contains("cloudflare"), "{err}");
    }
}

#[cfg(test)]
mod warn_tests {
    use super::*;

    #[test]
    fn warn_missing_reports_partial_and_absent_seam_setup() {
        crate::test_support::init_tracing();
        let mut partial = Config::for_tests(Endpoints::default());
        partial.seam_device_id.clear();
        partial.warn_missing();
        let mut absent = Config::for_tests(Endpoints::default());
        absent.seam_api_key.clear();
        absent.seam_device_id.clear();
        absent.warn_missing();
        Config::for_tests(Endpoints::default()).warn_missing(); // fully configured: silent
    }
}
