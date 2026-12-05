mod buffer;
mod commands;
mod event_filter;
mod google;
mod ics;
mod logger;
mod mail_parse;
mod mailbox;
mod models;
mod reconcile;
mod seam;
#[cfg(test)]
mod test_support;
mod tz;

use models::Config;
use std::env;
use std::error::Error;

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().collect();
    let code = match start(&args).await {
        Ok(()) => exit_code(logger::failure_count()),
        Err(err) => {
            eprintln!("Error: {err}");
            1
        }
    };
    std::process::exit(code);
}

/// Load configuration, start logging, and run the requested command.
async fn start(args: &[String]) -> Result<(), Box<dyn Error>> {
    let config = Config::from_env()?;
    logger::init_logger(&config.log_file, &config.log_level)?;
    config.warn_missing();
    run(args, &config).await
}

/// Dispatch one command line. `args[1]` names the command; `--dry-run` may appear anywhere.
async fn run(args: &[String], config: &Config) -> Result<(), Box<dyn Error>> {
    let command = args.get(1).map(String::as_str).unwrap_or("");
    let dry_run = args.iter().any(|arg| arg == "--dry-run");

    match command {
        "sync" => commands::sync_command(config, dry_run).await?,
        "create-codes" => commands::create_codes_command(config, dry_run).await?,
        "cancel" => commands::cancel_command(config, dry_run).await?,
        "seam-audit" => commands::seam_audit_command(config).await?,
        "audit" => commands::audit_command(config).await?,
        "title-report" => commands::title_report_command(config).await?,
        "" | "all" => {
            tracing::info!("Running full sync: ICS → Google → Seam");
            commands::sync_command(config, dry_run).await?;
            commands::cancel_command(config, dry_run).await?;
            commands::create_codes_command(config, dry_run).await?;
        }
        "help" | "--help" => print_help(),
        _ => eprintln!("Unknown command: {command}. Use 'help' for usage."),
    }
    Ok(())
}

fn print_help() {
    println!("aloof-innkeep — vacation rental calendar sync\n");
    println!("USAGE:");
    println!("  aloof-innkeep                    # Full run: sync, cancel, create codes");
    println!("  aloof-innkeep sync               # ICS → Google Calendar only");
    println!("  aloof-innkeep create-codes       # Google Calendar → Seam only");
    println!("  aloof-innkeep audit              # Read-only sync accuracy check");
    println!("  aloof-innkeep seam-audit         # Read-only lock code check vs calendar");
    println!(
        "  aloof-innkeep cancel             # Remove events + codes for cancelled reservations"
    );
    println!("  aloof-innkeep title-report       # Read-only: guest-count titles needed");
    println!("  aloof-innkeep --dry-run          # Preview any of the above");
}

/// Process exit status for a run that finished without a fatal error.
fn exit_code(failures: usize) -> i32 {
    if failures > 0 {
        tracing::error!("✗ Run finished with {} failure(s)", failures);
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{endpoints, mock_google_token};
    use wiremock::MockServer;

    fn args(list: &[&str]) -> Vec<String> {
        std::iter::once("aloof-innkeep")
            .chain(list.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn exit_code_is_zero_without_failures_and_one_with() {
        assert_eq!(exit_code(0), 0);
        assert_eq!(exit_code(1), 1);
        assert_eq!(exit_code(7), 1);
    }

    #[tokio::test]
    async fn help_and_unknown_commands_succeed_without_network() {
        let server = MockServer::start().await;
        let config = Config::for_tests(endpoints(&server));
        run(&args(&["help"]), &config).await.unwrap();
        run(&args(&["--help"]), &config).await.unwrap();
        run(&args(&["bogus"]), &config).await.unwrap();
    }

    #[tokio::test]
    async fn every_command_is_dispatched() {
        // Nothing is mocked, so each command fails at its first request. Reaching
        // the error proves the command was dispatched.
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        let config = Config::for_tests(endpoints(&server));
        for command in [
            "sync",
            "create-codes",
            "cancel",
            "seam-audit",
            "audit",
            "title-report",
            "all",
            "",
        ] {
            let result = run(&args(&[command, "--dry-run"]), &config).await;
            assert!(result.is_err(), "{command:?} should fail with no feed");
        }
    }
}

#[cfg(test)]
mod full_run_tests {
    use super::*;
    use crate::test_support::{
        config, ics_feed, mock_google_token, mock_kv_mails, mock_list_events, service_account_json,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn a_full_run_with_nothing_to_do_succeeds() {
        let server = MockServer::start().await;
        mock_google_token(&server).await;
        mock_list_events(&server, serde_json::json!([])).await;
        mock_kv_mails(&server, &[]).await;
        Mock::given(method("GET"))
            .and(path("/feed.ics"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ics_feed(&[])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/access_codes/list"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "access_codes": [] })),
            )
            .mount(&server)
            .await;
        let mut c = config(&server);
        c.google_service_account_json = service_account_json();
        c.property_calendar_url = format!("{}/feed.ics", server.uri());
        run(&["aloof-innkeep".to_string()], &c).await.unwrap();
        run(&["aloof-innkeep".to_string(), "all".to_string()], &c)
            .await
            .unwrap();
    }
}
