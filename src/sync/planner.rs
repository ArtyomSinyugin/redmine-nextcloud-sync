// "CalDAV" is an acronym that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Builds the desired set of calendar objects from a Redmine snapshot.

use chrono::{DateTime, NaiveDate, Utc};
use sha2::{Digest, Sha256};

use crate::{
    calendar::{ColorPalette, RenderContext, build_member_summary_event, build_task_event},
    domain::{Issue, TeamMember, calculate_workload, is_overdue},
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredEvent {
    /// `task` or `member_summary`.
    pub kind: String,
    /// The Redmine issue id or team member id, as a string.
    pub object_id: String,
    /// CalDAV resource file name, e.g. `rm-alt-orchestra-issue-381.ics`.
    pub name: String,
    pub uid: String,
    /// SHA-256 hex digest of the normalized payload used for change detection.
    pub payload_hash: String,
    /// The rendered iCalendar document (CRLF).
    pub ics: String,
}

/// A calendar object that should be removed because it is no longer desired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDelete {
    pub kind: String,
    pub object_id: String,
    /// CalDAV resource file name.
    pub name: String,
}

/// A complete sync plan for one cycle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncPlan {
    pub creates: Vec<DesiredEvent>,
    pub updates: Vec<DesiredEvent>,
    /// Current-state objects (by `name`) that are not in the desired set.
    pub deletes: Vec<PlannedDelete>,
}

impl SyncPlan {
    /// Total number of mutating operations the plan describes.
    #[must_use]
    pub fn operation_count(&self) -> usize {
        self.creates.len() + self.updates.len() + self.deletes.len()
    }
}

/// Computes the desired calendar objects for a complete Redmine snapshot.
///
/// Task events are built only for issues with a valid all-day range; issues
/// without dates (or with an invalid range) still contribute to the member
/// summary and diagnostics but produce no task event of their own.
#[must_use]
pub fn plan_desired_events(input: &PlanInput<'_>) -> Vec<DesiredEvent> {
    let snapshot = calculate_workload(
        input.issues,
        input.team,
        input.in_progress_status_ids,
        input.today,
    );

    // Index issues by id so task events can be rebuilt with their assignee's level.
    let issues_by_id: std::collections::HashMap<u64, &Issue> =
        input.issues.iter().map(|issue| (issue.id, issue)).collect();

    let mut desired: Vec<DesiredEvent> = Vec::new();

    for member_workload in &snapshot.members {
        let level = member_workload.level;
        let active_count = member_workload.active_issue_ids.len();

        // One daily summary event per enabled member, even at zero load.
        let summary_ctx = RenderContext {
            source_id: input.source_id,
            redmine_base_url: input.redmine_base_url,
            dtstamp: input.dtstamp,
            last_modified: input.dtstamp,
            sequence: 0,
        };
        if let Ok(summary) = build_member_summary_event(
            &member_workload.member,
            &member_workload.active_issue_ids,
            member_workload.overdue_issue_count,
            input.today,
            input.colors,
            summary_ctx,
        ) {
            desired.push(DesiredEvent {
                kind: "member_summary".to_owned(),
                object_id: member_workload.member.redmine_user_id.to_string(),
                name: format!(
                    "rm-{}-summary-{}.ics",
                    input.source_id, member_workload.member.redmine_user_id
                ),
                uid: summary.uid,
                payload_hash: hash_payload(&summary.ics),
                ics: summary.ics,
            });
        }

        // One task event per active issue that has a valid date range.
        for &issue_id in &member_workload.active_issue_ids {
            let Some(issue) = issues_by_id.get(&issue_id) else {
                continue;
            };
            let overdue = is_overdue(issue, input.today, input.in_progress_status_ids);
            let task_ctx = RenderContext {
                source_id: input.source_id,
                redmine_base_url: input.redmine_base_url,
                dtstamp: input.dtstamp,
                last_modified: input.dtstamp,
                sequence: 0,
            };
            if let Ok(task) = build_task_event(
                issue,
                &member_workload.member,
                level,
                active_count,
                overdue,
                input.colors,
                task_ctx,
            ) {
                desired.push(DesiredEvent {
                    kind: "task".to_owned(),
                    object_id: issue_id.to_string(),
                    name: format!("rm-{}-issue-{issue_id}.ics", input.source_id),
                    uid: task.uid,
                    payload_hash: hash_payload(&task.ics),
                    ics: task.ics,
                });
            }
            // Issues without dates or with an invalid range are intentionally
            // not turned into a task event; they remain visible in the summary.
        }
    }

    desired
}

/// Normalizes a payload and returns its SHA-256 hex digest.
///
/// `DTSTAMP`/`LAST-MODIFIED`/`SEQUENCE` are volatile across runs even when the
/// logical content is unchanged, so they are stripped before hashing to keep
/// change detection stable (spec §19).
#[must_use]
pub fn hash_payload(ics: &str) -> String {
    let normalized = normalize_for_hash(ics);
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hex_lower(&hasher.finalize())
}

/// Removes volatile iCalendar lines so equal logical content hashes identically.
fn normalize_for_hash(ics: &str) -> String {
    ics.lines()
        .filter(|line| {
            let key = line.split(':').next().unwrap_or("");
            !matches!(key, "DTSTAMP" | "LAST-MODIFIED" | "SEQUENCE")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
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
    fn plan(issues: &[Issue]) -> Vec<DesiredEvent> {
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
        plan_desired_events(&input)
    }

    #[test]
    fn plans_summary_for_zero_load_member() {
        let plan = plan(&[]);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].kind, "member_summary");
        assert!(plan[0].ics.contains("свободен (0)"));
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
    fn payload_hash_is_stable_for_identical_content() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        // Rebuilding with the same logical content yields the same hash.
        assert_eq!(plan(&issues)[0].payload_hash, plan(&issues)[0].payload_hash);
    }

    #[test]
    fn hash_changes_when_logical_content_changes() {
        let before = vec![issue(381, Some(17), Some(date(24)))];
        // Moving the due date changes DTSTART/DTEND -> different hash.
        let after = vec![issue(381, Some(17), Some(date(30)))];
        let before_plan = plan(&before);
        let after_plan = plan(&after);
        let task_before = before_plan.iter().find(|e| e.kind == "task").expect("task");
        let task_after = after_plan.iter().find(|e| e.kind == "task").expect("task");
        assert_ne!(task_before.payload_hash, task_after.payload_hash);
    }
}
