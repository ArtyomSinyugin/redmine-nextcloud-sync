use std::collections::HashMap;

use chrono::NaiveDate;

use super::{Issue, LoadLevel, TeamMember, classify_load, event_date_range};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberWorkload {
    pub member: TeamMember,
    /// Positions of every tracked issue (workload and display-only statuses) in
    /// the validated snapshot.
    pub tracked_issue_indices: Vec<usize>,
    /// Only issues whose status is in `in_progress_status_ids` count toward WIP.
    pub in_progress_issue_count: usize,
    /// Only overdue in-progress issues.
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
    /// One entry per enabled team member, in stable config order.
    pub members: Vec<MemberWorkload>,
    pub diagnostics: WorkloadDiagnostics,
}

/// Build a deterministic WIP snapshot from the Redmine client's validated,
/// deduplicated and issue-id-sorted tracked issue snapshot.
///
/// Display-only statuses (tracked but not in `in_progress_status_ids`) appear in
/// `tracked_issue_indices` but never affect `in_progress_issue_count`, the load
/// level or the overdue count.
#[must_use]
pub fn calculate_workload(
    issues: &[Issue],
    team: &[TeamMember],
    in_progress_status_ids: &[u64],
    today: NaiveDate,
) -> WorkloadSnapshot {
    let mut members: Vec<MemberWorkload> = team
        .iter()
        .filter(|member| member.enabled)
        .cloned()
        .map(|member| MemberWorkload {
            member,
            tracked_issue_indices: Vec::new(),
            in_progress_issue_count: 0,
            overdue_issue_count: 0,
            level: LoadLevel::Free,
        })
        .collect();
    let member_by_id: HashMap<u64, usize> = members
        .iter()
        .enumerate()
        .map(|(index, workload)| (workload.member.redmine_user_id, index))
        .collect();

    let mut diagnostics = WorkloadDiagnostics::default();
    for (position, issue) in issues.iter().enumerate() {
        match &issue.assigned_to {
            Some(assignee) => {
                if let Some(&member_index) = member_by_id.get(&assignee.id) {
                    let workload = &mut members[member_index];
                    workload.tracked_issue_indices.push(position);
                    if in_progress_status_ids.contains(&issue.status.id) {
                        workload.in_progress_issue_count += 1;
                        workload.overdue_issue_count +=
                            usize::from(issue.due_date.is_some_and(|due| due < today));
                    }
                } else {
                    diagnostics.issues_outside_team += 1;
                }
            }
            None => diagnostics.issues_unassigned += 1,
        }
        // Date-quality diagnostics cover every tracked issue, including issues
        // assigned outside the team.
        match event_date_range(issue) {
            Ok(None) => diagnostics.issues_without_dates += 1,
            Err(_) => diagnostics.issues_invalid_date_range += 1,
            Ok(Some(_)) => {}
        }
    }

    for workload in &mut members {
        workload.level = classify_load(workload.in_progress_issue_count);
    }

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
            created_on: Utc
                .with_ymd_and_hms(2026, 7, 15, 10, 0, 0)
                .single()
                .expect("test timestamp must be valid"),
            updated_on: Utc
                .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
                .single()
                .expect("test timestamp must be valid"),
        }
    }

    const IN_PROGRESS: &[u64] = &[3];

    #[test]
    fn includes_enabled_member_with_zero_issues() {
        let snapshot = calculate_workload(&[], &[member(17, true)], IN_PROGRESS, date(25));

        assert_eq!(
            snapshot.members[0].tracked_issue_indices,
            Vec::<usize>::new()
        );
        assert_eq!(snapshot.members[0].level, LoadLevel::Free);
    }

    #[test]
    fn counts_overdue_in_total_wip() {
        let issues = vec![
            issue(1, Some(17), 3, Some(24)),
            issue(2, Some(17), 3, Some(25)),
            issue(3, Some(17), 3, Some(26)),
        ];
        let snapshot = calculate_workload(&issues, &[member(17, true)], IN_PROGRESS, date(25));

        assert_eq!(snapshot.members[0].tracked_issue_indices, vec![0, 1, 2]);
        assert_eq!(snapshot.members[0].in_progress_issue_count, 3);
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
            IN_PROGRESS,
            date(25),
        );

        assert_eq!(snapshot.members.len(), 1);
        assert_eq!(snapshot.members[0].tracked_issue_indices, vec![0]);
        assert_eq!(snapshot.diagnostics.issues_outside_team, 1);
        assert_eq!(snapshot.diagnostics.issues_unassigned, 1);
    }

    #[test]
    fn reports_missing_and_invalid_dates_without_dropping_wip() {
        let mut invalid = issue(2, Some(17), 3, Some(24));
        invalid.start_date = Some(date(25));
        let snapshot = calculate_workload(
            &[issue(1, Some(17), 3, None), invalid],
            &[member(17, true)],
            IN_PROGRESS,
            date(25),
        );

        assert_eq!(snapshot.members[0].level, LoadLevel::Normal);
        assert_eq!(snapshot.diagnostics.issues_without_dates, 1);
        assert_eq!(snapshot.diagnostics.issues_invalid_date_range, 1);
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
            IN_PROGRESS,
            date(25),
        );
        let after = calculate_workload(
            &[
                issue(1, Some(24), 3, Some(25)),
                issue(2, Some(17), 3, Some(26)),
            ],
            &team,
            IN_PROGRESS,
            date(25),
        );

        assert_eq!(before.members[0].level, LoadLevel::Normal);
        assert_eq!(before.members[1].level, LoadLevel::Free);
        assert_eq!(after.members[0].level, LoadLevel::Low);
        assert_eq!(after.members[1].level, LoadLevel::Low);
    }

    #[test]
    fn additional_statuses_do_not_affect_wip() {
        for (in_progress, expected) in [
            (0usize, LoadLevel::Free),
            (1, LoadLevel::Low),
            (2, LoadLevel::Normal),
            (3, LoadLevel::High),
        ] {
            let issues: Vec<Issue> = std::iter::repeat_with(|| issue(0, Some(17), 3, None))
                .take(in_progress)
                .chain(std::iter::repeat_with(|| issue(1, Some(17), 4, None)).take(4))
                .enumerate()
                .map(|(index, mut value)| {
                    value.id = u64::try_from(index + 1).expect("id fits");
                    value
                })
                .collect();
            let snapshot = calculate_workload(&issues, &[member(17, true)], IN_PROGRESS, date(25));
            assert_eq!(
                snapshot.members[0].tracked_issue_indices.len(),
                in_progress + 4,
                "case {in_progress}: every tracked issue is listed"
            );
            assert_eq!(
                snapshot.members[0].in_progress_issue_count, in_progress,
                "case {in_progress}: only in-progress issues count toward WIP"
            );
            assert_eq!(snapshot.members[0].level, expected);
        }
    }

    #[test]
    fn overdue_is_in_progress_only() {
        let issues = vec![
            issue(1, Some(17), 3, Some(24)), // in progress, past due -> overdue
            issue(2, Some(17), 4, Some(24)), // display-only, past due -> not overdue
            issue(3, Some(17), 5, Some(24)),
        ];
        let snapshot = calculate_workload(&issues, &[member(17, true)], IN_PROGRESS, date(25));

        assert_eq!(snapshot.members[0].in_progress_issue_count, 1);
        assert_eq!(snapshot.members[0].overdue_issue_count, 1);
    }
}
