// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Orchestrates a single full synchronization cycle.

use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use uuid::Uuid;

use crate::{
    calendar::ColorPalette,
    domain::{Issue, TeamMember, WorkloadSnapshot, build_member_day_projection, projection_window},
    error::Error,
    nextcloud::{caldav::CalDavClient, entity_tag::EntityTag},
    state::{ManagedObject, RunCounters, RunRecord, StateRepository},
};

use super::{
    planner::{PlanInput, PlannedDelete, PlannedUpdate, RenderedEvent, plan_member_day_events},
    reconciler::reconcile,
};

/// The outcome of a single sync cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub fetched_issues: usize,
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
    /// One-time legacy cutover counters (zero after the first post-cutover run).
    pub legacy_truncated: usize,
    pub legacy_deleted: usize,
    pub workload: WorkloadSnapshot,
}

/// Parameters for one reconciliation cycle.
pub struct RunParams<'a> {
    pub source_id: &'a str,
    /// Normalized Redmine base URL (trailing slash) for issue links.
    pub redmine_base_url: &'a url::Url,
    pub issues: &'a [Issue],
    pub team: &'a [TeamMember],
    pub in_progress_status_ids: &'a [u64],
    pub additional_calendar_status_ids: &'a [u64],
    pub today: chrono::NaiveDate,
    /// Configured `calendar_days_ahead` horizon.
    pub calendar_days_ahead: u16,
    /// Timezone used for local calendar dates and the midnight guard.
    pub timezone: chrono_tz::Tz,
    pub colors: &'a ColorPalette,
    /// The timestamp used for `DTSTAMP`/`LAST-MODIFIED` in built events.
    pub dtstamp: DateTime<Utc>,
}

/// Runs one complete reconciliation cycle against the live calendar and SQLite.
///
/// Deletions are only attempted after UID and ownership are confirmed from the
/// `calendar-data` returned by the listing REPORT. Foreign objects are never touched.
///
/// # Errors
///
/// Propagates CalDAV, state, and calendar errors from the underlying operations.
pub async fn run_sync_once(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state: &StateRepository,
) -> Result<SyncOutcome, Error> {
    let state_rows = state.list_managed(params.source_id)?;
    let (plan, workload) = build_plan(params, caldav, &state_rows).await?;
    ensure_same_local_date(params)?;
    apply_plan(ApplyPlan {
        params,
        caldav,
        state,
        plan,
        workload,
        run: Some((Uuid::new_v4().to_string(), now_rfc3339())),
    })
    .await
}

/// Computes a complete synchronization plan without writing CalDAV or SQLite.
///
/// # Errors
///
/// Propagates CalDAV and calendar errors. `state_rows` may be empty when the
/// state database does not exist.
pub async fn build_plan_only(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state_rows: &[ManagedObject],
) -> Result<(super::planner::SyncPlan, WorkloadSnapshot), Error> {
    build_plan(params, caldav, state_rows).await
}

/// Computes a complete synchronization plan without writing CalDAV or SQLite.
///
/// # Errors
///
/// Propagates CalDAV and calendar errors. `state_rows` may be empty when the
/// state database does not exist.
pub async fn run_sync_dry_run(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state_rows: &[ManagedObject],
) -> Result<(SyncOutcome, super::planner::SyncPlan), Error> {
    let (plan, workload) = build_plan(params, caldav, state_rows).await?;
    Ok((
        SyncOutcome {
            fetched_issues: params.issues.len(),
            created: plan.creates.len(),
            updated: plan.updates.len(),
            deleted: plan.deletes.len(),
            legacy_truncated: plan.legacy_truncations.len(),
            legacy_deleted: plan.legacy_deletes.len(),
            workload,
        },
        plan,
    ))
}

async fn build_plan(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state_rows: &[ManagedObject],
) -> Result<(super::planner::SyncPlan, WorkloadSnapshot), Error> {
    let window = projection_window(params.today, params.calendar_days_ahead)
        .map_err(|error| Error::CalendarPayload(error.to_string()))?;
    let projection = build_member_day_projection(
        params.issues,
        params.team,
        params.in_progress_status_ids,
        params.additional_calendar_status_ids,
        window,
        params.timezone,
    );
    let desired = plan_member_day_events(
        &PlanInput {
            source_id: params.source_id,
            redmine_base_url: params.redmine_base_url,
            issues: params.issues,
            team: params.team,
            in_progress_status_ids: params.in_progress_status_ids,
            additional_calendar_status_ids: params.additional_calendar_status_ids,
            today: params.today,
            calendar_days_ahead: params.calendar_days_ahead,
            timezone: params.timezone,
            colors: params.colors,
            dtstamp: params.dtstamp,
        },
        &projection,
    )?;

    // Current state from the live calendar and from SQLite. Only managed objects
    // (correct prefix) are considered; foreign objects are never touched.
    let current: Vec<crate::nextcloud::multistatus::Resource> = caldav
        .list_mutable_resources(params.today, params.timezone, window.end_exclusive)
        .await?;
    let plan = reconcile(
        params.source_id,
        desired,
        &current,
        state_rows,
        params.today,
        params.timezone,
        params.dtstamp,
    )?;

    Ok((plan, projection_today_snapshot(&projection)))
}

/// The current workload as a view over the projection's today cells: one thin
/// conversion instead of a second independent WIP implementation. Overdue is
/// an independent diagnostic (in-progress issues with `due < today`) that
/// never affects the member-day WIP level.
fn projection_today_snapshot(projection: &crate::domain::MemberDayProjection) -> WorkloadSnapshot {
    let day_count = projection.window.day_count();
    let mut members = Vec::with_capacity(projection.members.len());
    for (member_index, member) in projection.members.iter().enumerate() {
        let cell = &projection.cells[member_index * day_count];
        members.push(crate::domain::MemberWorkload {
            member: member.clone(),
            tracked_issue_indices: cell.issue_indices.clone(),
            in_progress_issue_count: cell.in_progress_count,
            overdue_issue_count: cell.overdue_count,
            level: cell.level,
        });
    }
    WorkloadSnapshot {
        members,
        diagnostics: crate::domain::WorkloadDiagnostics {
            issues_unassigned: projection.diagnostics.unassigned,
            issues_outside_team: projection.diagnostics.outside_team,
            issues_without_dates: 0,
            issues_invalid_date_range: projection.diagnostics.invalid_date_ranges,
        },
    }
}

/// Refuses to write when the local calendar date has rolled over since the
/// run started (midnight guard): every planned object date would be stale.
fn ensure_same_local_date(params: &RunParams<'_>) -> Result<(), Error> {
    let actual = Utc::now().with_timezone(&params.timezone).date_naive();
    if actual != params.today {
        return Err(Error::CalendarDateRolledOver {
            expected: params.today.format("%Y-%m-%d").to_string(),
            actual: actual.format("%Y-%m-%d").to_string(),
        });
    }
    Ok(())
}

/// The per-request midnight guard: re-checks the local date right before each
/// remote mutation so a slow cycle never writes objects dated for a day that
/// has already passed.
fn assert_date_guard(params: &RunParams<'_>, operation: &str) -> Result<(), Error> {
    ensure_same_local_date(params).map_err(|_| Error::CalendarDateRolledOver {
        expected: params.today.format("%Y-%m-%d").to_string(),
        actual: format!("{operation} blocked by the midnight guard"),
    })
}

/// The inputs for applying one reconciliation plan to CalDAV and SQLite.
struct ApplyPlan<'a> {
    params: &'a RunParams<'a>,
    caldav: &'a CalDavClient,
    state: &'a StateRepository,
    plan: super::planner::SyncPlan,
    workload: WorkloadSnapshot,
    run: Option<(String, String)>,
}

/// Applies the reconciliation plan to CalDAV and SQLite.
async fn apply_plan(inputs: ApplyPlan<'_>) -> Result<SyncOutcome, Error> {
    let ApplyPlan {
        params,
        caldav,
        state,
        plan,
        workload,
        run,
    } = inputs;
    let mut outcome = SyncOutcome {
        fetched_issues: params.issues.len(),
        created: 0,
        updated: 0,
        deleted: 0,
        legacy_truncated: 0,
        legacy_deleted: 0,
        workload,
    };
    let mut deletes: Vec<(String, String, String)> = plan
        .orphaned_state
        .iter()
        .map(|orphan| {
            (
                params.source_id.to_owned(),
                orphan.kind.clone(),
                orphan.object_id.clone(),
            )
        })
        .collect();
    let parallelism = caldav.max_parallel_requests();
    // All successful remote operations are accumulated and persisted in ONE
    // state transaction at the end (crash-consistent batch).
    let mut upserts: Vec<crate::state::ManagedObject> = Vec::new();

    for (event, etag) in apply_creates(params, caldav, plan.creates, parallelism).await? {
        upserts.push(managed_object(params.source_id, &event, etag));
        outcome.created += 1;
    }
    for (event, etag) in apply_updates(params, caldav, plan.updates, parallelism).await? {
        upserts.push(managed_object(params.source_id, &event, etag));
        outcome.updated += 1;
    }
    // One-time legacy cutover: truncate straddling objects first (the only
    // mutation that preserves their past), then delete future-only ones.
    let truncated =
        apply_legacy_truncations(params, caldav, plan.legacy_truncations, parallelism).await?;
    for truncation in &truncated {
        deletes.push((
            params.source_id.to_owned(),
            truncation.kind.clone(),
            truncation.object_id.clone(),
        ));
    }
    outcome.updated += truncated.len();
    outcome.legacy_truncated = truncated.len();
    let legacy_deleted =
        apply_legacy_deletes(params, caldav, plan.legacy_deletes, parallelism).await?;
    for deletion in &legacy_deleted {
        deletes.push((
            params.source_id.to_owned(),
            deletion.kind.clone(),
            deletion.object_id.clone(),
        ));
    }
    outcome.deleted += legacy_deleted.len();
    outcome.legacy_deleted = legacy_deleted.len();
    for deletion in apply_deletes(params, caldav, plan.deletes, parallelism).await? {
        deletes.push((
            params.source_id.to_owned(),
            deletion.kind,
            deletion.object_id,
        ));
        outcome.deleted += 1;
    }

    // One transaction for every state change of the cycle, including the
    // journal row: objects and their run record commit together or not at all.
    let record = run.map(|(run_id, started_at)| RunRecord {
        run_id,
        started_at,
        counters: RunCounters {
            fetched_issues: i64::try_from(outcome.fetched_issues).ok(),
            created_objects: i64::try_from(outcome.created).ok(),
            updated_objects: i64::try_from(outcome.updated).ok(),
            deleted_objects: i64::try_from(outcome.deleted).ok(),
        },
    });
    state.apply_batch(&upserts, &deletes, record)?;
    Ok(outcome)
}

/// Creates every planned object with bounded concurrency.
async fn apply_creates(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    creates: Vec<RenderedEvent>,
    parallelism: usize,
) -> Result<Vec<(RenderedEvent, EntityTag)>, Error> {
    let mut upserts = Vec::new();
    let mut pending = stream::iter(creates)
        .map(|event| async move {
            assert_date_guard(params, "create")?;
            let result = caldav
                .create_resource(event.desired.name(), &event.ics)
                .await;
            crate::telemetry::record_caldav("create", result.is_ok());
            result.map(|etag| (event, etag))
        })
        .buffer_unordered(parallelism);
    while let Some(result) = pending.next().await {
        upserts.push(result?);
    }
    Ok(upserts)
}

/// Updates every planned object with bounded concurrency.
async fn apply_updates(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    updates: Vec<PlannedUpdate>,
    parallelism: usize,
) -> Result<Vec<(RenderedEvent, EntityTag)>, Error> {
    let mut upserts = Vec::new();
    let mut pending = stream::iter(updates)
        .map(|update| async move {
            assert_date_guard(params, "update")?;
            let result = caldav
                .update_resource(update.event.desired.name(), &update.etag, &update.event.ics)
                .await;
            crate::telemetry::record_caldav("update", result.is_ok());
            result.map(|new_etag| (update.event, new_etag))
        })
        .buffer_unordered(parallelism);
    while let Some(result) = pending.next().await {
        upserts.push(result?);
    }
    Ok(upserts)
}

/// Truncates every straddling legacy object (one-time cutover).
async fn apply_legacy_truncations(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    truncations: Vec<super::planner::PlannedLegacyTruncate>,
    parallelism: usize,
) -> Result<Vec<super::planner::PlannedLegacyTruncate>, Error> {
    let mut done = Vec::new();
    let mut pending = stream::iter(truncations)
        .map(|truncation| async move {
            assert_date_guard(params, "legacy truncate")?;
            let result = caldav
                .update_resource(&truncation.name, &truncation.etag, &truncation.ics)
                .await;
            crate::telemetry::record_caldav("update", result.is_ok());
            result.map(|_etag| truncation)
        })
        .buffer_unordered(parallelism);
    while let Some(result) = pending.next().await {
        done.push(result?);
    }
    Ok(done)
}

/// Deletes every future-only legacy object (one-time cutover).
async fn apply_legacy_deletes(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    deletions: Vec<super::planner::PlannedLegacyDelete>,
    parallelism: usize,
) -> Result<Vec<super::planner::PlannedLegacyDelete>, Error> {
    let mut removed = Vec::new();
    let mut pending = stream::iter(deletions)
        .map(|deletion| async move {
            assert_date_guard(params, "legacy delete")?;
            let result = caldav.delete_resource(&deletion.name, &deletion.etag).await;
            crate::telemetry::record_caldav("delete", result.is_ok());
            result.map(|()| deletion)
        })
        .buffer_unordered(parallelism);
    while let Some(result) = pending.next().await {
        removed.push(result?);
    }
    Ok(removed)
}

/// Deletes every ownership-verified planned object with bounded concurrency.
async fn apply_deletes(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    deletes: Vec<PlannedDelete>,
    parallelism: usize,
) -> Result<Vec<PlannedDelete>, Error> {
    let mut removed = Vec::new();
    let mut pending = stream::iter(deletes)
        .map(|deletion| async move {
            assert_date_guard(params, "delete")?;
            let result = caldav.delete_resource(&deletion.name, &deletion.etag).await;
            crate::telemetry::record_caldav("delete", result.is_ok());
            result.map(|()| deletion)
        })
        .buffer_unordered(parallelism);
    while let Some(result) = pending.next().await {
        removed.push(result?);
    }
    Ok(removed)
}

fn managed_object(source_id: &str, event: &RenderedEvent, etag: EntityTag) -> ManagedObject {
    ManagedObject {
        source_id: source_id.to_owned(),
        object_kind: event.desired.kind().as_str().to_owned(),
        object_id: event.desired.object_id().to_string(),
        href: event.desired.name().to_owned(),
        uid: event.desired.uid().to_owned(),
        etag: Some(etag),
        payload_hash: event.desired.payload_hash.clone(),
        sequence: event.sequence,
    }
}

fn now_rfc3339() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}
