//! Shared helpers for tests that talk to the external APIs through a mock server.
//! The key below is generated for tests only and signs nothing real.

use crate::models::{Config, Endpoints};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub const TEST_PRIVATE_KEY: &str = r"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCt7N5m7JdEVQsI
/zUinOZg48Uk4UUINenpSIVaLt8n6vX1TdZ6eym/RaDRsH5m+7/y85zrizz22PIR
iCEP1qUEk+DqXz9ZZyJbUZaauAOEC+A89JU/fe1hcxgiz2POFez8JLWJ6nsHalOG
av/gWH4pR+DUmAOdDh9hlzIFUSLFjzYmgKKXhGga2/l1808jumrSJ0JLhK6iVPA2
H5wk1q7M11f0ecR4LWnV1OATKLpbbchGMg2ClVOdsmeGe3TNtHdSmEWCy7fpO8aA
e9e9xB538CD2tjgz3SNGkOakulGXof6gLw6Ot+h3yFm1jL9h3GoZ60wS8rq+erKy
MzSz9f7lAgMBAAECggEAAtiJ6nlR37ecUSoFEQGsIFo7WKDjmKCMAqBVGqmcYHWv
AoCvsxXbh0QI2PcdF/f9ek8QdBpomNADpMdLZf9L+HD0ZwlZ16katHYd836lNuHC
qjF4IektO1RSVdSt/3C3tCF91sAFztRNzqvm1dSRp4D3IngxTCTV9rdHxYAAHgDn
71Dmjlu3BAZcBz+Ppj8c5qqWaz8Q71GDgab6ZoFLds2/dTHrVIUNwWoOC+SNIp73
f/RCx7hXxlGWnbU+GHAfF9rZpNBoSXfQ+l2BR003g6TtXUljL914zKcTdRnXbmta
rI2+yc1CB85hASbaGEBJBamFFDaIOhUY6VUCAYr0IQKBgQDVAGXdCV0ipFTd/jvH
2KuHbjqbvprl+XW0OPTzkYX53gcqkmuWouV7PbASCV2fgxLNvl6/X2VcpUVM9bNM
BosDb9wnmURCry+mSednloRtl2ES3t79uQ+WEeYAomOoE4BeX0AYMSo5nVknrXFn
AOViJFfjkDd2Nt1nmrYQ9fEuYQKBgQDRCREZEnmvvDfolLaDstF/+hxmUxKus6CG
x1NA6Wz0plUfRqGKMxrdtkG/gBJbxhqpDDWhDV/CY0caFschxqUF1nQwOy+O2R98
1QcWtlfuEoztpYybvKRbB/vJ//mxmz5h4lIn4NrR/ZvStlEq1Cfw3/kMfz5R4hMb
aScwPVF3BQKBgDbkEFwjAp5fzQMcdlltC98t1+q09wQXAm88UlvGf8lBn4UoEJPU
TOEyp4IuabMmuxzMV2xn8B4s9Sv9EYShFwf+trR5ue6ZaOUonHrEfkIjxb9wMfUe
0NZyrFwzfQ0eYXFwiHrziJcqZoRkHRpXT8W36fJaAwDy6KG/a/X4+3thAoGACg6G
nQ8vfY3vnqfw8/sZay/MR/v9LRyFP5a9YaUZUdfixoNuaCi3RS1sklsGBxZL2BA3
UE1FayO9mvq3j99vtw0vP9bJHfVCN45ELgqNxm1sDE7nqeJ0gdCrg3dmOu4+HRV3
YGXIAUxTP9r3orjcRxFvePNyOxxGUQ5JDWAV2EUCgYEAxccbyC+OWduFRjZ/szvj
6cNFYmAuk6lmqXr/4+MVFVvUM7FjZma8+wK2TeTyuof5KmeCr9i/iPV0DRVcyikx
8xUr2LphlSAi+Emyqfsm4Lly9mv5jq3GRa0dCE0NipL9+Nw52kod5hNHjEh0OIYT
ORuIm060Jt9SJoZ4/v5lH4A=
-----END PRIVATE KEY-----";

/// A service-account key JSON pointing at the mock server's token endpoint.
pub fn service_account_json() -> String {
    serde_json::json!({
        "client_email": "bot@example.iam.gserviceaccount.com",
        "private_key": TEST_PRIVATE_KEY,
    })
    .to_string()
}

/// Every external API base pointed at one mock server.
pub fn endpoints(server: &MockServer) -> Endpoints {
    Endpoints {
        google_calendar: server.uri(),
        google_token: format!("{}/token", server.uri()),
        seam: server.uri(),
        cloudflare: server.uri(),
    }
}

/// A test config whose external calls go to the mock server.
pub fn config(server: &MockServer) -> Config {
    Config::for_tests(endpoints(server))
}

/// Accept the Google service-account token exchange.
pub async fn mock_google_token(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "access_token": "test-access-token" })),
        )
        .mount(server)
        .await;
}

/// A booking event with fixed times, for tests that need one.
pub fn booking(id: &str) -> crate::models::CalendarEvent {
    use chrono::DateTime;
    crate::models::CalendarEvent {
        title: format!("Reserved - {id}"),
        description: format!("Reservation: {id}\nPhone Number (Last 4 Digits): 1234"),
        checkin: DateTime::parse_from_rfc3339("2999-01-10T15:00:00-08:00").unwrap().to_utc(),
        checkout: DateTime::parse_from_rfc3339("2999-01-12T10:00:00-08:00").unwrap().to_utc(),
        reservation_id: id.to_string(),
        booking_id: Some(id.to_string()),
    }
}

/// Mock a GET that finds an event by iCalUID, returning the given items.
pub async fn mock_find_by_uid(server: &MockServer, ical_uid: &str, items: serde_json::Value) {
    use wiremock::matchers::query_param;
    Mock::given(method("GET"))
        .and(path_regex(r"/events$"))
        .and(query_param("iCalUID", ical_uid))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "items": items })))
        .mount(server)
        .await;
}
