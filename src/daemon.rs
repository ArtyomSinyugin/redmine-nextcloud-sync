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
    sync::runner::{OwnedRunParams, run_sync_once},
    telemetry::global_metrics,
};

impl Runtime {
    /// The configured IANA timezone name.
    #[must_use]
    pub fn timezone_name(&self) -> &str {
        &self.timezone
    }
}

/// Shared, `Send + Sync` configuration data for one service instance.
pub struct Runtime {
    pub redmine: RedmineClient,
    pub caldav: CalDavClient,
    pub state: StateRepository,
    pub readiness: Arc<ReadinessState>,
    pub team: Vec<TeamMember>,
    pub colors: ColorPalette,
    pub source_id: String,
    pub redmine_base_url: String,
    pub in_progress_status_ids: Vec<u64>,
    pub poll_interval: Duration,
    pub listen_address: String,
    pub timezone: String,
}

/// Builds clients and opens the state database for one service instance.
///
/// # Errors
///
/// Returns [`Error`] when a secret is missing, a client cannot be constructed,
/// or the state database cannot be opened.
pub fn build_runtime(config: &Config) -> Result<Runtime, Error> {
    let api_key = std::env::var(&config.redmine.api_key_env).map_err(|_| {
        Error::Configuration(crate::config::ConfigError::Validation(format!(
            "environment variable {} is not set",
            config.redmine.api_key_env
        )))
    })?;
    let app_password = std::env::var(&config.nextcloud.app_password_env).map_err(|_| {
        Error::Configuration(crate::config::ConfigError::Validation(format!(
            "environment variable {} is not set",
            config.nextcloud.app_password_env
        )))
    })?;

    let timeout = Duration::from_secs(config.service.request_timeout_seconds);
    let ca_file: Option<&std::path::Path> = config
        .service
        .ca_file
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty());

    let redmine = RedmineClient::new(
        &config.redmine,
        api_key,
        timeout,
        config.service.max_parallel_requests,
        ca_file,
    )?;
    let caldav = CalDavClient::new(
        &config.nextcloud,
        &config.service,
        &app_password,
        timeout,
        ca_file,
    )?;
    let team = config
        .team
        .members
        .iter()
        .map(|member| TeamMember {
            redmine_user_id: member.redmine_user_id,
            display_name: member.display_name.clone(),
            enabled: member.enabled,
        })
        .collect();

    let colors = ColorPalette {
        free: config.colors.free.clone(),
        low: config.colors.low.clone(),
        normal: config.colors.normal.clone(),
        high: config.colors.high.clone(),
        overdue: config.colors.overdue.clone(),
    };

    let state = StateRepository::open(&config.service.state_path)?;

    Ok(Runtime {
        redmine,
        caldav,
        state,
        readiness: Arc::new(ReadinessState::default()),
        team,
        colors,
        source_id: config.service.source_id.clone(),
        redmine_base_url: config.redmine.base_url.to_string(),
        in_progress_status_ids: config.redmine.in_progress_status_ids.clone(),
        poll_interval: Duration::from_secs(config.service.poll_interval_seconds),
        listen_address: config.service.listen_address.clone(),
        timezone: config.service.timezone.to_string(),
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
    let tz_name = runtime.timezone_name();
    let tz: chrono_tz::Tz = tz_name.parse().map_err(|source| {
        Error::Configuration(crate::config::ConfigError::Validation(format!(
            "invalid timezone {tz_name}: {source}"
        )))
    })?;
    let today = Utc::now().with_timezone(&tz).date_naive();

    let issues = runtime
        .redmine
        .fetch_active_issues()
        .await
        .inspect_err(|error| {
            tracing::warn!(%error, "redmine snapshot failed; calendar state preserved");
            global_metrics()
                .redmine_requests_total
                .with_label_values(&["failure"])
                .inc();
        })?;

    let params = OwnedRunParams {
        source_id: runtime.source_id.clone(),
        redmine_base_url: runtime.redmine_base_url.clone(),
        issues,
        team: runtime.team.clone(),
        in_progress_status_ids: runtime.in_progress_status_ids.clone(),
        today,
        colors: runtime.colors.clone(),
        dry_run: false,
        dtstamp,
    };

    let owned_params = params;
    let result = run_sync_once(&owned_params.borrow(), &runtime.caldav, &runtime.state).await;

    match &result {
        Ok(_) => {
            global_metrics()
                .runs_total
                .with_label_values(&["success"])
                .inc();
            runtime.readiness.success(dtstamp.timestamp());
        }
        Err(error) => {
            global_metrics()
                .runs_total
                .with_label_values(&["failure"])
                .inc();
            runtime.readiness.failure(error.to_string());
        }
    }

    update_gauges(&owned_params);
    result
}

fn update_gauges(params: &OwnedRunParams) {
    let metrics = global_metrics();
    let snapshot = crate::domain::calculate_workload(
        &params.issues,
        &params.team,
        &params.in_progress_status_ids,
        params.today,
    );

    let active_in_team = snapshot
        .members
        .iter()
        .map(|m| m.active_issue_ids.len())
        .sum::<usize>();
    let overdue_in_team = snapshot
        .members
        .iter()
        .map(|m| m.overdue_issue_count)
        .sum::<usize>();

    metrics
        .team_members
        .set(i64::try_from(params.team.iter().filter(|m| m.enabled).count()).unwrap_or(0));
    metrics
        .active_issues
        .set(i64::try_from(active_in_team).unwrap_or(0));
    metrics
        .overdue_issues
        .set(i64::try_from(overdue_in_team).unwrap_or(0));
    metrics
        .issues_without_dates
        .set(i64::try_from(snapshot.diagnostics.issues_without_dates).unwrap_or(0));
    metrics
        .issues_invalid_date_range
        .set(i64::try_from(snapshot.diagnostics.issues_invalid_date_range).unwrap_or(0));
    metrics
        .issues_unassigned
        .set(i64::try_from(snapshot.diagnostics.issues_unassigned).unwrap_or(0));
    metrics
        .issues_outside_team
        .set(i64::try_from(snapshot.diagnostics.issues_outside_team).unwrap_or(0));

    for member in &snapshot.members {
        let id = member.member.redmine_user_id.to_string();
        metrics
            .member_active_issues
            .with_label_values(&[id.as_str()])
            .set(i64::try_from(member.active_issue_ids.len()).unwrap_or(0));
        metrics
            .member_overdue_issues
            .with_label_values(&[id.as_str()])
            .set(i64::try_from(member.overdue_issue_count).unwrap_or(0));
    }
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
    let http_task = tokio::spawn(http::serve(listen_address, readiness, max_age, cancel_rx));

    let (loop_tx, loop_rx) = tokio::sync::watch::channel(false);
    let loop_task = tokio::spawn(poll_loop(runtime, loop_rx));

    wait_for_shutdown().await?;
    tracing::info!("shutdown signal received; finishing in-flight work");
    let _ = loop_tx.send(true);
    // The current cycle finishes first (bounded by request timeouts).
    let _ = tokio::time::timeout(Duration::from_secs(120), loop_task).await;
    let _ = cancel_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), http_task).await;

    Ok(())
}

/// Waits for SIGTERM/SIGINT (or, in embedded use, a cancellation token).
async fn wait_for_shutdown() -> Result<(), Error> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|source| {
            Error::CalDavProtocol(format!("cannot install SIGTERM handler: {source}"))
        })?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|source| {
            Error::CalDavProtocol(format!("cannot install SIGINT handler: {source}"))
        })?;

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
/// # Errors
///
/// Returns [`Error::Shutdown`] when the loop is cancelled.
pub async fn poll_loop(
    runtime: Arc<Runtime>,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<(), Error> {
    let mut backoff = 0u32;

    loop {
        if *cancel.borrow_and_update() {
            return Err(Error::Shutdown);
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
                tracing::info!(
                    run_id = %dtstamp,
                    fetched_issues = outcome.fetched_issues,
                    created = outcome.created,
                    updated = outcome.updated,
                    deleted = outcome.deleted,
                    duration_ms = started.elapsed().as_millis(),
                    "sync completed"
                );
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
                return Err(Error::Shutdown);
            }
        }
    }
}
