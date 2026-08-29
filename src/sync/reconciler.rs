// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Compares desired calendar objects against the current state to derive a plan.

use std::collections::{HashMap, HashSet};

use crate::{nextcloud::multistatus::Resource, state::ManagedObject};

use super::planner::{DesiredEvent, PlannedDelete, SyncPlan};

/// The result of reconciling desired state against current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileResult {
    pub plan: SyncPlan,
}

struct CurrentObject {
    name: String,
    kind: String,
    object_id: String,
    payload_hash: Option<String>,
    etag: Option<String>,
}

/// Reconciles the desired events against what is currently present.
///
/// All objects are keyed by their CalDAV resource **name** (the file name), which
/// is the ownership key the service controls (`rm-{source_id}-*`). This avoids any
/// dependence on the absolute DAV href, which varies per deployment.
///
/// * `current` — objects observed in the calendar (`PROPFIND Depth 1`); the caller
///   should pass only entries whose name carries this service's managed prefix.
/// * `state` — reliable rows from SQLite.
#[must_use]
pub fn reconcile(
    source_id: &str,
    desired: &[DesiredEvent],
    current: &[Resource],
    state: &[ManagedObject],
) -> ReconcileResult {
    let prefix = format!("rm-{source_id}-");

    let mut current_by_name: HashMap<String, CurrentObject> = HashMap::new();

    // SQLite rows are the reliable source of the payload hash.
    for managed in state {
        if managed.source_id != source_id {
            continue;
        }
        let name = resource_name_from_href(&managed.href);
        if !name.starts_with(&prefix) {
            continue;
        }
        current_by_name.insert(
            name.clone(),
            CurrentObject {
                name,
                kind: managed.object_kind.clone(),
                object_id: managed.object_id.clone(),
                payload_hash: Some(managed.payload_hash.clone()),
                etag: managed.etag.clone(),
            },
        );
    }

    // Calendar entries fill in anything SQLite does not know about.
    for resource in current {
        let name = resource_name_from_href(&resource.href);
        if !name.starts_with(&prefix) {
            continue;
        }
        if let Some(entry) = current_by_name.get_mut(&name) {
            // Refresh the ETag from the live listing.
            entry.etag.clone_from(&resource.etag);
        } else {
            let kind = infer_kind(&name);
            let object_id = infer_object_id(&name);
            current_by_name.insert(
                name.clone(),
                CurrentObject {
                    name,
                    kind,
                    object_id,
                    payload_hash: None,
                    etag: resource.etag.clone(),
                },
            );
        }
    }

    let desired_names: HashSet<&str> = desired.iter().map(|event| event.name.as_str()).collect();
    let mut plan = SyncPlan::default();

    // Creates and updates.
    for event in desired {
        match current_by_name.get(&event.name) {
            None => plan.creates.push(event.clone()),
            Some(current) => {
                let changed = match &current.payload_hash {
                    Some(stored) => stored != &event.payload_hash,
                    // No reliable hash (calendar-only or lost state): assume changed.
                    None => true,
                };
                if changed {
                    plan.updates.push(event.clone());
                }
            }
        }
    }

    // Deletes: current objects that are not in the desired set.
    for current in current_by_name.values() {
        if !desired_names.contains(current.name.as_str()) {
            plan.deletes.push(PlannedDelete {
                kind: current.kind.clone(),
                object_id: current.object_id.clone(),
                name: current.name.clone(),
            });
        }
    }

    ReconcileResult { plan }
}

/// Extracts the trailing file name from a DAV href.
fn resource_name_from_href(href: &str) -> String {
    href.rsplit('/').next().unwrap_or(href).to_owned()
}

/// Infers the object kind from a managed resource name.
fn infer_kind(name: &str) -> String {
    if name.contains("-summary-") {
        "member_summary".to_owned()
    } else {
        "task".to_owned()
    }
}

/// Infers the numeric object id from a managed resource name.
fn infer_object_id(name: &str) -> String {
    let without_ext = name.strip_suffix(".ics").unwrap_or(name);
    let digits = if let Some(pos) = without_ext.find("-issue-") {
        &without_ext[pos + "-issue-".len()..]
    } else if let Some(pos) = without_ext.find("-summary-") {
        &without_ext[pos + "-summary-".len()..]
    } else {
        return String::new();
    };
    digits.chars().take_while(char::is_ascii_digit).collect()
}

#[cfg(test)]
mod tests {
    use crate::{
        calendar::ColorPalette,
        domain::{Issue, Reference, TeamMember},
        nextcloud::multistatus::Resource,
        state::ManagedObject,
        sync::planner::{PlanInput, plan_desired_events},
    };

    use super::*;
    use chrono::{NaiveDate, TimeZone, Utc};

    const SOURCE: &str = "alt-orchestra";

    fn colors() -> ColorPalette {
        ColorPalette {
            free: "#607D8B".into(),
            low: "#43A047".into(),
            normal: "#F9A825".into(),
            high: "#E53935".into(),
            overdue: "#000000".into(),
        }
    }

    fn member(id: u64) -> TeamMember {
        TeamMember {
            redmine_user_id: id,
            display_name: format!("M{id}"),
            enabled: true,
        }
    }

    fn issue(id: u64, due_day: u32) -> Issue {
        Issue {
            id,
            project: Reference {
                id: 12,
                name: "P".into(),
            },
            status: Reference {
                id: 3,
                name: "В работе".into(),
            },
            assigned_to: Some(Reference {
                id: 17,
                name: "A".into(),
            }),
            start_date: None,
            due_date: Some(NaiveDate::from_ymd_opt(2026, 7, due_day).expect("date")),
            updated_on: Utc
                .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
                .single()
                .expect("ts"),
        }
    }

    fn desired_for(issue_id: u64) -> Vec<DesiredEvent> {
        let input = PlanInput {
            source_id: SOURCE,
            redmine_base_url: "https://r.test",
            issues: &[issue(issue_id, 24)],
            team: &[member(17)],
            in_progress_status_ids: &[3],
            today: NaiveDate::from_ymd_opt(2026, 7, 25).expect("date"),
            colors: &colors(),
            dtstamp: Utc
                .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
                .single()
                .expect("ts"),
        };
        plan_desired_events(&input)
    }

    fn state_row(name: &str, kind: &str, hash: &str) -> ManagedObject {
        ManagedObject {
            source_id: SOURCE.into(),
            object_kind: kind.into(),
            object_id: infer_object_id(name),
            href: format!("/remote.php/dav/calendars/x/team/{name}"),
            uid: format!("rm-{SOURCE}-{name}"),
            etag: Some("\"e\"".into()),
            payload_hash: hash.into(),
            sequence: 1,
            last_seen_run: "run-1".into(),
        }
    }

    #[test]
    fn empty_calendar_yields_creates_only() {
        let desired = desired_for(381);
        let result = reconcile(SOURCE, &desired, &[], &[]);
        assert_eq!(result.plan.creates.len(), desired.len());
        assert!(result.plan.updates.is_empty());
        assert!(result.plan.deletes.is_empty());
    }

    #[test]
    fn identical_state_yields_no_operations() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(&event.name, &event.kind, &event.payload_hash))
            .collect();
        let result = reconcile(SOURCE, &desired, &[], &state);
        assert_eq!(
            result.plan.operation_count(),
            0,
            "second run must be a no-op"
        );
    }

    #[test]
    fn changed_hash_yields_update() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(&event.name, &event.kind, "stale-hash"))
            .collect();
        let result = reconcile(SOURCE, &desired, &[], &state);
        assert_eq!(result.plan.updates.len(), desired.len());
        assert!(result.plan.creates.is_empty());
    }

    #[test]
    fn stale_state_object_is_deleted() {
        let desired: Vec<DesiredEvent> = vec![];
        let state = vec![state_row("rm-alt-orchestra-issue-381.ics", "task", "hash")];
        let result = reconcile(SOURCE, &desired, &[], &state);
        assert_eq!(result.plan.deletes.len(), 1);
        assert_eq!(result.plan.deletes[0].object_id, "381");
    }

    #[test]
    fn calendar_only_object_without_hash_is_updated_not_created() {
        // A managed object exists in the calendar but not in SQLite (state lost):
        // it must be re-written (update), never deleted blindly.
        let desired = desired_for(381);
        let current = vec![Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-381.ics".into(),
            etag: Some("\"live\"".into()),
            content_type: None,
        }];
        let result = reconcile(SOURCE, &desired, &current, &[]);
        // The task is present in the calendar -> update, not create; summary is new.
        assert!(result.plan.updates.iter().any(|u| u.object_id == "381"));
        assert!(!result.plan.creates.iter().any(|c| c.object_id == "381"));
    }

    #[test]
    fn foreign_resource_is_never_deleted() {
        let desired = desired_for(381);
        let foreign = Resource {
            href: "/remote.php/dav/calendars/x/team/manual-meeting.ics".into(),
            etag: Some("\"f\"".into()),
            content_type: None,
        };
        let result = reconcile(SOURCE, &desired, &[foreign], &[]);
        assert!(result.plan.deletes.is_empty());
    }

    #[test]
    fn other_source_object_is_never_deleted() {
        let desired = desired_for(381);
        let other = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-other-source-issue-1.ics".into(),
            etag: Some("\"o\"".into()),
            content_type: None,
        };
        let result = reconcile(SOURCE, &desired, &[other], &[]);
        assert!(result.plan.deletes.is_empty());
    }

    #[test]
    fn infer_object_id_handles_task_and_summary() {
        assert_eq!(infer_object_id("rm-alt-orchestra-issue-381.ics"), "381");
        assert_eq!(infer_object_id("rm-alt-orchestra-summary-17.ics"), "17");
    }
}
