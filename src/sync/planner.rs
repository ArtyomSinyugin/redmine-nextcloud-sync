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
    /// Normalized Redmine base URL (trailing slash) for issue links.
    pub redmine_base_url: &'a url::Url,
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
    /// SHA-256 hex digest of the logical spec used for change detection.
    pub payload_hash: String,
    /// The logical spec used for lazy rendering.
    pub spec: crate::calendar::EventSpec,
}

impl DesiredEvent {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.spec.name
    }

    #[must_use]
    pub fn uid(&self) -> &str {
        &self.spec.uid
    }

    #[must_use]
    pub fn kind(&self) -> crate::sync::ManagedKind {
        self.spec.kind
    }

    /// The stable object identity in storage form (`"381"`, `"17"` or
    /// `"17:20260830"`).
    #[must_use]
    pub fn object_id(&self) -> &str {
        &self.spec.object_id
    }
}

/// A desired event rendered for a create or update operation.
#[derive(Debug, Clone)]
pub struct RenderedEvent {
    pub desired: DesiredEvent,
    pub sequence: u32,
    pub ics: String,
}

/// A rendered update with the mandatory live precondition.
#[derive(Debug, Clone)]
pub struct PlannedUpdate {
    pub event: RenderedEvent,
    pub etag: crate::nextcloud::EntityTag,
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
    pub creates: Vec<RenderedEvent>,
    pub updates: Vec<PlannedUpdate>,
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
        let in_progress_count = member_workload.in_progress_issue_count;
        // Temporary reference collection for the summary; it keeps the
        // snapshot's issue-id order and avoids a second domain snapshot.
        let tracked_issues: Vec<&Issue> = member_workload
            .tracked_issue_indices
            .iter()
            .map(|&position| &issues[position])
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
            &tracked_issues,
            in_progress_count,
            member_workload.overdue_issue_count,
            input.today,
            input.colors,
            summary_ctx,
        )
        .map_err(|error| crate::error::Error::CalendarPayload(error.to_string()))?;
        desired.push(desired_from_spec(summary));

        // One task event per tracked issue that has a valid date range.
        for &position in &member_workload.tracked_issue_indices {
            let issue = &issues[position];
            let overdue = is_overdue(issue, input.today, input.in_progress_status_ids);
            let task_ctx = RenderContext {
                source_id: input.source_id,
                redmine_base_url: input.redmine_base_url,
                dtstamp: input.dtstamp,
                last_modified: input.dtstamp,
                sequence: 0,
            };
            let is_in_progress = input.in_progress_status_ids.contains(&issue.status.id);
            match build_task_event(
                issue,
                &member_workload.member,
                level,
                in_progress_count,
                is_in_progress,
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
    let payload_hash = spec.fingerprint();
    DesiredEvent { payload_hash, spec }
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
        issue_with_status(id, assignee, 3, due)
    }

    fn issue_with_status(
        id: u64,
        assignee: Option<u64>,
        status_id: u64,
        due: Option<NaiveDate>,
    ) -> Issue {
        Issue {
            id,
            project: Reference {
                id: 12,
                name: "P".into(),
            },
            status: Reference {
                id: status_id,
                name: format!("Status {status_id}"),
            },
            assigned_to: assignee.map(|id| Reference {
                id,
                name: "A".into(),
            }),
            start_date: None,
            due_date: due,
            created_on: Utc
                .with_ymd_and_hms(2026, 7, 15, 10, 0, 0)
                .single()
                .expect("ts"),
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
            redmine_base_url: &crate::redmine::normalize_base_url(
                &"https://redmine.example.test".parse().expect("valid URL"),
            ),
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
        let snapshot = crate::domain::calculate_workload(issues, &team, &[3], date(25));
        plan_desired_events(&input, &snapshot)
    }

    fn task_of(plan: &[DesiredEvent]) -> &DesiredEvent {
        plan.iter()
            .find(|e| e.kind() == crate::sync::ManagedKind::Task)
            .expect("task event")
    }

    fn plan(issues: &[Issue]) -> Vec<DesiredEvent> {
        plan_result(issues).expect("valid plan")
    }

    #[test]
    fn plans_summary_for_zero_load_member() {
        let plan = plan(&[]);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].kind(), crate::sync::ManagedKind::MemberSummary);
        assert!(plan[0].spec.summary.contains("свободен (0)"));
    }

    #[test]
    fn plans_all_tracked_statuses_with_wip_from_in_progress_only() {
        // One member, five tracked issues across different statuses; only one
        // is in progress, so the load level stays Low and every issue keeps a
        // distinct stable resource name/UID.
        let issues = vec![
            issue_with_status(101, Some(17), 3, Some(date(24))), // in progress
            issue_with_status(102, Some(17), 1, Some(date(24))),
            issue_with_status(103, Some(17), 4, Some(date(24))),
            issue_with_status(104, Some(17), 5, Some(date(24))),
            issue_with_status(105, Some(17), 6, Some(date(24))),
        ];
        let plan = plan(&issues);

        assert_eq!(plan.len(), 6, "five task events + one summary");
        let names: Vec<&str> = plan.iter().map(DesiredEvent::name).collect();
        let uids: Vec<&str> = plan.iter().map(DesiredEvent::uid).collect();
        assert_eq!(
            names.len(),
            names
                .into_iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
        );
        assert_eq!(
            uids.len(),
            uids.into_iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
        );

        let in_progress = task_of(&plan);
        assert_eq!(in_progress.object_id(), "101");
        assert!(in_progress.spec.summary.contains("Status 3"));
        assert!(in_progress.spec.summary.contains("низкая загрузка (1)"));
        let display_only = plan
            .iter()
            .find(|e| e.object_id() == "102")
            .expect("display-only task");
        assert!(display_only.spec.summary.contains("Status 1"));
        assert!(
            !display_only.spec.summary.contains("загрузка"),
            "display-only summary must not claim WIP"
        );
    }

    #[test]
    fn issue_url_appears_in_summary_description_and_url_property() {
        let issues = vec![issue(4352, Some(17), Some(date(24)))];
        let plan = plan(&issues);
        let task = task_of(&plan);
        let expected = "https://redmine.example.test/issues/4352";
        assert!(task.spec.summary.contains(expected));
        assert!(task.spec.description.contains(expected));
        assert_eq!(task.spec.url.as_deref(), Some(expected));

        let summary = plan
            .iter()
            .find(|e| e.kind() == crate::sync::ManagedKind::MemberSummary)
            .expect("summary");
        assert!(summary.spec.description.contains(expected));
    }

    #[test]
    fn undated_tracked_issue_stays_in_summary_without_task_event() {
        let issues = vec![issue_with_status(4370, Some(17), 1, None)];
        let plan = plan(&issues);

        assert_eq!(plan.len(), 1, "no task VEVENT for an undated issue");
        let summary = &plan[0];
        assert_eq!(summary.kind(), crate::sync::ManagedKind::MemberSummary);
        assert!(summary.spec.description.contains("Status 1"));
        assert!(
            summary
                .spec
                .description
                .contains("https://redmine.example.test/issues/4370")
        );
        assert!(summary.spec.description.contains("даты не указаны"));
    }

    #[test]
    fn plans_task_and_summary_for_dated_issue() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        let plan = plan(&issues);
        assert_eq!(plan.len(), 2);
        assert!(
            plan.iter()
                .any(|e| e.kind() == crate::sync::ManagedKind::Task && e.object_id() == "381")
        );
        assert!(
            plan.iter()
                .any(|e| e.kind() == crate::sync::ManagedKind::MemberSummary)
        );
    }

    #[test]
    fn omits_task_event_for_issue_without_dates() {
        let issues = vec![issue(381, Some(17), None)];
        // Only the summary is produced; the undated issue stays in it.
        let plan = plan(&issues);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].kind(), crate::sync::ManagedKind::MemberSummary);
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
        let task_before = before_plan
            .iter()
            .find(|e| e.kind() == crate::sync::ManagedKind::Task)
            .expect("task");
        let task_after = after_plan
            .iter()
            .find(|e| e.kind() == crate::sync::ManagedKind::Task)
            .expect("task");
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
    fn desired_events_are_unrendered_until_reconcile() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        let plan = plan(&issues);
        assert_eq!(plan.len(), 2);
    }
}
