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
    redmine::{Client as RedmineClient, IssueStatusDto},
    state::{ManagedObject, StateRepository},
    sync::runner::{RunParams, run_sync_dry_run, run_sync_once},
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

    match &cli.command {
        Command::Run => {
            config.validate_runtime()?;
            daemon::run(&config).await?;
        }
        Command::SyncOnce { dry_run } => {
            config.validate_runtime()?;
            let mode = if *dry_run {
                ApplicationMode::DryRun
            } else {
                ApplicationMode::SyncWriter
            };
            sync_once(&Application::from_config(&config, mode)?, *dry_run).await?;
        }
        Command::Check { write_test } => {
            config.validate_runtime()?;
            check(
                &Application::from_config(&config, ApplicationMode::Check)?,
                *write_test,
            )
            .await?;
        }
        // Redmine-only commands need neither the Nextcloud secret nor the state DB.
        Command::ListRedmineStatuses => {
            let app = Application::from_config(&config, ApplicationMode::RedmineOnly)?;
            list_redmine_statuses(app.redmine).await?;
        }
        Command::ListActiveAssignees => {
            let app = Application::from_config(&config, ApplicationMode::RedmineOnly)?;
            list_active_assignees(&app.redmine, &app.in_progress_status_ids).await?;
        }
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

/// Shared runtime construction for CLI one-shots (the daemon keeps its own
/// `Runtime` builder with the same pieces).
struct Application {
    redmine: RedmineClient,
    caldav: Option<CalDavClient>,
    state: StateAccess,
    source_id: String,
    /// Normalized Redmine base URL (trailing slash) for issue links.
    redmine_base_url: url::Url,
    in_progress_status_ids: Vec<u64>,
    additional_calendar_status_ids: Vec<u64>,
    team: Vec<redmine_nextcloud_sync::domain::TeamMember>,
    colors: redmine_nextcloud_sync::calendar::ColorPalette,
    timezone: chrono_tz::Tz,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ApplicationMode {
    SyncWriter,
    DryRun,
    Check,
    RedmineOnly,
}

enum StateAccess {
    Writer(StateRepository),
    Snapshot(Vec<ManagedObject>),
    Empty,
    None,
}

impl Application {
    /// Builds only the clients and state access required by `mode`.
    fn from_config(config: &Config, mode: ApplicationMode) -> Result<Self> {
        let redmine = redmine_nextcloud_sync::bootstrap::redmine_client(config)?;
        let caldav = (mode != ApplicationMode::RedmineOnly)
            .then(|| redmine_nextcloud_sync::bootstrap::caldav_client(config))
            .transpose()?;
        let state = state_access(&config.service.state_path, &config.service.source_id, mode)?;
        Ok(Self {
            redmine,
            caldav,
            state,
            source_id: config.service.source_id.clone(),
            redmine_base_url: redmine_nextcloud_sync::redmine::normalize_base_url(
                &config.redmine.base_url,
            ),
            in_progress_status_ids: config.redmine.in_progress_status_ids.clone(),
            additional_calendar_status_ids: config.redmine.additional_calendar_status_ids.clone(),
            team: config.team_members(),
            colors: config.color_palette(),
            timezone: config.service.timezone,
        })
    }
}

fn state_access(
    path: &std::path::Path,
    source_id: &str,
    mode: ApplicationMode,
) -> Result<StateAccess> {
    Ok(match mode {
        ApplicationMode::SyncWriter => StateAccess::Writer(StateRepository::open(path)?),
        ApplicationMode::DryRun if path.exists() => {
            let state = StateRepository::open_read_only(path)?;
            StateAccess::Snapshot(state.list_managed(source_id)?)
        }
        ApplicationMode::DryRun => StateAccess::Empty,
        ApplicationMode::Check | ApplicationMode::RedmineOnly => StateAccess::None,
    })
}

async fn sync_once(app: &Application, dry_run: bool) -> Result<()> {
    let caldav = app
        .caldav
        .as_ref()
        .context("sync requires the Nextcloud client")?;
    let issues = app.redmine.fetch_tracked_issues().await?;
    let dtstamp = chrono::Utc::now();
    let params = RunParams {
        source_id: &app.source_id,
        redmine_base_url: &app.redmine_base_url,
        issues: &issues,
        team: &app.team,
        in_progress_status_ids: &app.in_progress_status_ids,
        today: dtstamp.with_timezone(&app.timezone).date_naive(),
        colors: &app.colors,
        dtstamp,
    };

    let outcome = match &app.state {
        StateAccess::Writer(state) if !dry_run => run_sync_once(&params, caldav, state).await?,
        StateAccess::Snapshot(rows) if dry_run => run_sync_dry_run(&params, caldav, rows).await?,
        StateAccess::Empty if dry_run => run_sync_dry_run(&params, caldav, &[]).await?,
        StateAccess::Writer(_)
        | StateAccess::Snapshot(_)
        | StateAccess::Empty
        | StateAccess::None => {
            bail!("invalid state access for sync mode")
        }
    };

    if dry_run {
        println!("Dry-run plan (no writes performed):");
        println!(
            "  create={} update={} delete={}",
            outcome.created, outcome.updated, outcome.deleted
        );
        for member in &outcome.workload.members {
            println!(
                "  member {} {}: tracked={} active={} overdue={} load={:?}",
                member.member.redmine_user_id,
                member.member.display_name,
                member.tracked_issue_indices.len(),
                member.in_progress_issue_count,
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

async fn check(app: &Application, write_test: bool) -> Result<()> {
    let caldav = app
        .caldav
        .as_ref()
        .context("check requires the Nextcloud client")?;

    println!("configuration: ok");
    println!("secrets: api_key=[REDACTED] app_password=[REDACTED]");

    let statuses = app
        .redmine
        .fetch_issue_statuses()
        .await
        .map_err(|error| anyhow::anyhow!("redmine check failed: {error}"))?;
    println!("redmine: reachable, {} statuses visible", statuses.len());
    report_status_ids(
        &app.in_progress_status_ids,
        &statuses,
        "in-progress status IDs",
    )?;
    report_status_ids(
        &app.additional_calendar_status_ids,
        &statuses,
        "additional calendar status IDs",
    )?;

    let issues = app
        .redmine
        .fetch_tracked_issues()
        .await
        .map_err(|error| anyhow::anyhow!("redmine snapshot check failed: {error}"))?;
    let today = chrono::Utc::now().with_timezone(&app.timezone).date_naive();
    let workload = redmine_nextcloud_sync::domain::calculate_workload(
        &issues,
        &app.team,
        &app.in_progress_status_ids,
        today,
    );
    let tracked_in_team = workload
        .members
        .iter()
        .map(|member| member.tracked_issue_indices.len())
        .sum::<usize>();
    let in_progress_in_team = workload
        .members
        .iter()
        .map(|member| member.in_progress_issue_count)
        .sum::<usize>();
    println!(
        "redmine snapshot: tracked_total={} tracked_in_team={} in_progress_in_team={} additional_in_team={} outside_team={} unassigned={}",
        issues.len(),
        tracked_in_team,
        in_progress_in_team,
        tracked_in_team - in_progress_in_team,
        workload.diagnostics.issues_outside_team,
        workload.diagnostics.issues_unassigned
    );
    if issues.is_empty() {
        println!(
            "redmine snapshot warning: no issues matched projectIds/tracked status IDs; verify filters and API visibility"
        );
    } else if in_progress_in_team == 0 && workload.diagnostics.issues_outside_team > 0 {
        println!(
            "redmine snapshot warning: no assignee matches teamMembers.redmineUserId; active assignees follow"
        );
        print_assignees(&issues);
    }

    match caldav.check_calendar().await {
        Ok(resource) => println!("nextcloud calendar: ok (href={})", resource.href),
        Err(error) => bail!("nextcloud calendar check failed: {error}"),
    }

    if write_test {
        let check_id = uuid::Uuid::new_v4();
        let uid = format!(
            "rm-{}-check-test-{}@redmine-nextcloud-sync",
            app.source_id, check_id
        );
        let name = format!("rm-{}-check-test-{}.ics", app.source_id, check_id.simple());
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//ALT Team//redmine-nextcloud-sync//RU\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nSEQUENCE:0\r\nDTSTAMP:20260101T000000Z\r\nDTSTART;VALUE=DATE:20260101\r\nDTEND;VALUE=DATE:20260102\r\nSUMMARY:redmine-nextcloud-sync write test\r\nTRANSP:TRANSPARENT\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            app.source_id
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

fn report_status_ids(configured: &[u64], statuses: &[IssueStatusDto], label: &str) -> Result<()> {
    let missing: Vec<u64> = configured
        .iter()
        .copied()
        .filter(|configured| !statuses.iter().any(|status| status.id == *configured))
        .collect();
    if missing.is_empty() {
        println!("{label}: ok");
        Ok(())
    } else {
        bail!("configured {label} are not visible: {missing:?}")
    }
}

async fn list_redmine_statuses(redmine: RedmineClient) -> Result<()> {
    let statuses = redmine.fetch_issue_statuses().await?;
    println!("{:<6} {:<24} Closing", "ID", "Name");
    for status in statuses {
        println!("{:<6} {:<24} {}", status.id, status.name, status.is_closed);
    }
    Ok(())
}

/// Lists assignees of in-progress (WIP) issues only; the tracked snapshot is
/// filtered locally because this command stays a configuration aid for WIP.
async fn list_active_assignees(
    redmine: &RedmineClient,
    in_progress_status_ids: &[u64],
) -> Result<()> {
    let issues = redmine.fetch_tracked_issues().await?;
    let active: Vec<redmine_nextcloud_sync::domain::Issue> = issues
        .into_iter()
        .filter(|issue| in_progress_status_ids.contains(&issue.status.id))
        .collect();
    print_assignees(&active);
    Ok(())
}

fn print_assignees(issues: &[redmine_nextcloud_sync::domain::Issue]) {
    let mut assignees: std::collections::BTreeMap<u64, String> = std::collections::BTreeMap::new();
    for issue in issues {
        if let Some(assignee) = &issue.assigned_to {
            assignees.insert(assignee.id, assignee.name.clone());
        }
    }
    if assignees.is_empty() {
        println!("no in-progress issues with an assignee");
        return;
    }
    println!("{:<8} Name", "ID");
    for (id, name) in &assignees {
        println!("{id:<8} {name}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_without_state_creates_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing/state.sqlite3");
        assert!(matches!(
            state_access(&path, "source", ApplicationMode::DryRun).expect("state access"),
            StateAccess::Empty
        ));
        assert!(!path.parent().expect("parent").exists());
        assert!(!path.with_extension("lock").exists());
    }

    #[test]
    fn dry_run_reads_existing_state_without_taking_writer_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        let writer = StateRepository::open(&path).expect("writer");
        let access = state_access(&path, "source", ApplicationMode::DryRun).expect("snapshot");
        assert!(matches!(access, StateAccess::Snapshot(rows) if rows.is_empty()));
        drop(writer);
    }

    #[test]
    fn check_does_not_open_or_create_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing/state.sqlite3");
        assert!(matches!(
            state_access(&path, "source", ApplicationMode::Check).expect("state access"),
            StateAccess::None
        ));
        assert!(!path.exists());
    }
}
