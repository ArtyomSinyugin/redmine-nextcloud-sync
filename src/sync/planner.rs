// "CalDAV" is an acronym that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Builds the desired set of calendar objects from a Redmine snapshot.

use chrono::{DateTime, NaiveDate, Utc};

use crate::{
    calendar::{ColorPalette, RenderContext, build_member_summary_event, build_task_event},
    domain::{Issue, TeamMember, WorkloadSnapshot, is_overdue},
};

/// The inputs required to compute a sync plan for one cycle.
pub struct PlanInput<'a> {
    pub source_id: &'a str,
    pub redmine_base_url: &'a str,
    pub issues: &'a [Issue],
    pub team: &'a [TeamMember],
    pub in_progress_status_ids: &'a [u64],
    pub today: NaiveDate,
    pub colors: &'a ColorPalette,
    /// The `DTSTAMP`/`LAST-MODIFIED` timestamp for newly built events.
    pub dtstamp: DateTime<Utc>,
}

/// A calendar object the service wants to exist after this cycle.
#[derive(Debug, Clone)]
pub struct DesiredEvent {
    /// `task` or `member_summary`.
    pub kind: String,
    /// The Redmine issue id or team member id, as a string.
    pub object_id: String,
    /// CalDAV resource file name, e.g. `rm-alt-orchestra-issue-381.ics`.
    pub name: String,
    pub uid: String,
    /// Live ETag for an update; absent for a create.
    pub etag: Option<crate::nextcloud::EntityTag>,
    /// SHA-256 hex digest of the logical spec used for change detection.
    pub payload_hash: String,
    /// iCalendar revision written to `SEQUENCE`.
    pub sequence: u32,
    /// The rendered iCalendar document (CRLF); empty until the object is
    /// actually created or updated (lazy serialization).
    pub ics: String,
    /// The logical spec used for lazy rendering.
    pub spec: crate::calendar::EventSpec,
}

/// A calendar object that should be removed because it is no longer desired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDelete {
    pub kind: String,
    pub object_id: String,
    /// CalDAV resource file name.
    pub name: String,
    pub uid: String,
    pub etag: crate::nextcloud::EntityTag,
}

/// SQLite metadata whose CalDAV resource no longer exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateObjectKey {
    pub kind: String,
    pub object_id: String,
}

/// A complete sync plan for one cycle.
#[derive(Debug, Clone, Default)]
pub struct SyncPlan {
    pub creates: Vec<DesiredEvent>,
    pub updates: Vec<DesiredEvent>,
    /// Current-state objects (by `name`) that are not in the desired set.
    pub deletes: Vec<PlannedDelete>,
    /// SQLite rows whose resources no longer exist in CalDAV.
    pub orphaned_state: Vec<StateObjectKey>,
}

/// Computes the desired calendar objects for a complete Redmine snapshot.
///
/// Task events are built only for issues with a valid all-day range; issues
/// without dates (or with an invalid range) still contribute to the member
/// summary and diagnostics but produce no task event of their own.
///
/// # Errors
///
/// Returns an error when a calendar object cannot be built for a reason other
/// than the two expected data-quality cases described above.
pub fn plan_desired_events(
    input: &PlanInput<'_>,
    snapshot: &WorkloadSnapshot,
) -> Result<Vec<DesiredEvent>, crate::error::Error> {
    // Task events are resolved through the snapshot's one-pass issue index.
    let issues = input.issues;

    let mut desired: Vec<DesiredEvent> = Vec::new();

    for member_workload in &snapshot.members {
        let level = member_workload.level;
        let active_count = member_workload.issue_indices.len();
        let active_issue_ids: Vec<u64> = member_workload
            .issue_indices
            .iter()
            .map(|&position| issues[position].id)
            .collect();

        // One daily summary event per enabled member, even at zero load.
        let summary_ctx = RenderContext {
            source_id: input.source_id,
            redmine_base_url: input.redmine_base_url,
            dtstamp: input.dtstamp,
            last_modified: input.dtstamp,
            sequence: 0,
        };
        let summary = build_member_summary_event(
            &member_workload.member,
            &active_issue_ids,
            member_workload.overdue_issue_count,
            input.today,
            input.colors,
            summary_ctx,
        )
        .map_err(|error| crate::error::Error::CalendarPayload(error.to_string()))?;
        desired.push(desired_from_spec(summary));

        // One task event per active issue that has a valid date range.
        for &position in &member_workload.issue_indices {
            let issue = &issues[position];
            let overdue = is_overdue(issue, input.today, input.in_progress_status_ids);
            let task_ctx = RenderContext {
                source_id: input.source_id,
                redmine_base_url: input.redmine_base_url,
                dtstamp: input.dtstamp,
                last_modified: input.dtstamp,
                sequence: 0,
            };
            match build_task_event(
                issue,
                &member_workload.member,
                level,
                active_count,
                overdue,
                input.colors,
                task_ctx,
            ) {
                Ok(task) => desired.push(desired_from_spec(task)),
                Err(
                    crate::calendar::CalendarError::IssueWithoutDates
                    | crate::calendar::CalendarError::IssueDate(
                        crate::domain::IssueDateError::StartAfterDue { .. },
                    ),
                ) => {}
                Err(error) => {
                    return Err(crate::error::Error::CalendarPayload(error.to_string()));
                }
            }
            // Issues without dates or with an invalid range are intentionally
            // not turned into a task event; they remain visible in the summary.
        }
    }

    Ok(desired)
}

fn desired_from_spec(spec: crate::calendar::EventSpec) -> DesiredEvent {
    let kind = spec.kind.to_owned();
    let object_id = spec.object_id.to_string();
    let name = spec.name.clone();
    let uid = spec.uid.clone();
    let payload_hash = spec.fingerprint();
    DesiredEvent {
        kind,
        object_id,
        name,
        uid,
        etag: None,
        payload_hash,
        sequence: 0,
        ics: String::new(),
        spec,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::domain::Reference;

    fn colors() -> ColorPalette {
        ColorPalette {
            free: "#607D8B".to_owned(),
            low: "#43A047".to_owned(),
            normal: "#F9A825".to_owned(),
            high: "#E53935".to_owned(),
            overdue: "#000000".to_owned(),
        }
    }

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, day).expect("valid")
    }

    fn member(id: u64) -> TeamMember {
        TeamMember {
            redmine_user_id: id,
            display_name: format!("Member {id}"),
            enabled: true,
        }
    }

    fn issue(id: u64, assignee: Option<u64>, due: Option<NaiveDate>) -> Issue {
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
            assigned_to: assignee.map(|id| Reference {
                id,
                name: "A".into(),
            }),
            start_date: None,
            due_date: due,
            updated_on: Utc
                .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
                .single()
                .expect("ts"),
        }
    }

    /// Builds the desired events for a one-member team with the given issues.
    fn plan_result(issues: &[Issue]) -> Result<Vec<DesiredEvent>, crate::error::Error> {
        let team = vec![member(17)];
        let input = PlanInput {
            source_id: "alt-orchestra",
            redmine_base_url: "https://redmine.example.test",
            issues,
            team: &team,
            in_progress_status_ids: &[3],
            today: date(25),
            colors: &colors(),
            dtstamp: Utc
                .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
                .single()
                .expect("ts"),
        };
        let snapshot = crate::domain::calculate_workload(issues, &team, date(25));
        plan_desired_events(&input, &snapshot)
    }

    fn plan(issues: &[Issue]) -> Vec<DesiredEvent> {
        plan_result(issues).expect("valid plan")
    }

    #[test]
    fn plans_summary_for_zero_load_member() {
        let plan = plan(&[]);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].kind, "member_summary");
        // Lazy serialization: the spec exists but no ICS is rendered for a NoOp.
        assert!(plan[0].ics.is_empty());
        assert!(plan[0].spec.summary.contains("свободен (0)"));
    }

    #[test]
    fn plans_task_and_summary_for_dated_issue() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        let plan = plan(&issues);
        assert_eq!(plan.len(), 2);
        assert!(
            plan.iter()
                .any(|e| e.kind == "task" && e.object_id == "381")
        );
        assert!(plan.iter().any(|e| e.kind == "member_summary"));
    }

    #[test]
    fn omits_task_event_for_issue_without_dates() {
        let issues = vec![issue(381, Some(17), None)];
        // Only the summary is produced; the undated issue stays in it.
        let plan = plan(&issues);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].kind, "member_summary");
    }

    #[test]
    fn propagates_unexpected_task_calendar_errors() {
        let issues = vec![issue(381, Some(17), Some(NaiveDate::MAX))];
        assert!(matches!(
            plan_result(&issues),
            Err(crate::error::Error::CalendarPayload(_))
        ));
    }

    #[test]
    fn fingerprint_changes_when_logical_content_changes() {
        let before = vec![issue(381, Some(17), Some(date(24)))];
        // Moving the due date changes DTSTART/DTEND -> different fingerprint.
        let after = vec![issue(381, Some(17), Some(date(30)))];
        let before_plan = plan(&before);
        let after_plan = plan(&after);
        let task_before = before_plan.iter().find(|e| e.kind == "task").expect("task");
        let task_after = after_plan.iter().find(|e| e.kind == "task").expect("task");
        assert_ne!(task_before.payload_hash, task_after.payload_hash);
    }

    #[test]
    fn fingerprint_is_stable_for_identical_specs() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        let a = plan(&issues);
        let b = plan(&issues);
        assert_eq!(a[0].payload_hash, b[0].payload_hash);
        assert_eq!(a[1].payload_hash, b[1].payload_hash);
    }

    #[test]
    fn render_is_lazy_until_reconcile() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        let plan = plan(&issues);
        assert!(
            plan.iter().all(|e| e.ics.is_empty()),
            "no ICS before reconcile"
        );
    }
}
