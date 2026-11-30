//! Runs the built binary as a process, covering `main` and start-up.

use std::process::{Command, Output};

fn run_binary(args: &[&str], configure: impl FnOnce(&mut Command)) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aloof-innkeep"));
    cmd.args(args)
        .env(
            "LOG_FILE",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/cli-test.log"),
        )
        .env("LOG_LEVEL", "error");
    configure(&mut cmd);
    cmd.output().expect("binary should run")
}

#[test]
fn help_prints_usage_and_exits_zero() {
    let out = run_binary(&["help"], |cmd| {
        cmd.env("GOOGLE_CALENDAR_ID", "calendar")
            .env("PROPERTY_CALENDAR_URL", "https://example.invalid/feed.ics")
            .env("CF_ACCOUNT_ID", "acct")
            .env("CF_KV_NAMESPACE_ID", "ns")
            .env("CF_API_TOKEN", "token");
    });
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("USAGE"));
}

#[test]
fn a_missing_property_calendar_url_is_reported_on_its_own() {
    let out = run_binary(&["help"], |cmd| {
        cmd.env("GOOGLE_CALENDAR_ID", "calendar")
            .env_remove("PROPERTY_CALENDAR_URL");
    });
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Error:"));
}

#[test]
fn optional_settings_fall_back_to_their_defaults() {
    // Run from a scratch directory so the default log file is written there.
    let out = run_binary(&["help"], |cmd| {
        cmd.current_dir(env!("CARGO_TARGET_TMPDIR"))
            .env("GOOGLE_CALENDAR_ID", "calendar")
            .env("PROPERTY_CALENDAR_URL", "https://example.invalid/feed.ics")
            .env("CF_ACCOUNT_ID", "acct")
            .env("CF_KV_NAMESPACE_ID", "ns")
            .env("CF_API_TOKEN", "token")
            .env("CLEANING_BUFFER_HOURS", " 4 ")
            .env_remove("LOG_FILE")
            .env_remove("LOG_LEVEL");
    });
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn missing_required_config_exits_one_with_an_error() {
    let out = run_binary(&["help"], |cmd| {
        cmd.env_remove("GOOGLE_CALENDAR_ID")
            .env_remove("PROPERTY_CALENDAR_URL");
    });
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Error:"));
}
