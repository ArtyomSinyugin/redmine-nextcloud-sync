// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Orchestrates a single full synchronization cycle.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::{
    calendar::ColorPalette,
    domain::{Issue, TeamMember},
    error::Error,
    nextcloud::caldav::CalDavClient,
    state::{ManagedObject, RunCounters, StateRepository},
};

use super::{
    planner::{DesiredEvent, PlanInput, PlannedDelete, plan_desired_events},
    reconciler::reconcile,
};

/// The outcome of a single sync cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncOutcome {
    pub fetched_issues: usize,
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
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
    let run_id = Uuid::new_v4().to_string();
    let started_at = now_rfc3339();
    state.start_run(&run_id, &started_at)?;

    let desired = plan_desired_events(&PlanInput {
        source_id: params.source_id,
        redmine_base_url: params.redmine_base_url,
        issues: params.issues,
        team: params.team,
        in_progress_status_ids: params.in_progress_status_ids,
        today: params.today,
        colors: params.colors,
        dtstamp: params.dtstamp,
    });

    // Current state from the live calendar and from SQLite. Only managed objects
    // (correct prefix) are considered; foreign objects are never touched.
    let listed = caldav.list_resources().await?;
    let current: Vec<crate::nextcloud::multistatus::Resource> = listed
        .into_iter()
        .filter(|resource| {
            resource
                .href
                .rsplit('/')
                .next()
                .is_some_and(|name| caldav.is_managed_name(name))
        })
        .collect();
    let state_rows: Vec<ManagedObject> = state.list_managed(params.source_id)?;

    let plan = reconcile(params.source_id, &desired, &current, &state_rows);

    let result = if params.dry_run {
        Ok(SyncOutcome {
            fetched_issues: params.issues.len(),
            created: plan.creates.len(),
            updated: plan.updates.len(),
            deleted: plan.deletes.len(),
        })
    } else {
        apply_plan(params, caldav, state, &plan, &current, &state_rows).await
    };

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

/// Applies the reconciliation plan to CalDAV and SQLite.
async fn apply_plan(
    params: &RunParams<'_>,
    caldav: &CalDavClient,
    state: &StateRepository,
    plan: &super::planner::SyncPlan,
    current: &[crate::nextcloud::multistatus::Resource],
    state_rows: &[ManagedObject],
) -> Result<SyncOutcome, Error> {
    let mut outcome = SyncOutcome {
        fetched_issues: params.issues.len(),
        created: 0,
        updated: 0,
        deleted: 0,
    };

    // ETag lookup for a resource name from the live listing.
    let etag_for = |name: &str| -> Option<String> {
        current
            .iter()
            .find(|resource| resource.href.rsplit('/').next().is_some_and(|n| n == name))
            .and_then(|resource| resource.etag.clone())
    };
    // Creates.
    for event in &plan.creates {
        match caldav.create_resource(&event.name, &event.ics).await {
            Ok(etag) => {
                persist(state, params.source_id, event, etag, 1)?;
                outcome.created += 1;
            }
            Err(error) => return Err(error),
        }
    }

    // Updates.
    for event in &plan.updates {
        let Some(etag) = etag_for(&event.name) else {
            continue;
        };
        match caldav.update_resource(&event.name, &etag, &event.ics).await {
            Ok(new_etag) => {
                let next_sequence = existing_sequence(state_rows, event);
                persist(state, params.source_id, event, new_etag, next_sequence)?;
                outcome.updated += 1;
            }
            Err(error) => return Err(error),
        }
    }

    // Deletes: only for objects we can confirm are ours.
    for deletion in &plan.deletes {
        let PlannedDelete {
            kind,
            object_id,
            name,
        } = deletion;

        let confirmed_by_state = state_rows
            .iter()
            .any(|row| row.object_id == *object_id && row.object_kind == *kind);
        if !confirmed_by_state {
            match caldav.get_resource(name).await {
                Ok(body) if caldav.is_owned_payload(&body) => {}
                Ok(_) => {
                    tracing::warn!(name = %name, "refusing to delete unowned object");
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        name = %name,
                        %error,
                        "could not verify ownership before delete; skipping"
                    );
                    continue;
                }
            }
        }

        let Some(etag) = etag_for(name) else {
            continue;
        };
        match caldav.delete_resource(name, &etag).await {
            Ok(()) => {
                state.delete_managed(params.source_id, kind, object_id)?;
                outcome.deleted += 1;
            }
            Err(error) => return Err(error),
        }
    }

    Ok(outcome)
}

fn persist(
    state: &StateRepository,
    source_id: &str,
    event: &DesiredEvent,
    etag: String,
    sequence: u32,
) -> Result<(), Error> {
    state.upsert_managed(&ManagedObject {
        source_id: source_id.to_owned(),
        object_kind: event.kind.clone(),
        object_id: event.object_id.clone(),
        href: event.name.clone(),
        uid: event.uid.clone(),
        etag: Some(etag),
        payload_hash: event.payload_hash.clone(),
        sequence,
    })?;
    Ok(())
}

fn existing_sequence(state_rows: &[ManagedObject], event: &DesiredEvent) -> u32 {
    state_rows
        .iter()
        .find(|row| row.object_id == event.object_id && row.object_kind == event.kind)
        .map_or(1, |row| row.sequence.saturating_add(1))
}

fn now_rfc3339() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}
