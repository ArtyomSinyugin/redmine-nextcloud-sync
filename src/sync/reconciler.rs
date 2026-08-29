// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Compares desired calendar objects against the current state to derive a plan.

use std::collections::{HashMap, HashSet};

use crate::{error::Error, nextcloud::multistatus::Resource, state::ManagedObject};

use super::planner::{DesiredEvent, PlannedDelete, SyncPlan};

struct CurrentObject {
    kind: String,
    object_id: String,
    payload_hash: Option<String>,
    sequence: u32,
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
///
/// # Errors
///
/// Returns [`Error::InvalidIssueData`] if a managed resource name cannot be parsed.
pub fn reconcile(
    source_id: &str,
    desired: Vec<DesiredEvent>,
    current: &[Resource],
    state: &[ManagedObject],
) -> Result<SyncPlan, Error> {
    let prefix = format!("rm-{source_id}-");
    let state_by_name: HashMap<&str, &ManagedObject> = state
        .iter()
        .filter(|row| row.source_id == source_id)
        .map(|row| (resource_name_from_href(&row.href), row))
        .collect();
    let mut current_by_name: HashMap<String, CurrentObject> = HashMap::new();
    for resource in current {
        let name = resource_name_from_href(&resource.href);
        if !name.starts_with(&prefix) {
            continue;
        }
        let managed = state_by_name.get(name).copied();
        current_by_name.insert(
            name.to_owned(),
            CurrentObject {
                kind: managed.map_or_else(|| infer_kind(name), |row| row.object_kind.clone()),
                object_id: managed
                    .map_or_else(|| infer_object_id(name), |row| row.object_id.clone()),
                payload_hash: managed.map(|row| row.payload_hash.clone()),
                sequence: managed.map_or(0, |row| row.sequence),
            },
        );
    }

    let desired_names: HashSet<String> = desired.iter().map(|event| event.name.clone()).collect();
    let mut plan = SyncPlan::default();

    // Creates and updates.
    for mut event in desired {
        match current_by_name.get(&event.name) {
            None => plan.creates.push(event),
            Some(current) => {
                let changed = match &current.payload_hash {
                    Some(stored) => stored != &event.payload_hash,
                    // No reliable hash (calendar-only or lost state): assume changed.
                    None => true,
                };
                if changed {
                    event.sequence = current.sequence.saturating_add(1);
                    set_sequence(&mut event)?;
                    plan.updates.push(event);
                }
            }
        }
    }

    // Deletes: current objects that are not in the desired set.
    for (name, current) in &current_by_name {
        if !desired_names.contains(name) {
            plan.deletes.push(PlannedDelete {
                kind: current.kind.clone(),
                object_id: current.object_id.clone(),
                name: name.clone(),
            });
        }
    }

    let live_names: HashSet<&str> = current_by_name.keys().map(String::as_str).collect();
    plan.orphaned_state = state_by_name
        .into_iter()
        .filter(|(name, _)| !live_names.contains(name))
        .map(|(name, row)| PlannedDelete {
            kind: row.object_kind.clone(),
            object_id: row.object_id.clone(),
            name: name.to_owned(),
        })
        .collect();

    Ok(plan)
}

fn set_sequence(event: &mut DesiredEvent) -> Result<(), Error> {
    let value_start = event
        .ics
        .find("SEQUENCE:")
        .map(|start| start + "SEQUENCE:".len())
        .ok_or_else(|| Error::CalendarPayload(format!("{} has no SEQUENCE", event.name)))?;
    let value_end = event.ics[value_start..]
        .find("\r\n")
        .map(|end| value_start + end)
        .ok_or_else(|| Error::CalendarPayload(format!("{} has malformed SEQUENCE", event.name)))?;
    event
        .ics
        .replace_range(value_start..value_end, &event.sequence.to_string());
    Ok(())
}

/// Extracts the trailing file name from a DAV href.
fn resource_name_from_href(href: &str) -> &str {
    href.rsplit('/').next().unwrap_or(href)
}

/// Infers the object kind from a managed resource name.
pub(crate) fn infer_kind(name: &str) -> String {
    if name.contains("-summary-") {
        "member_summary".to_owned()
    } else {
        "task".to_owned()
    }
}

/// Infers the numeric object id from a managed resource name.
pub(crate) fn infer_object_id(name: &str) -> String {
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
    use crate::nextcloud::EntityTag;
    use crate::sync::reconciler::infer_object_id;
    use chrono::{NaiveDate, TimeZone, Utc};

    const SOURCE: &str = "alt-orchestra";

    fn test_etag(raw: &str) -> Option<EntityTag> {
        EntityTag::parse(&format!("\"{raw}\""))
            .map(Some)
            .expect("valid tag")
    }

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
        let snapshot = crate::domain::calculate_workload(
            input.issues,
            input.team,
            input.in_progress_status_ids,
            input.today,
        );
        plan_desired_events(&input, &snapshot)
    }

    fn state_row(name: &str, kind: &str, hash: &str) -> ManagedObject {
        ManagedObject {
            source_id: SOURCE.into(),
            object_kind: kind.into(),
            object_id: infer_object_id(name),
            href: format!("/remote.php/dav/calendars/x/team/{name}"),
            uid: format!("rm-{SOURCE}-{name}"),
            etag: test_etag("e"),
            payload_hash: hash.into(),
            sequence: 1,
        }
    }

    #[test]
    fn empty_calendar_yields_creates_only() {
        let desired = desired_for(381);
        let desired_len = desired.len();
        let plan = reconcile(SOURCE, desired, &[], &[]).expect("plan");
        assert_eq!(plan.creates.len(), desired_len);
        assert!(plan.updates.is_empty());
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn sqlite_row_does_not_hide_missing_calendar_resource() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(&event.name, &event.kind, &event.payload_hash))
            .collect();
        let desired_len = desired.len();
        let plan = reconcile(SOURCE, desired, &[], &state).expect("plan");
        assert_eq!(plan.creates.len(), desired_len);
        assert_eq!(plan.orphaned_state.len(), desired_len);
    }

    #[test]
    fn identical_state_yields_no_operations() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(&event.name, &event.kind, &event.payload_hash))
            .collect();
        let current: Vec<Resource> = desired
            .iter()
            .map(|event| Resource {
                href: event.name.clone(),
                etag: test_etag("live"),
                content_type: None,
            })
            .collect();
        let plan = reconcile(SOURCE, desired, &current, &state).expect("plan");
        assert!(plan.creates.is_empty());
        assert!(plan.updates.is_empty());
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn changed_hash_yields_update() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(&event.name, &event.kind, "stale-hash"))
            .collect();
        let desired_len = desired.len();
        let current: Vec<Resource> = desired
            .iter()
            .map(|event| Resource {
                href: event.name.clone(),
                etag: test_etag("live"),
                content_type: None,
            })
            .collect();
        let plan = reconcile(SOURCE, desired, &current, &state).expect("plan");
        assert_eq!(plan.updates.len(), desired_len);
        assert!(plan.creates.is_empty());
        assert!(
            plan.updates
                .iter()
                .all(|event| { event.sequence == 2 && event.ics.contains("SEQUENCE:2\r\n") })
        );
    }

    #[test]
    fn stale_state_object_is_deleted() {
        let desired: Vec<DesiredEvent> = vec![];
        let state = vec![state_row("rm-alt-orchestra-issue-381.ics", "task", "hash")];
        let plan = reconcile(SOURCE, desired, &[], &state).expect("plan");
        assert!(plan.deletes.is_empty());
        assert_eq!(plan.orphaned_state[0].object_id, "381");
    }

    #[test]
    fn calendar_only_object_without_hash_is_updated_not_created() {
        // A managed object exists in the calendar but not in SQLite (state lost):
        // it must be re-written (update), never deleted blindly.
        let desired = desired_for(381);
        let current = vec![Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-381.ics".into(),
            etag: test_etag("live"),
            content_type: None,
        }];
        let plan = reconcile(SOURCE, desired, &current, &[]).expect("plan");
        // The task is present in the calendar -> update, not create; summary is new.
        assert!(plan.updates.iter().any(|u| u.object_id == "381"));
        assert!(!plan.creates.iter().any(|c| c.object_id == "381"));
    }

    #[test]
    fn foreign_resource_is_never_deleted() {
        let desired = desired_for(381);
        let foreign = Resource {
            href: "/remote.php/dav/calendars/x/team/manual-meeting.ics".into(),
            etag: test_etag("f"),
            content_type: None,
        };
        let plan = reconcile(SOURCE, desired, &[foreign], &[]).expect("plan");
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn other_source_object_is_never_deleted() {
        let desired = desired_for(381);
        let other = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-other-source-issue-1.ics".into(),
            etag: test_etag("o"),
            content_type: None,
        };
        let plan = reconcile(SOURCE, desired, &[other], &[]).expect("plan");
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn infer_object_id_handles_task_and_summary() {
        assert_eq!(infer_object_id("rm-alt-orchestra-issue-381.ics"), "381");
        assert_eq!(infer_object_id("rm-alt-orchestra-summary-17.ics"), "17");
    }
}
