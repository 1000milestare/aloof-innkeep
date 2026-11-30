//! Mail the sync reads, from two sources that produce the same `Mail`:
//! - the KV store filled by the Cloudflare Email Worker
//!
//! Who may send what, and which value is newest, is decided here once.

use crate::mail_parse::{self, ReservationTimes, TimeCommand};
use crate::models::Config;
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};

pub const PLATFORM_SENDER: &str = "automated@airbnb.com";

/// One email, reduced to what the sync needs.
#[derive(Debug, Clone)]
pub struct Mail {
    /// Bare lowercase address from the From header.
    pub from: String,
    pub subject: String,
    /// Milliseconds since the epoch.
    pub received_ms: i64,
    /// Plain-text body.
    pub text: String,
}

/// "Name <a@b.com>" or "a@b.com" → "a@b.com", lowercased.
pub fn bare_address(value: &str) -> String {
    let inner = match (value.find('<'), value.find('>')) {
        (Some(a), Some(b)) if a < b => &value[a + 1..b],
        _ => value,
    };
    inner.trim().to_lowercase()
}

/// First text/plain part of a MIME tree.
fn plain_text(part: &mailparse::ParsedMail) -> Option<String> {
    if part.subparts.is_empty() {
        if part.ctype.mimetype.eq_ignore_ascii_case("text/plain") {
            return part.get_body().ok();
        }
        return None;
    }
    part.subparts.iter().find_map(plain_text)
}

/// Parse a raw RFC 5322 message as stored by the Worker.
pub fn parse_raw(raw: &str, received_ms: i64) -> Option<Mail> {
    use mailparse::MailHeaderMap;
    let parsed = mailparse::parse_mail(raw.as_bytes()).ok()?;
    let header = |name: &str| parsed.headers.get_first_value(name).unwrap_or_default();
    Some(Mail {
        from: bare_address(&header("From")),
        subject: header("Subject"),
        received_ms,
        text: plain_text(&parsed).unwrap_or_default(),
    })
}

/// Cloudflare KV location of the stored mail (read via the REST API).
#[derive(Debug, Clone)]
pub struct KvConfig {
    pub api_base: String,
    pub account_id: String,
    pub namespace_id: String,
    pub api_token: String,
}

impl KvConfig {
    /// None unless all three settings are present.
    pub fn from_config(config: &Config) -> Option<Self> {
        if config.cf_account_id.is_empty()
            || config.cf_kv_namespace_id.is_empty()
            || config.cf_api_token.is_empty()
        {
            return None;
        }
        Some(Self {
            api_base: config.endpoints.cloudflare.clone(),
            account_id: config.cf_account_id.clone(),
            namespace_id: config.cf_kv_namespace_id.clone(),
            api_token: config.cf_api_token.clone(),
        })
    }
}

/// Milliseconds from a key of the form "mail:<ms>:<uuid>".
fn key_timestamp(key: &str) -> Option<i64> {
    key.split(':').nth(1)?.parse().ok()
}

/// Every mail the Worker has stored that is still within retention.
pub async fn fetch_kv_mail(cfg: &KvConfig) -> Result<Vec<Mail>> {
    let client = reqwest::Client::new();
    let base = format!(
        "{}/accounts/{}/storage/kv/namespaces/{}",
        cfg.api_base, cfg.account_id, cfg.namespace_id
    );

    let mut keys: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut url = format!("{}/keys?prefix=mail:&limit=1000", base);
        if let Some(c) = &cursor {
            url.push_str(&format!("&cursor={}", urlencoding::encode(c)));
        }
        let body: serde_json::Value = client
            .get(&url)
            .bearer_auth(&cfg.api_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if let Some(items) = body["result"].as_array() {
            keys.extend(
                items
                    .iter()
                    .filter_map(|k| k["name"].as_str().map(String::from)),
            );
        }
        cursor = body["result_info"]["cursor"]
            .as_str()
            .filter(|c| !c.is_empty())
            .map(String::from);
        if cursor.is_none() {
            break;
        }
    }

    let mut mails = Vec::new();
    for key in keys {
        let url = format!("{}/values/{}", base, urlencoding::encode(&key));
        let resp = client.get(&url).bearer_auth(&cfg.api_token).send().await?;
        if !resp.status().is_success() {
            tracing::warn!("Could not read stored mail {}", key);
            continue;
        }
        let raw = resp.text().await?;
        // Nothing is kept from a message that does not parse (mailparse accepts
        // every message in practice, so there is no separate warning for it).
        mails.extend(parse_raw(&raw, key_timestamp(&key).unwrap_or(0)));
    }
    Ok(mails)
}

/// Stored mail from Cloudflare KV, read once per run. Empty if KV isn't configured.
pub async fn load_kv(config: &Config) -> Result<Vec<Mail>> {
    if !active_connectors(config).contains(&Connector::Cloudflare) {
        return Ok(Vec::new());
    }
    let Some(kv) = KvConfig::from_config(config) else {
        return Ok(Vec::new());
    };
    let stored = fetch_kv_mail(&kv).await?;
    tracing::info!(
        "Read {} stored mail message(s) from Cloudflare KV",
        stored.len()
    );
    Ok(stored)
}

/// A place mail can come from. Every connector returns the same `Mail` records, or
/// cancellation codes, so nothing else in the code asks where a message came from.
/// Adding a source means a variant here plus its two methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connector {
    Cloudflare,
}

impl Connector {
    /// Mail for these reservations. `kv` is the Cloudflare mail already read this run,
    /// so the store is read once however many connectors use it.
    fn mail(self, kv: &[Mail]) -> Vec<Mail> {
        match self {
            Self::Cloudflare => kv.to_vec(),
        }
    }

    /// Reservation codes named by cancellation mail from this connector.
    fn cancellations(self, kv: &[Mail]) -> BTreeSet<String> {
        match self {
            Self::Cloudflare => cancelled_codes(kv),
        }
    }
}

/// Connectors switched on in MAIL_SOURCES, in the order they were listed.
pub fn active_connectors(config: &Config) -> Vec<Connector> {
    config
        .mail_sources
        .iter()
        .filter_map(|name| match name.as_str() {
            "cloudflare" => Some(Connector::Cloudflare),
            _ => None,
        })
        .collect()
}

/// Mail from every active connector for these reservations. `kv` is the Cloudflare
/// mail already read by `load_kv`. A failing connector is counted, and the others'
/// results are still used.
pub async fn collect_with(config: &Config, kv: &[Mail]) -> Result<Vec<Mail>> {
    Ok(active_connectors(config)
        .into_iter()
        .flat_map(|connector| connector.mail(kv))
        .collect())
}

/// Reservation codes named by cancellation mail from every active connector.
/// `kv` is the Cloudflare mail already read by `load_kv`.
pub async fn cancelled_ids_with(config: &Config, kv: &[Mail]) -> Result<BTreeSet<String>> {
    Ok(active_connectors(config)
        .into_iter()
        .flat_map(|connector| connector.cancellations(kv))
        .collect())
}

/// Reservation codes named by cancellation emails, reading KV itself.
pub async fn cancelled_ids(config: &Config) -> Result<BTreeSet<String>> {
    let kv = load_kv(config).await?;
    cancelled_ids_with(config, &kv).await
}

/// Reservation codes named by platform cancellation subjects in these mails.
pub fn cancelled_codes(mails: &[Mail]) -> BTreeSet<String> {
    mails
        .iter()
        .filter(|m| m.from == PLATFORM_SENDER)
        .filter_map(|m| mail_parse::parse_cancellation_subject(&m.subject))
        .collect()
}

/// Check-in and checkout per reservation. Reminders come from the platform;
/// commands come from the owner. A reservation with neither is absent from the
/// result, so the caller uses the config defaults.
pub fn reservation_times(
    mails: &[Mail],
    reservation_ids: &[String],
    owner_emails: &str,
    default_checkin: &str,
    default_checkout: &str,
) -> HashMap<String, ReservationTimes> {
    let owners: Vec<String> = owner_emails
        .split(',')
        .map(bare_address)
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = HashMap::new();

    for rid in reservation_ids {
        let mut reminders = Vec::new();
        let mut commands: Vec<(i64, TimeCommand)> = Vec::new();

        for mail in mails {
            if mail.from == PLATFORM_SENDER {
                if let Some(times) = mail_parse::parse_times_from_email(&mail.text, rid) {
                    reminders.push((mail.received_ms, times));
                }
            } else if owners.contains(&mail.from) {
                // Only the first check-in and first check-out in one message count, so
                // a later line (for example one quoted from an earlier message) can't
                // override the newest instruction at the top.
                let mut found = mail_parse::parse_time_commands(&mail.text, rid);
                let (mut seen_in, mut seen_out) = (false, false);
                found.retain(|c| match c {
                    TimeCommand::CheckIn(_) => !std::mem::replace(&mut seen_in, true),
                    TimeCommand::CheckOut(_) => !std::mem::replace(&mut seen_out, true),
                });
                commands.extend(found.into_iter().map(|c| (mail.received_ms, c)));
            } else if !mail_parse::parse_time_commands(&mail.text, rid).is_empty() {
                tracing::warn!(
                    "{}: command ignored, sender not in OWNER_EMAILS ({} configured)",
                    rid,
                    owners.len()
                );
            }
        }

        if let Some(times) =
            mail_parse::resolve_times(reminders, commands, default_checkin, default_checkout)
        {
            out.insert(rid.clone(), times);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: &str = "From: Owner <owner@gmail.com>\r\nSubject: Fwd: change\r\nContent-Type: text/plain; charset=utf-8\r\n\r\ncheckout HMTEST12345 13:00\r\n";

    #[test]
    fn bare_address_handles_display_names() {
        assert_eq!(
            bare_address("\"Owner\" <Owner@Gmail.com>"),
            "owner@gmail.com"
        );
        assert_eq!(bare_address("automated@airbnb.com"), "automated@airbnb.com");
    }

    #[test]
    fn parses_stored_raw_mail() {
        let mail = parse_raw(RAW, 42).unwrap();
        assert_eq!(mail.from, "owner@gmail.com");
        assert_eq!(mail.subject, "Fwd: change");
        assert_eq!(mail.received_ms, 42);
        assert!(mail.text.contains("checkout HMTEST12345 13:00"));
    }

    #[test]
    fn picks_text_part_of_multipart_mail() {
        let raw = "From: automated@airbnb.com\r\nSubject: Canceled: Reservation HMTEST12345 for Sep 1\r\nContent-Type: multipart/alternative; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nplain body\r\n--b\r\nContent-Type: text/html\r\n\r\n<p>html</p>\r\n--b--\r\n";
        let mail = parse_raw(raw, 1).unwrap();
        assert_eq!(mail.text.trim(), "plain body");
    }

    #[test]
    fn key_timestamp_reads_the_millisecond_prefix() {
        assert_eq!(key_timestamp("mail:1789600000000:abc"), Some(1789600000000));
        assert_eq!(key_timestamp("other"), None);
    }

    #[test]
    fn times_come_from_owner_and_platform_only() {
        let mails = vec![
            Mail {
                from: "owner@gmail.com".into(),
                subject: String::new(),
                received_ms: 200,
                text: "checkout HMTEST12345 13:00".into(),
            },
            // A guest-style line from another sender must not change times.
            Mail {
                from: "guest@example.com".into(),
                subject: String::new(),
                received_ms: 300,
                text: "checkout HMTEST12345 09:00".into(),
            },
        ];
        let rids = vec!["HMTEST12345".to_string()];
        let out = reservation_times(&mails, &rids, "owner@gmail.com", "15:00", "10:00");
        assert_eq!(out["HMTEST12345"].checkout_time, "13:00");
        assert_eq!(out["HMTEST12345"].checkin_time, "15:00");
    }

    #[test]
    fn first_checkout_in_newest_message_wins() {
        // Same message holds a new instruction on top and an older one below it.
        let mails = vec![Mail {
            from: "owner@gmail.com".into(),
            subject: String::new(),
            received_ms: 500,
            text: "checkout HMTEST12345 13:00\n\nOn Sat, you wrote:\ncheckout HMTEST12345 01:00\n"
                .into(),
        }];
        let rids = vec!["HMTEST12345".to_string()];
        let out = reservation_times(&mails, &rids, "owner@gmail.com", "15:00", "10:00");
        assert_eq!(out["HMTEST12345"].checkout_time, "13:00");
    }

    #[test]
    fn cancellations_only_from_platform() {
        let mails = vec![
            Mail {
                from: PLATFORM_SENDER.into(),
                subject: "Canceled: Reservation HMTEST12345 for Sep 1".into(),
                received_ms: 1,
                text: String::new(),
            },
            Mail {
                from: "owner@gmail.com".into(),
                subject: "Canceled: Reservation HMTEST99999 for Sep 1".into(),
                received_ms: 1,
                text: String::new(),
            },
        ];
        let ids: Vec<String> = cancelled_codes(&mails).into_iter().collect();
        assert_eq!(ids, vec!["HMTEST12345".to_string()]);
    }
}

#[cfg(test)]
mod kv_tests {
    use super::{fetch_kv_mail, load_kv, KvConfig};
    use crate::test_support::{config, endpoints};
    use wiremock::matchers::{method, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const RAW: &str = "From: Automated <automated@airbnb.com>\r\nSubject: Reservation reminder\r\n\r\nCheck-in: 13:00\r\n";

    fn kv(server: &MockServer) -> KvConfig {
        KvConfig {
            api_base: endpoints(server).cloudflare,
            account_id: "acct".into(),
            namespace_id: "ns".into(),
            api_token: "token".into(),
        }
    }

    #[tokio::test]
    async fn reads_every_page_of_keys_then_every_message() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .and(query_param("cursor", "c2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": [{ "name": "mail:2000:b" }],
                "result_info": { "cursor": "" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": [{ "name": "mail:1000:a" }, { "no_name": true }],
                "result_info": { "cursor": "c2" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/values/mail%3A1000%3Aa$"))
            .respond_with(ResponseTemplate::new(200).set_body_string(RAW))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/values/mail%3A2000%3Ab$"))
            .respond_with(ResponseTemplate::new(200).set_body_string(RAW))
            .mount(&server)
            .await;

        let mails = fetch_kv_mail(&kv(&server)).await.unwrap();
        let mut stamps: Vec<i64> = mails.iter().map(|m| m.received_ms).collect();
        stamps.sort();
        assert_eq!(stamps, vec![1000, 2000]);
        assert!(mails.iter().all(|m| m.from == "automated@airbnb.com"));
    }

    #[tokio::test]
    async fn an_unreadable_message_is_skipped_not_fatal() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": [{ "name": "mail:5:gone" }], "result_info": { "cursor": "" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/values/"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(fetch_kv_mail(&kv(&server)).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_key_listing_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        assert!(fetch_kv_mail(&kv(&server)).await.is_err());
    }

    #[tokio::test]
    async fn load_reads_kv_only_when_cloudflare_is_a_listed_source() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": [], "result_info": { "cursor": "" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = config(&server);
        assert!(load_kv(&cfg).await.unwrap().is_empty());

        cfg.mail_sources.clear();
        // Not listed: no request is made, so the single expected call above is the only one.
        assert!(load_kv(&cfg).await.unwrap().is_empty());
    }

    #[test]
    fn kv_config_needs_all_three_settings() {
        let server_url = "http://localhost:1".to_string();
        let mut cfg = crate::models::Config::for_tests(crate::models::Endpoints {
            cloudflare: server_url,
            ..Default::default()
        });
        assert!(KvConfig::from_config(&cfg).is_some());
        cfg.cf_api_token.clear();
        assert!(KvConfig::from_config(&cfg).is_none());
    }
}

#[cfg(test)]
mod connector_tests {
    use super::*;
    use crate::models::Endpoints;
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn unknown_mail_sources_are_skipped() {
        let mut c = Config::for_tests(Endpoints::default());
        c.mail_sources = vec!["bogus".to_string(), "cloudflare".to_string()];
        assert_eq!(active_connectors(&c), vec![Connector::Cloudflare]);
    }

    #[test]
    fn a_message_with_only_html_has_no_plain_text() {
        let raw = "From: automated@airbnb.com\r\nSubject: hi\r\nContent-Type: text/html\r\n\r\n<p>hi</p>\r\n";
        assert_eq!(parse_raw(raw, 0).unwrap().text, "");
    }

    #[tokio::test]
    async fn without_kv_credentials_no_mail_is_read() {
        let mut c = Config::for_tests(Endpoints::default());
        c.cf_api_token.clear();
        assert!(load_kv(&c).await.unwrap().is_empty());
    }

    #[test]
    fn only_the_first_check_in_from_the_owner_counts() {
        let owner = "owner@example.com";
        let mails = vec![Mail {
            from: owner.to_string(),
            subject: String::new(),
            received_ms: 2000,
            text: "checkin HMTWO1234 13:00\ncheckin HMTWO1234 14:00\n".to_string(),
        }];
        let times = reservation_times(&mails, &["HMTWO1234".to_string()], owner, "15:00", "10:00");
        assert_eq!(times["HMTWO1234"].checkin_time, "13:00");
    }

    #[tokio::test]
    async fn an_unreadable_stored_mail_is_skipped() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": [{ "name": "mail:1:a" }, { "name": "mail:2:b" }],
                "result_info": { "cursor": "" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/values/mail%3A1%3Aa$"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/values/mail%3A2%3Ab$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("From: x@example.com\r\n\r\nhi"),
            )
            .mount(&server)
            .await;
        let kv = KvConfig {
            api_base: server.uri(),
            account_id: "acct".to_string(),
            namespace_id: "ns".to_string(),
            api_token: "token".to_string(),
        };
        let mails = fetch_kv_mail(&kv).await.unwrap();
        assert_eq!(mails.len(), 1);
    }
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use wiremock::matchers::{method, path_regex, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn key_listing_follows_the_cursor_across_pages() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .and(query_param_is_missing("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": [{ "name": "mail:1:a" }],
                "result_info": { "cursor": "page2" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .and(query_param("cursor", "page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": [{ "name": "mail:2:b" }],
                "result_info": { "cursor": "" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/values/"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("From: x@example.com\r\n\r\nhi"),
            )
            .mount(&server)
            .await;
        let kv = KvConfig {
            api_base: server.uri(),
            account_id: "acct".to_string(),
            namespace_id: "ns".to_string(),
            api_token: "token".to_string(),
        };
        assert_eq!(fetch_kv_mail(&kv).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_key_listing_without_results_is_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/keys$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "result_info": { "cursor": "" } })),
            )
            .mount(&server)
            .await;
        let kv = KvConfig {
            api_base: server.uri(),
            account_id: "acct".to_string(),
            namespace_id: "ns".to_string(),
            api_token: "token".to_string(),
        };
        assert!(fetch_kv_mail(&kv).await.unwrap().is_empty());
    }

    #[test]
    fn a_stranger_without_commands_is_ignored_quietly() {
        let owner = "owner@example.com";
        let mails = vec![Mail {
            from: "stranger@example.com".to_string(),
            subject: String::new(),
            received_ms: 2000,
            text: "hello there".to_string(),
        }];
        let times = reservation_times(&mails, &["HMSTRANGE1".to_string()], owner, "15:00", "10:00");
        assert!(times.is_empty());
    }
}
