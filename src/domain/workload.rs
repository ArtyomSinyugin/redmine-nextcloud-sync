use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;

use super::{Issue, LoadLevel, TeamMember, classify_load, event_date_range, is_overdue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberWorkload {
    pub member: TeamMember,
    pub active_issue_ids: Vec<u64>,
    pub overdue_issue_count: usize,
    pub level: LoadLevel,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkloadDiagnostics {
    pub issues_unassigned: usize,
    pub issues_outside_team: usize,
    pub issues_without_dates: usize,
    pub issues_invalid_date_range: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadSnapshot {
    pub members: Vec<MemberWorkload>,
    pub diagnostics: WorkloadDiagnostics,
}

/// Build a deterministic WIP snapshot across all projects.
///
/// Duplicate issue IDs are resolved using the newest `updated_on` value. Statuses are
/// compared only by numeric ID; localized names never affect classification.
#[must_use]
pub fn calculate_workload(
    issues: &[Issue],
    team: &[TeamMember],
    in_progress_status_ids: &[u64],
    today: NaiveDate,
) -> WorkloadSnapshot {
    let active_statuses: HashSet<u64> = in_progress_status_ids.iter().copied().collect();
    let enabled_members: HashMap<u64, &TeamMember> = team
        .iter()
        .filter(|member| member.enabled)
        .map(|member| (member.redmine_user_id, member))
        .collect();
    let mut unique_issues: HashMap<u64, &Issue> = HashMap::with_capacity(issues.len());
    for issue in issues {
        if !active_statuses.contains(&issue.status.id) {
            continue;
        }
        unique_issues
            .entry(issue.id)
            .and_modify(|current| {
                if issue.updated_on > current.updated_on {
                    *current = issue;
                }
            })
            .or_insert(issue);
    }

    let mut issues_by_member: HashMap<u64, Vec<&Issue>> = HashMap::new();
    let mut diagnostics = WorkloadDiagnostics::default();
    for issue in unique_issues.values() {
        let Some(assignee) = &issue.assigned_to else {
            diagnostics.issues_unassigned += 1;
            continue;
        };
        if !enabled_members.contains_key(&assignee.id) {
            diagnostics.issues_outside_team += 1;
            continue;
        }
        match event_date_range(issue) {
            Ok(None) => diagnostics.issues_without_dates += 1,
            Err(_) => diagnostics.issues_invalid_date_range += 1,
            Ok(Some(_)) => {}
        }
        issues_by_member.entry(assignee.id).or_default().push(issue);
    }

    let members = team
        .iter()
        .filter(|member| member.enabled)
        .map(|member| {
            let mut assigned = issues_by_member
                .remove(&member.redmine_user_id)
                .unwrap_or_default();
            assigned.sort_unstable_by_key(|issue| issue.id);
            let active_issue_ids = assigned.iter().map(|issue| issue.id).collect::<Vec<_>>();
            let overdue_issue_count = assigned
                .iter()
                .filter(|issue| is_overdue(issue, today, in_progress_status_ids))
                .count();
            MemberWorkload {
                member: member.clone(),
                level: classify_load(active_issue_ids.len()),
                active_issue_ids,
                overdue_issue_count,
            }
        })
        .collect();

    WorkloadSnapshot {
        members,
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::domain::Reference;

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, day).expect("test date must be valid")
    }

    fn member(id: u64, enabled: bool) -> TeamMember {
        TeamMember {
            redmine_user_id: id,
            display_name: format!("Member {id}"),
            enabled,
        }
    }

    fn issue(id: u64, assignee_id: Option<u64>, status_id: u64, due: Option<u32>) -> Issue {
        Issue {
            id,
            project: Reference {
                id: 12,
                name: "Project".to_owned(),
            },
            status: Reference {
                id: status_id,
                name: "Any localized name".to_owned(),
            },
            assigned_to: assignee_id.map(|id| Reference {
                id,
                name: "Remote name is not used for mapping".to_owned(),
            }),
            start_date: None,
            due_date: due.map(date),
            updated_on: Utc
                .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
                .single()
                .expect("test timestamp must be valid"),
        }
    }

    #[test]
    fn includes_enabled_member_with_zero_issues() {
        let snapshot = calculate_workload(&[], &[member(17, true)], &[3], date(25));

        assert_eq!(snapshot.members[0].active_issue_ids, Vec::<u64>::new());
        assert_eq!(snapshot.members[0].level, LoadLevel::Free);
    }

    #[test]
    fn counts_overdue_in_total_wip() {
        let issues = vec![
            issue(1, Some(17), 3, Some(24)),
            issue(2, Some(17), 3, Some(25)),
            issue(3, Some(17), 3, Some(26)),
        ];
        let snapshot = calculate_workload(&issues, &[member(17, true)], &[3], date(25));

        assert_eq!(snapshot.members[0].active_issue_ids, vec![1, 2, 3]);
        assert_eq!(snapshot.members[0].level, LoadLevel::High);
        assert_eq!(snapshot.members[0].overdue_issue_count, 1);
    }

    #[test]
    fn maps_by_numeric_id_and_reports_unmapped_issues() {
        let issues = vec![
            issue(1, Some(17), 3, Some(25)),
            issue(2, Some(24), 3, Some(25)),
            issue(3, None, 3, Some(25)),
        ];
        let snapshot = calculate_workload(
            &issues,
            &[member(17, true), member(24, false)],
            &[3],
            date(25),
        );

        assert_eq!(snapshot.members.len(), 1);
        assert_eq!(snapshot.members[0].active_issue_ids, vec![1]);
        assert_eq!(snapshot.diagnostics.issues_outside_team, 1);
        assert_eq!(snapshot.diagnostics.issues_unassigned, 1);
    }

    #[test]
    fn ignores_non_working_status_even_when_name_could_match() {
        let snapshot = calculate_workload(
            &[issue(1, Some(17), 9, Some(25))],
            &[member(17, true)],
            &[3],
            date(25),
        );

        assert_eq!(snapshot.members[0].level, LoadLevel::Free);
    }

    #[test]
    fn reports_missing_and_invalid_dates_without_dropping_wip() {
        let mut invalid = issue(2, Some(17), 3, Some(24));
        invalid.start_date = Some(date(25));
        let snapshot = calculate_workload(
            &[issue(1, Some(17), 3, None), invalid],
            &[member(17, true)],
            &[3],
            date(25),
        );

        assert_eq!(snapshot.members[0].level, LoadLevel::Normal);
        assert_eq!(snapshot.diagnostics.issues_without_dates, 1);
        assert_eq!(snapshot.diagnostics.issues_invalid_date_range, 1);
    }

    #[test]
    fn deduplicates_by_id_using_newest_update() {
        let old = issue(1, Some(17), 3, Some(25));
        let mut new = old.clone();
        new.assigned_to = Some(Reference {
            id: 24,
            name: "New owner".to_owned(),
        });
        new.updated_on += chrono::Duration::minutes(1);
        let snapshot = calculate_workload(
            &[old, new],
            &[member(17, true), member(24, true)],
            &[3],
            date(25),
        );

        assert_eq!(snapshot.members[0].level, LoadLevel::Free);
        assert_eq!(snapshot.members[1].active_issue_ids, vec![1]);
    }

    #[test]
    fn recalculates_both_members_after_assignment_change() {
        let team = [member(17, true), member(24, true)];
        let before = calculate_workload(
            &[
                issue(1, Some(17), 3, Some(25)),
                issue(2, Some(17), 3, Some(26)),
            ],
            &team,
            &[3],
            date(25),
        );
        let after = calculate_workload(
            &[
                issue(1, Some(24), 3, Some(25)),
                issue(2, Some(17), 3, Some(26)),
            ],
            &team,
            &[3],
            date(25),
        );

        assert_eq!(before.members[0].level, LoadLevel::Normal);
        assert_eq!(before.members[1].level, LoadLevel::Free);
        assert_eq!(after.members[0].level, LoadLevel::Low);
        assert_eq!(after.members[1].level, LoadLevel::Low);
    }
}
