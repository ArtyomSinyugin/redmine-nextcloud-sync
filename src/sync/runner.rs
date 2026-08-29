// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Orchestrates a single full synchronization cycle.

use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use uuid::Uuid;

use crate::{
    calendar::ColorPalette,
    domain::{Issue, TeamMember, WorkloadSnapshot, calculate_workload},
    error::Error,
    nextcloud::{caldav::CalDavClient, entity_tag::EntityTag},
    state::{ManagedObject, RunCounters, RunRecord, StateRepository},
};

use super::{
    planner::{DesiredEvent, PlanInput, PlannedDelete, plan_desired_events},
    reconciler::reconcile,
};

/// The outcome of a single sync cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub fetched_issues: usize,
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
    pub workload: WorkloadSnapshot,
}

/// Parameters for one reconciliation cycle.
pub struct RunParams<'a> {
    pub source_id: &'a str,
    pub redmine_base_url: &'a str,
    pub issues: &'a [Issue],
    pub team: &'a [TeamMember],
    pub in_progress_status_ids: &'a [u64],
    pub today: chrono::NaiveDate,
    pub colors: &'a ColorPalette,
    /// The timestamp used for `DTSTAMP`/`LAST-MODIFIED` in built events.
    pub dtstamp: DateTime<Utc>,
}

/// Builds a [`RunParams`] from owned values, borrowing them for `'static`.
///
/// Intended for tests and one-shot invocations where the caller keeps the owned
/// data alive for the duration of the sync. Not suitable when the borrowed data
/// must outlive the owning function.
pub struct OwnedRunParams {
    pub source_id: String,
    pub redmine_base_url: String,
    pub issues: Vec<Issue>,
    pub team: Vec<TeamMember>,
    pub in_progress_status_ids: Vec<u64>,
    pub today: chrono::NaiveDate,
    pub colors: ColorPalette,
    pub dtstamp: DateTime<Utc>,
}

impl OwnedRunParams {
    /// Borrows this owned parameter set as a [`RunParams`].
    #[must_use]
    pub fn borrow(&self) -> RunParams<'_> {
        RunParams {
            source_id: &self.source_id,
            redmine_base_url: &self.redmine_base_url,
            issues: &self.issues,
            team: &self.team,
            in_progress_status_ids: &self.in_progress_status_ids,
            today: self.today,
            colors: &self.colors,
            dtstamp: self.dtstamp,
        }
    }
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
pub async fn run_sync_dry_run(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state_rows: &[ManagedObject],
) -> Result<SyncOutcome, Error> {
    let (plan, workload) = build_plan(params, caldav, state_rows).await?;
    Ok(SyncOutcome {
        fetched_issues: params.issues.len(),
        created: plan.creates.len(),
        updated: plan.updates.len(),
        deleted: plan.deletes.len(),
        workload,
    })
}

async fn build_plan(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state_rows: &[ManagedObject],
) -> Result<(super::planner::SyncPlan, WorkloadSnapshot), Error> {
    let workload = calculate_workload(
        params.issues,
        params.team,
        params.in_progress_status_ids,
        params.today,
    );
    let desired = plan_desired_events(
        &PlanInput {
            source_id: params.source_id,
            redmine_base_url: params.redmine_base_url,
            issues: params.issues,
            team: params.team,
            in_progress_status_ids: params.in_progress_status_ids,
            today: params.today,
            colors: params.colors,
            dtstamp: params.dtstamp,
        },
        &workload,
    )?;

    // Current state from the live calendar and from SQLite. Only managed objects
    // (correct prefix) are considered; foreign objects are never touched.
    let current: Vec<crate::nextcloud::multistatus::Resource> = caldav.list_resources().await?;
    let plan = reconcile(
        params.source_id,
        desired,
        &current,
        state_rows,
        params.dtstamp,
    )?;

    Ok((plan, workload))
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

    for (event, etag) in apply_creates(caldav, plan.creates, parallelism).await? {
        upserts.push(managed_object(params.source_id, &event, etag));
        outcome.created += 1;
    }
    for (event, etag) in apply_updates(caldav, plan.updates, parallelism).await? {
        upserts.push(managed_object(params.source_id, &event, etag));
        outcome.updated += 1;
    }
    for deletion in apply_deletes(caldav, plan.deletes, parallelism).await? {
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
    caldav: &CalDavClient,
    creates: Vec<DesiredEvent>,
    parallelism: usize,
) -> Result<Vec<(DesiredEvent, EntityTag)>, Error> {
    let mut upserts = Vec::new();
    let mut pending = stream::iter(creates)
        .map(|event| async move {
            let result = caldav.create_resource(&event.name, &event.ics).await;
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
    caldav: &CalDavClient,
    updates: Vec<DesiredEvent>,
    parallelism: usize,
) -> Result<Vec<(DesiredEvent, EntityTag)>, Error> {
    let mut upserts = Vec::new();
    let mut pending = stream::iter(updates)
        .map(|event| async move {
            let etag = event.etag.clone().ok_or_else(|| Error::MissingEntityTag {
                resource: event.name.clone(),
            })?;
            let result = caldav.update_resource(&event.name, &etag, &event.ics).await;
            crate::telemetry::record_caldav("update", result.is_ok());
            result.map(|new_etag| (event, new_etag))
        })
        .buffer_unordered(parallelism);
    while let Some(result) = pending.next().await {
        upserts.push(result?);
    }
    Ok(upserts)
}

/// Deletes every ownership-verified planned object with bounded concurrency.
async fn apply_deletes(
    caldav: &CalDavClient,
    deletes: Vec<PlannedDelete>,
    parallelism: usize,
) -> Result<Vec<PlannedDelete>, Error> {
    let mut removed = Vec::new();
    let mut pending = stream::iter(deletes)
        .map(|deletion| async move {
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

fn managed_object(source_id: &str, event: &DesiredEvent, etag: EntityTag) -> ManagedObject {
    ManagedObject {
        source_id: source_id.to_owned(),
        object_kind: event.kind.clone(),
        object_id: event.object_id.clone(),
        href: event.name.clone(),
        uid: event.uid.clone(),
        etag: Some(etag),
        payload_hash: event.payload_hash.clone(),
        sequence: event.sequence,
    }
}

fn now_rfc3339() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}
