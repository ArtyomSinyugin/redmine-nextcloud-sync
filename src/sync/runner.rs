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
    state::{ManagedObject, RunCounters, StateRepository},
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
    /// When `true`, the plan is computed but no CalDAV writes occur.
    pub dry_run: bool,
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
    pub dry_run: bool,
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
            dry_run: self.dry_run,
            dtstamp: self.dtstamp,
        }
    }
}

/// Runs one complete reconciliation cycle against the live calendar and SQLite.
///
/// Deletions are only attempted for objects whose ownership is confirmed either by a
/// reliable SQLite row or by fetching and inspecting the object's content. Foreign
/// objects (no managed prefix) are never touched.
///
/// # Errors
///
/// Propagates CalDAV, state, and calendar errors from the underlying operations.
pub async fn run_sync_once(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state: &StateRepository,
) -> Result<SyncOutcome, Error> {
    if params.dry_run {
        return reconcile_once(params, caldav, state).await;
    }

    let run_id = Uuid::new_v4().to_string();
    let started_at = now_rfc3339();
    state.start_run(&run_id, &started_at)?;

    let result = reconcile_once(params, caldav, state).await;

    match &result {
        Ok(outcome) => {
            let counters = RunCounters {
                fetched_issues: i64::try_from(outcome.fetched_issues).ok(),
                created_objects: i64::try_from(outcome.created).ok(),
                updated_objects: i64::try_from(outcome.updated).ok(),
                deleted_objects: i64::try_from(outcome.deleted).ok(),
            };
            state.finish_run(&run_id, "success", counters, None)?;
        }
        Err(error) => {
            let _ = state.finish_run(
                &run_id,
                "failure",
                RunCounters::default(),
                Some(&error.to_string()),
            );
        }
    }

    result
}

async fn reconcile_once(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state: &StateRepository,
) -> Result<SyncOutcome, Error> {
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
    );

    // Current state from the live calendar and from SQLite. Only managed objects
    // (correct prefix) are considered; foreign objects are never touched.
    let current: Vec<crate::nextcloud::multistatus::Resource> = caldav.list_resources().await?;
    let state_rows: Vec<ManagedObject> = state.list_managed(params.source_id)?;

    let plan = reconcile(
        params.source_id,
        desired,
        &current,
        &state_rows,
        params.dtstamp,
    )?;

    if params.dry_run {
        Ok(SyncOutcome {
            fetched_issues: params.issues.len(),
            created: plan.creates.len(),
            updated: plan.updates.len(),
            deleted: plan.deletes.len(),
            workload,
        })
    } else {
        apply_plan(params, caldav, state, plan, &current, &state_rows, workload).await
    }
}

/// Applies the reconciliation plan to CalDAV and SQLite.
async fn apply_plan(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state: &StateRepository,
    plan: super::planner::SyncPlan,
    current: &[crate::nextcloud::multistatus::Resource],
    state_rows: &[ManagedObject],
    workload: WorkloadSnapshot,
) -> Result<SyncOutcome, Error> {
    let mut outcome = SyncOutcome {
        fetched_issues: params.issues.len(),
        created: 0,
        updated: 0,
        deleted: 0,
        workload,
    };
    // Every update/delete in the plan refers to a resource observed in the live
    // listing; a missing ETag is an error, never a silent skip.
    let etags = index_etags(current)?;
    for orphan in &plan.orphaned_state {
        state.delete_managed(params.source_id, &orphan.kind, &orphan.object_id)?;
    }
    let parallelism = caldav.max_parallel_requests();
    // All successful remote operations are accumulated and persisted in ONE
    // state transaction at the end (crash-consistent batch).
    let mut upserts: Vec<crate::state::ManagedObject> = Vec::new();
    let mut deletes: Vec<(String, String, String)> = Vec::new();

    let mut creates = stream::iter(plan.creates)
        .map(|event| async move {
            let result = caldav.create_resource(&event.name, &event.ics).await;
            crate::telemetry::record_caldav("create", result.is_ok());
            result.map(|etag| (event, etag))
        })
        .buffer_unordered(parallelism);
    while let Some(result) = creates.next().await {
        let (event, etag) = result?;
        upserts.push(managed_object(params.source_id, &event, etag));
        outcome.created += 1;
    }
    let state_keys: std::collections::HashSet<(String, String)> = state_rows
        .iter()
        .map(|row| (row.object_kind.clone(), row.object_id.clone()))
        .collect();
    let mut updates = stream::iter(plan.updates)
        .map(|event| {
            let etag = live_etag(&etags, &event.name)?;
            let confirmed = state_keys
                .iter()
                .any(|(kind, id)| kind == &event.kind && id == &event.object_id);
            Ok::<_, Error>((event, etag, confirmed))
        })
        .map(|item| async move {
            let (event, etag, confirmed) = item?;
            if !confirmed {
                // No confirming SQLite row: prove ownership from the live
                // payload before overwriting it.
                match caldav.get_resource(&event.name).await {
                    Ok(body) if caldav.is_owned_payload(&body) => {}
                    Ok(_) => {
                        tracing::warn!(name = %event.name, "refusing to update unowned object");
                        return Err(Error::OwnershipConflict { name: event.name.clone() });
                    }
                    Err(error) => {
                        tracing::warn!(name = %event.name, %error, "could not verify ownership before update; skipping");
                        return Err(error);
                    }
                }
            }
            let result = caldav.update_resource(&event.name, &etag, &event.ics).await;
            crate::telemetry::record_caldav("update", result.is_ok());
            result.map(|new_etag| (event, new_etag))
        })
        .buffer_unordered(parallelism);
    while let Some(result) = updates.next().await {
        let (event, etag) = result?;
        upserts.push(managed_object(params.source_id, &event, etag));
        outcome.updated += 1;
    }
    let mut delete_ops = stream::iter(plan.deletes)
        .map(|deletion| {
            let etag = live_etag(&etags, &deletion.name)?;
            Ok::<_, Error>((deletion, etag))
        })
        .map(|item| async move {
            let (deletion, etag) = item?;
            // A SQLite row is metadata, not proof of ownership: the live
            // payload must carry both ownership markers before any DELETE.
            match caldav.get_resource(&deletion.name).await {
                Ok(body) if caldav.is_owned_payload(&body) => {}
                Ok(_) => {
                    tracing::warn!(name = %deletion.name, "refusing to delete unowned object");
                    return Ok(None);
                }
                Err(error) => {
                    tracing::warn!(name = %deletion.name, %error, "could not verify ownership before delete; skipping");
                    return Ok(None);
                }
            }
            let result = caldav.delete_resource(&deletion.name, &etag).await;
            crate::telemetry::record_caldav("delete", result.is_ok());
            result.map(|()| Some(deletion))
        })
        .buffer_unordered(parallelism);
    while let Some(result) = delete_ops.next().await {
        if let Some(PlannedDelete {
            kind, object_id, ..
        }) = result?
        {
            deletes.push((params.source_id.to_owned(), kind, object_id));
            outcome.deleted += 1;
        }
    }

    // One transaction for every state change of this cycle.
    state.apply_batch(&upserts, &deletes)?;
    Ok(outcome)
}

fn index_etags(
    resources: &[crate::nextcloud::multistatus::Resource],
) -> Result<std::collections::HashMap<String, EntityTag>, Error> {
    let mut etags = std::collections::HashMap::new();
    for resource in resources {
        let name = resource
            .href
            .rsplit('/')
            .next()
            .unwrap_or(&resource.href)
            .to_owned();
        match &resource.etag {
            Some(etag) => {
                etags.insert(name, etag.clone());
            }
            None => {
                return Err(Error::MissingEntityTag { resource: name });
            }
        }
    }
    Ok(etags)
}

/// Looks up the live ETag of a planned object; an absent entry is an error,
/// never a silent skip.
fn live_etag(
    etags: &std::collections::HashMap<String, EntityTag>,
    name: &str,
) -> Result<EntityTag, Error> {
    etags
        .get(name)
        .cloned()
        .ok_or_else(|| Error::MissingEntityTag {
            resource: name.to_owned(),
        })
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
