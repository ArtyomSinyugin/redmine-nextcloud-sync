// "CalDAV" is an acronym that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! The long-running service: polling loop, graceful shutdown, observability.

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};

use crate::{
    calendar::ColorPalette,
    config::Config,
    domain::TeamMember,
    error::Error,
    http::{self, ReadinessState},
    nextcloud::caldav::CalDavClient,
    redmine::Client as RedmineClient,
    state::StateRepository,
    sync::runner::{Clock, RunParams, SystemClock, run_sync_once},
    telemetry::global_metrics,
};

/// Shared, `Send + Sync` configuration data for one service instance.
pub struct Runtime {
    pub redmine: RedmineClient,
    pub caldav: CalDavClient,
    pub state: StateRepository,
    pub readiness: Arc<ReadinessState>,
    pub team: Vec<TeamMember>,
    pub colors: ColorPalette,
    pub source_id: String,
    /// Normalized Redmine base URL (trailing slash) for issue links.
    pub redmine_base_url: url::Url,
    pub in_progress_status_ids: Vec<u64>,
    pub additional_calendar_status_ids: Vec<u64>,
    pub calendar_days_ahead: u16,
    pub poll_interval: Duration,
    pub listen_address: String,
    pub timezone: chrono_tz::Tz,
    /// The configured per-request timeout; part of the mutation-deadline margin.
    pub request_timeout_seconds: u64,
    /// Wall clock behind the midnight guard and mutation deadline (injectable
    /// in tests; production uses [`SystemClock`]).
    pub clock: Box<dyn Clock + Send + Sync>,
}

enum Exit {
    Signal,
    Http(Error),
    Poll(Error),
}

/// Builds clients and opens the state database for one service instance.
///
/// # Errors
///
/// Returns [`Error`] when a secret is missing, a client cannot be constructed,
/// or the state database cannot be opened.
pub fn build_runtime(config: &Config) -> Result<Runtime, Error> {
    // The daemon always needs both clients and the state database.
    let redmine = crate::bootstrap::redmine_client(config).map_err(|error| {
        Error::Configuration(crate::config::ConfigError::Validation(error.to_string()))
    })?;
    let caldav = crate::bootstrap::caldav_client(config).map_err(|error| {
        Error::Configuration(crate::config::ConfigError::Validation(error.to_string()))
    })?;
    let state = StateRepository::open(&config.service.state_path)?;

    Ok(Runtime {
        redmine,
        caldav,
        state,
        readiness: Arc::new(ReadinessState::default()),
        team: config.team_members(),
        colors: config.color_palette(),
        source_id: config.service.source_id.clone(),
        redmine_base_url: crate::redmine::normalize_base_url(&config.redmine.base_url),
        in_progress_status_ids: config.redmine.in_progress_status_ids.clone(),
        additional_calendar_status_ids: config.redmine.additional_calendar_status_ids.clone(),
        calendar_days_ahead: config.service.calendar_days_ahead,
        poll_interval: Duration::from_secs(config.service.poll_interval_seconds),
        listen_address: config.service.listen_address.clone(),
        timezone: config.service.timezone,
        request_timeout_seconds: config.service.request_timeout_seconds,
        clock: Box::<SystemClock>::default(),
    })
}

/// Runs a single sync cycle using the given timestamp for `today` and events.
/// Updates readiness state and Prometheus gauges.
///
/// # Errors
///
/// Propagates Redmine, CalDAV and state errors from the underlying operations.
pub async fn sync_cycle(
    runtime: &Runtime,
    dtstamp: DateTime<Utc>,
) -> Result<crate::sync::runner::SyncOutcome, Error> {
    let today = dtstamp.with_timezone(&runtime.timezone).date_naive();

    let issues = runtime
        .redmine
        .fetch_tracked_issues()
        .await
        .inspect_err(|error| {
            tracing::warn!(%error, "redmine snapshot failed; calendar state preserved");
        })?;

    let params = RunParams {
        source_id: &runtime.source_id,
        redmine_base_url: &runtime.redmine_base_url,
        issues: &issues,
        team: &runtime.team,
        in_progress_status_ids: &runtime.in_progress_status_ids,
        additional_calendar_status_ids: &runtime.additional_calendar_status_ids,
        today,
        calendar_days_ahead: runtime.calendar_days_ahead,
        timezone: runtime.timezone,
        colors: &runtime.colors,
        dtstamp,
        clock: runtime.clock.as_ref(),
        request_timeout_seconds: runtime.request_timeout_seconds,
    };

    let result = run_sync_once(&params, &runtime.caldav, &runtime.state).await;

    match &result {
        Ok(outcome) => {
            let metrics = global_metrics();
            metrics
                .runs_total
                .get_or_create(&crate::telemetry::RunKey {
                    result: "success".into(),
                })
                .inc();
            metrics
                .last_success_timestamp_seconds
                .set(dtstamp.timestamp());
            runtime.readiness.success(dtstamp.timestamp());
            update_gauges(&outcome.projection, &runtime.team);
        }
        Err(error) => {
            global_metrics()
                .runs_total
                .get_or_create(&crate::telemetry::RunKey {
                    result: "failure".into(),
                })
                .inc();
            runtime.readiness.failure(error);
        }
    }

    result
}

/// Updates the Prometheus gauges from the cycle's daily projection. The
/// `active_*` gauges count in-progress (WIP) issues of the today cells only;
/// `overdue_issues` is an independent diagnostic (in-progress with
/// `due < today`) that never affects the member-day WIP level.
fn update_gauges(projection: &crate::domain::MemberDayProjection, team: &[TeamMember]) {
    let metrics = global_metrics();
    let day_count = projection.window.day_count();
    // Today's cells are row 0 of each member's row-major block.
    let today_cells: Vec<(&crate::domain::TeamMember, &crate::domain::MemberDayCell)> = projection
        .members
        .iter()
        .enumerate()
        .map(|(index, member)| (member, &projection.cells[index * day_count]))
        .collect();
    let active_in_team: usize = today_cells
        .iter()
        .map(|(_, cell)| cell.in_progress_count)
        .sum();
    let overdue_in_team: usize = today_cells.iter().map(|(_, cell)| cell.overdue_count).sum();

    metrics
        .team_members
        .set(i64::try_from(team.iter().filter(|member| member.enabled).count()).unwrap_or(0));
    metrics
        .active_issues
        .set(i64::try_from(active_in_team).unwrap_or(0));
    metrics
        .overdue_issues
        .set(i64::try_from(overdue_in_team).unwrap_or(0));
    // `issues_without_dates` is no longer a diagnostic of the daily model:
    // undated tasks are open-ended rows, not data-quality problems.
    metrics.issues_without_dates.set(0);
    metrics
        .issues_invalid_date_range
        .set(i64::try_from(projection.diagnostics.invalid_date_ranges).unwrap_or(0));
    metrics
        .issues_unassigned
        .set(i64::try_from(projection.diagnostics.unassigned).unwrap_or(0));
    metrics
        .issues_outside_team
        .set(i64::try_from(projection.diagnostics.outside_team).unwrap_or(0));

    // prometheus-client has no per-family reset, so members that disappeared
    // from the configuration are explicitly zeroed instead of keeping a stale
    // value; present members are set to their current load.
    let loads: std::collections::HashMap<u64, (usize, usize)> = today_cells
        .iter()
        .map(|(member, cell)| {
            (
                member.redmine_user_id,
                (cell.in_progress_count, cell.overdue_count),
            )
        })
        .collect();
    metrics.set_member_workloads(team.iter().filter(|member| member.enabled).map(|member| {
        let (active, overdue) = loads
            .get(&member.redmine_user_id)
            .copied()
            .unwrap_or((0, 0));
        (member.redmine_user_id, active, overdue)
    }));
}

/// Runs the service until a shutdown signal arrives.
///
/// # Errors
///
/// Returns [`Error`] when the initial cycle fails fatally or the HTTP endpoint
/// cannot start; sync-cycle failures are logged and retried with backoff.
pub async fn run(config: &Config) -> Result<(), Error> {
    let runtime = std::sync::Arc::new(build_runtime(config)?);
    tracing::info!(
        source_id = %runtime.source_id,
        poll_interval_secs = runtime.poll_interval.as_secs(),
        "starting redmine-nextcloud-sync"
    );

    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let listen_address = runtime.listen_address.clone();
    let readiness = runtime.readiness.clone();
    let max_age = http::readiness_max_age(config.service.poll_interval_seconds);
    let mut http_task = tokio::spawn(http::serve(
        listen_address,
        readiness,
        max_age,
        cancel_rx.clone(),
    ));
    let mut loop_task = tokio::spawn(poll_loop(runtime, cancel_rx));
    let shutdown_timeout = Duration::from_secs(config.service.shutdown_timeout_seconds);

    let exit = tokio::select! {
        signal = wait_for_shutdown() => {
            signal?;
            tracing::info!("shutdown signal received; finishing in-flight work");
            Exit::Signal
        }
        result = &mut http_task => Exit::Http(task_error("http server", result)),
        result = &mut loop_task => Exit::Poll(match result {
            Ok(()) => Error::Service("poll loop stopped unexpectedly".to_owned()),
            Err(error) => Error::Service(format!("poll loop task failed: {error}")),
        }),
    };
    let _ = cancel_tx.send(true);

    match exit {
        Exit::Http(error) => {
            let _ = tokio::time::timeout(shutdown_timeout, loop_task).await;
            Err(error)
        }
        Exit::Poll(error) => {
            let _ = tokio::time::timeout(shutdown_timeout, http_task).await;
            Err(error)
        }
        Exit::Signal => tokio::time::timeout(shutdown_timeout, async {
            let (poll, http) = tokio::join!(loop_task, http_task);
            poll.map_err(|error| Error::Service(format!("poll loop task failed: {error}")))?;
            task_result("http server", http)
        })
        .await
        .map_err(|_| Error::Service("shutdown timed out".to_owned()))?,
    }
}

fn task_error(name: &str, result: Result<Result<(), Error>, tokio::task::JoinError>) -> Error {
    match result {
        Ok(Err(error)) => error,
        Ok(Ok(())) => Error::Service(format!("{name} stopped unexpectedly")),
        Err(error) => Error::Service(format!("{name} task failed: {error}")),
    }
}

fn task_result(
    name: &str,
    result: Result<Result<(), Error>, tokio::task::JoinError>,
) -> Result<(), Error> {
    result.map_err(|error| Error::Service(format!("{name} task failed: {error}")))?
}

/// Waits for SIGTERM/SIGINT (or, in embedded use, a cancellation token).
async fn wait_for_shutdown() -> Result<(), Error> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|source| Error::Service(format!("cannot install SIGTERM handler: {source}")))?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|source| Error::Service(format!("cannot install SIGINT handler: {source}")))?;

    tokio::select! {
        _ = sigterm.recv() => tracing::info!("received SIGTERM"),
        _ = sigint.recv() => tracing::info!("received SIGINT"),
    }
    Ok(())
}

/// The polling loop used by `run` and testable on its own.
///
/// Runs one cycle immediately, then repeats after `poll_interval` plus a small
/// random jitter; failed cycles back off exponentially up to five intervals.
/// Returns when `cancel` is set (after the current cycle finishes).
///
pub async fn poll_loop(runtime: Arc<Runtime>, mut cancel: tokio::sync::watch::Receiver<bool>) {
    let mut backoff = 0u32;

    loop {
        if *cancel.borrow_and_update() {
            return;
        }

        let started = std::time::Instant::now();
        let dtstamp = Utc::now();
        let result = sync_cycle(&runtime, dtstamp).await;
        global_metrics()
            .sync_duration_seconds
            .observe(started.elapsed().as_secs_f64());

        let succeeded = match &result {
            Ok(outcome) => {
                backoff = 0;
                let projection = &outcome.projection;
                let day_count = projection.window.day_count();
                // Today's cells are row 0 of each member's row-major block.
                let tracked_in_team: usize = projection
                    .members
                    .iter()
                    .enumerate()
                    .map(|(index, _)| projection.cells[index * day_count].issue_indices.len())
                    .sum();
                let in_progress_in_team: usize = projection
                    .members
                    .iter()
                    .enumerate()
                    .map(|(index, _)| projection.cells[index * day_count].in_progress_count)
                    .sum();
                tracing::info!(
                    run_id = %dtstamp,
                    fetched_issues = outcome.fetched_issues,
                    tracked_in_team,
                    in_progress_in_team,
                    issues_outside_team = projection.diagnostics.outside_team,
                    issues_unassigned = projection.diagnostics.unassigned,
                    created = outcome.created,
                    updated = outcome.updated,
                    deleted = outcome.deleted,
                    duration_ms = started.elapsed().as_millis(),
                    "sync completed"
                );
                if in_progress_in_team == 0 && projection.diagnostics.outside_team > 0 {
                    tracing::warn!(
                        fetched_issues = outcome.fetched_issues,
                        issues_outside_team = projection.diagnostics.outside_team,
                        "no Redmine assignee matches the enabled team; verify teamMembers.redmineUserId"
                    );
                }
                true
            }
            Err(error) => {
                backoff += 1;
                tracing::warn!(%error, "sync cycle failed; will retry");
                false
            }
        };

        let base = runtime.poll_interval.as_secs();
        let delay_secs = if succeeded {
            base
        } else {
            (base << backoff.min(3)).min(base * 5)
        };
        // Small random jitter so several instances do not poll in lockstep.
        let jitter_ms = rand::random_range(0..=1000);
        let delay = Duration::from_secs(delay_secs) + Duration::from_millis(jitter_ms);

        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            result = cancel.changed() => {
                let _ = result;
                return;
            }
        }
    }
}
