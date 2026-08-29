use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;

use super::{Issue, LoadLevel, TeamMember, classify_load, event_date_range, is_overdue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberWorkload {
    /// Position of this member in the enabled team list (stable across cycles).
    pub index: usize,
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

/// A one-pass index of the issues: deduplication by id (newest `updated_on`
/// wins), active-status filtering and per-member grouping in a single pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueIndex {
    /// Deduplicated active issues by id.
    pub by_id: HashMap<u64, usize>,
    /// Pointers into `issues`, one per unique active issue (sorted by id).
    pub order: Vec<usize>,
    /// Active issues grouped by assignee id, sorted by issue id.
    pub by_assignee: HashMap<u64, Vec<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadSnapshot {
    /// One entry per enabled team member, in stable config order; `index` is the
    /// position in that list for O(1) lookup by member.
    pub members: Vec<MemberWorkload>,
    /// Deduplicated active issues with O(1) lookup by id.
    pub issue_index: IssueIndex,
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
    let enabled_members: HashSet<u64> = team
        .iter()
        .filter(|member| member.enabled)
        .map(|member| member.redmine_user_id)
        .collect();

    // Single pass over the raw snapshot: dedupe by id (newest `updated_on`
    // wins), count diagnostics and group team issues by assignee.
    let mut unique: HashMap<u64, usize> = HashMap::with_capacity(issues.len());
    let mut diagnostics = WorkloadDiagnostics::default();
    let mut by_assignee: HashMap<u64, Vec<usize>> = HashMap::new();

    for (position, issue) in issues.iter().enumerate() {
        if !active_statuses.contains(&issue.status.id) {
            continue;
        }
        match unique.get_mut(&issue.id) {
            Some(current_position) => {
                if issue.updated_on > issues[*current_position].updated_on {
                    *current_position = position;
                }
            }
            None => {
                unique.insert(issue.id, position);
            }
        }
    }

    let mut order: Vec<usize> = unique.values().copied().collect();
    order.sort_unstable_by_key(|&position| issues[position].id);

    for &position in &order {
        let issue = &issues[position];
        match &issue.assigned_to {
            Some(assignee) if enabled_members.contains(&assignee.id) => {
                by_assignee.entry(assignee.id).or_default().push(position);
            }
            Some(_) => diagnostics.issues_outside_team += 1,
            None => diagnostics.issues_unassigned += 1,
        }
        // Date-quality diagnostics cover every active issue (TЗ §11), including
        // issues assigned outside the team.
        match event_date_range(issue) {
            Ok(None) => diagnostics.issues_without_dates += 1,
            Err(_) => diagnostics.issues_invalid_date_range += 1,
            Ok(Some(_)) => {}
        }
    }

    // One pass over the team (config order is stable) builds every member's
    // workload; `order` is already sorted by issue id.
    let mut members: Vec<MemberWorkload> = Vec::with_capacity(team.len());
    for (index, member) in team.iter().enumerate() {
        if !member.enabled {
            continue;
        }
        let positions = by_assignee
            .get(&member.redmine_user_id)
            .cloned()
            .unwrap_or_default();
        let active_issue_ids: Vec<u64> = positions.iter().map(|&p| issues[p].id).collect();
        let overdue_issue_count = positions
            .iter()
            .filter(|&&p| is_overdue(&issues[p], today, in_progress_status_ids))
            .count();
        members.push(MemberWorkload {
            index,
            member: member.clone(),
            level: classify_load(active_issue_ids.len()),
            active_issue_ids,
            overdue_issue_count,
        });
    }

    WorkloadSnapshot {
        members,
        issue_index: IssueIndex {
            by_id: unique,
            order,
            by_assignee,
        },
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
    fn issue_index_dedupes_and_groups_in_one_pass() {
        // Two raw entries for the same id: the newest update wins; grouping and
        // ordering are built in the same single pass.
        let old = issue(1, Some(17), 3, Some(25));
        let mut new = old.clone();
        new.updated_on += chrono::Duration::minutes(5);
        let other = issue(2, Some(17), 3, Some(26));
        let snapshot = calculate_workload(&[old, new, other], &[member(17, true)], &[3], date(25));

        // Issue 1 is deduped to the newest raw position (1); issue 2 stays at 2.
        assert_eq!(snapshot.issue_index.by_id.get(&1), Some(&1));
        assert_eq!(snapshot.issue_index.by_id.get(&2), Some(&2));
        assert_eq!(snapshot.issue_index.order.len(), 2);
        // Grouping only covers enabled team members, so member 17 has both.
        let grouped = snapshot
            .issue_index
            .by_assignee
            .get(&17)
            .expect("member 17");
        assert_eq!(grouped.len(), 2);
    }

    #[test]
    fn member_workload_carries_stable_index() {
        let snapshot = calculate_workload(
            &[issue(1, Some(17), 3, Some(25))],
            &[member(17, true), member(24, true)],
            &[3],
            date(25),
        );
        assert_eq!(snapshot.members[0].index, 0);
        assert_eq!(snapshot.members[1].index, 1);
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
