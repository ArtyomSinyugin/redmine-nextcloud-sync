// "CalDAV" is an acronym that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]
#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use redmine_nextcloud_sync::{
    config::Config,
    daemon,
    nextcloud::caldav::CalDavClient,
    redmine::Client as RedmineClient,
    state::StateRepository,
    sync::runner::{OwnedRunParams, run_sync_once},
};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Synchronizes Redmine WIP workload into a Nextcloud calendar"
)]
struct Cli {
    /// Path to the service configuration file.
    #[arg(
        long,
        global = true,
        default_value = "/etc/redmine-nextcloud-sync/config.toml"
    )]
    config: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the service until a shutdown signal arrives.
    Run,
    /// Perform a single synchronization cycle and exit.
    SyncOnce {
        /// Compute the plan without writing to CalDAV or the state database.
        #[arg(long)]
        dry_run: bool,
    },
    /// Verify configuration and connectivity without changing anything.
    Check {
        /// Create and immediately delete a technical test event.
        #[arg(long)]
        write_test: bool,
    },
    /// List Redmine issue statuses with their numeric ids.
    ListRedmineStatuses,
    /// List assignees of currently active issues (configuration aid only).
    ListActiveAssignees,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging();

    let config = Config::load(&cli.config)
        .with_context(|| format!("loading configuration {}", cli.config.display()))?;
    config.validate_runtime()?;

    match &cli.command {
        Command::Run => daemon::run(&config).await?,
        Command::SyncOnce { dry_run } => sync_once(&config, *dry_run).await?,
        Command::Check { write_test } => check(&config, *write_test).await?,
        Command::ListRedmineStatuses => list_redmine_statuses(&config).await?,
        Command::ListActiveAssignees => list_active_assignees(&config).await?,
    }

    Ok(())
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .json()
        .init();
}

fn read_secret(env_name: &str) -> Result<String> {
    std::env::var(env_name).with_context(|| format!("environment variable {env_name} is not set"))
}

fn build_clients(
    config: &Config,
) -> Result<(
    RedmineClient,
    CalDavClient,
    std::time::Duration,
    Option<std::path::PathBuf>,
)> {
    let api_key = read_secret(&config.redmine.api_key_env)?;
    let app_password = read_secret(&config.nextcloud.app_password_env)?;
    let timeout = std::time::Duration::from_secs(config.service.request_timeout_seconds);
    let ca_file = config
        .service
        .ca_file
        .clone()
        .filter(|path| !path.as_os_str().is_empty());

    let redmine = RedmineClient::new(
        &config.redmine,
        api_key,
        timeout,
        config.service.max_parallel_requests,
        ca_file.as_deref(),
    )?;
    let caldav = CalDavClient::new(
        &config.nextcloud,
        &config.service,
        &app_password,
        timeout,
        ca_file.as_deref(),
    )?;
    Ok((redmine, caldav, timeout, ca_file))
}

async fn sync_once(config: &Config, dry_run: bool) -> Result<()> {
    let (redmine, caldav, _, _) = build_clients(config)?;
    let state = StateRepository::open(&config.service.state_path)?;

    let issues = redmine.fetch_active_issues().await?;
    let tz_name = config.service.timezone.to_string();
    let tz: chrono_tz::Tz = tz_name.parse().with_context(|| "invalid timezone")?;
    let today = chrono::Utc::now().with_timezone(&tz).date_naive();

    let team: Vec<redmine_nextcloud_sync::domain::TeamMember> = config
        .team
        .members
        .iter()
        .map(|member| redmine_nextcloud_sync::domain::TeamMember {
            redmine_user_id: member.redmine_user_id,
            display_name: member.display_name.clone(),
            enabled: member.enabled,
        })
        .collect();

    let colors = redmine_nextcloud_sync::calendar::ColorPalette {
        free: config.colors.free.clone(),
        low: config.colors.low.clone(),
        normal: config.colors.normal.clone(),
        high: config.colors.high.clone(),
        overdue: config.colors.overdue.clone(),
    };

    let params = OwnedRunParams {
        source_id: config.service.source_id.clone(),
        redmine_base_url: config.redmine.base_url.to_string(),
        issues,
        team: team.clone(),
        in_progress_status_ids: config.redmine.in_progress_status_ids.clone(),
        today,
        colors,
        dry_run,
        dtstamp: chrono::Utc::now(),
    };

    let outcome = run_sync_once(&params.borrow(), &caldav, &state).await?;

    if dry_run {
        println!("Dry-run plan (no writes performed):");
        println!(
            "  create={} update={} delete={}",
            outcome.created, outcome.updated, outcome.deleted
        );
        let snapshot = redmine_nextcloud_sync::domain::calculate_workload(
            &params.issues,
            &team,
            &config.redmine.in_progress_status_ids,
            today,
        );
        for member in &snapshot.members {
            println!(
                "  member {} {}: active={} overdue={} load={:?}",
                member.member.redmine_user_id,
                member.member.display_name,
                member.active_issue_ids.len(),
                member.overdue_issue_count,
                member.level
            );
        }
    } else {
        println!(
            "Sync completed: fetched={} created={} updated={} deleted={}",
            outcome.fetched_issues, outcome.created, outcome.updated, outcome.deleted
        );
    }

    Ok(())
}

async fn check(config: &Config, write_test: bool) -> Result<()> {
    let (redmine, caldav, _, _) = build_clients(config)?;
    let state = StateRepository::open(&config.service.state_path)?;

    println!("configuration: ok");
    println!("secrets: api_key=[REDACTED] app_password=[REDACTED]");

    match redmine.fetch_issue_statuses().await {
        Ok(statuses) => println!("redmine: reachable, {} statuses visible", statuses.len()),
        Err(error) => bail!("redmine check failed: {error}"),
    }

    match caldav.check_calendar().await {
        Ok(resource) => println!("nextcloud calendar: ok (href={})", resource.href),
        Err(error) => bail!("nextcloud calendar check failed: {error}"),
    }

    println!(
        "state database: ok ({})",
        config.service.state_path.display()
    );
    let _ = state;

    if write_test {
        let uid = format!(
            "rm-{}-check-test-{}@redmine-nextcloud-sync",
            config.service.source_id,
            uuid::Uuid::new_v4()
        );
        let name = format!(
            "rm-{}-check-test-{}.ics",
            config.service.source_id,
            uuid::Uuid::new_v4().simple()
        );
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//ALT Team//redmine-nextcloud-sync//RU\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nDTSTART;VALUE=DATE:20260101\r\nDTEND;VALUE=DATE:20260102\r\nSUMMARY:redmine-nextcloud-sync write test\r\nTRANSP:TRANSPARENT\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            config.service.source_id
        );
        match caldav.create_resource(&name, &ics).await {
            Ok(etag) => {
                println!("write test: created {name}");
                if let Err(error) = caldav.delete_resource(&name, &etag).await {
                    bail!("write test: cleanup failed for {name}: {error}");
                }
                println!("write test: deleted {name}");
            }
            Err(error) => bail!("write test failed: {error}"),
        }
    } else {
        println!("write test: skipped (use --write-test to verify write access)");
    }

    Ok(())
}

async fn list_redmine_statuses(config: &Config) -> Result<()> {
    let (redmine, _, _, _) = build_clients(config)?;
    let statuses = redmine.fetch_issue_statuses().await?;
    let name = "Name";
    let closing = "Closing";
    println!("{:<6} {:<24} {}", "ID", name, closing);
    for status in statuses {
        println!("{:<6} {:<24} {}", status.id, status.name, status.is_closed);
    }
    Ok(())
}

async fn list_active_assignees(config: &Config) -> Result<()> {
    let (redmine, _, _, _) = build_clients(config)?;
    let issues = redmine.fetch_active_issues().await?;
    let mut assignees: std::collections::BTreeMap<u64, String> = std::collections::BTreeMap::new();
    for issue in &issues {
        if let Some(assignee) = &issue.assigned_to {
            assignees.insert(assignee.id, assignee.name.clone());
        }
    }
    if assignees.is_empty() {
        println!("no active issues with an assignee");
        return Ok(());
    }
    let name = "Name";
    println!("{:<8} {}", "ID", name);
    for (id, name) in &assignees {
        println!("{id:<8} {name}");
    }
    Ok(())
}
