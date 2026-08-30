use std::collections::HashMap;
use std::ops::Range;

use chrono::NaiveDate;
use chrono_tz::Tz;
use thiserror::Error;

use super::issue::{Issue, is_overdue, issue_schedule};
use super::load::{LoadLevel, classify_load};
use super::member::TeamMember;

/// The mutable calendar window: `start` (today) inclusive to
/// `end_exclusive` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionWindow {
    pub start: NaiveDate,
    pub end_exclusive: NaiveDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProjectionError {
    #[error("calendar horizon overflows the date range")]
    HorizonOverflow,
}

/// Builds the mutable window from `today` and the configured horizon.
///
/// # Errors
///
/// Returns [`ProjectionError::HorizonOverflow`] when `end_exclusive` cannot be
/// represented.
pub fn projection_window(
    today: NaiveDate,
    days_ahead: u16,
) -> Result<ProjectionWindow, ProjectionError> {
    let end = today
        .checked_add_days(chrono::Days::new(u64::from(days_ahead) + 1))
        .ok_or(ProjectionError::HorizonOverflow)?;
    Ok(ProjectionWindow {
        start: today,
        end_exclusive: end,
    })
}

impl ProjectionWindow {
    /// The number of days in the window.
    ///
    /// # Panics
    ///
    /// Panics on a degenerate window whose size cannot be represented, which
    /// is impossible for a valid [`projection_window`].
    #[must_use]
    pub fn day_count(&self) -> usize {
        let days = (self.end_exclusive - self.start).num_days();
        usize::try_from(days).expect("window is non-empty and small")
    }

    /// Maps a date inside the window to its day index, if any.
    #[must_use]
    pub fn day_index(&self, date: NaiveDate) -> Option<usize> {
        let offset = (date - self.start).num_days();
        usize::try_from(offset)
            .ok()
            .filter(|index| *index < self.day_count())
    }
}

/// One member's workload cell for one calendar day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberDayCell {
    pub in_progress_count: usize,
    /// In-progress issues of this member whose due date is before the window
    /// start (today); an independent diagnostic that never affects WIP.
    pub overdue_count: usize,
    pub level: LoadLevel,
    /// Indices into the shared issue snapshot; kept in snapshot order (issue
    /// id ascending).
    pub issue_indices: Vec<usize>,
}

/// Diagnostics collected while building the projection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectionDiagnostics {
    pub unassigned: usize,
    pub outside_team: usize,
    pub invalid_date_ranges: usize,
}

/// The full desired state of the mutable calendar: one cell per enabled member
/// per window day (row-major), plus diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberDayProjection {
    pub window: ProjectionWindow,
    /// Enabled members only; order is preserved from the team list.
    pub members: Vec<TeamMember>,
    /// Row-major: `member_index * day_count + day_index`.
    pub cells: Vec<MemberDayCell>,
    pub diagnostics: ProjectionDiagnostics,
}

impl MemberDayProjection {
    fn cell_index(&self, member_index: usize, day_index: usize) -> usize {
        member_index * self.window.day_count() + day_index
    }

    /// The cell for one member on one window day.
    #[must_use]
    pub fn cell(&self, member_index: usize, date: NaiveDate) -> Option<&MemberDayCell> {
        let day_index = self.window.day_index(date)?;
        self.cells.get(self.cell_index(member_index, day_index))
    }

    /// The index of an enabled member in `members`, if any.
    #[must_use]
    pub fn member_index(&self, redmine_user_id: u64) -> Option<usize> {
        self.members
            .iter()
            .position(|member| member.redmine_user_id == redmine_user_id)
    }
}

/// Builds the daily per-member projection over the shared issue snapshot.
///
/// One pass over `issues`; each tracked, assigned issue contributes its index
/// to every window day it applies to. Complexity is
/// `O(members × days + Σ covered task-days)`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_member_day_projection(
    issues: &[Issue],
    team: &[TeamMember],
    in_progress_status_ids: &[u64],
    additional_calendar_status_ids: &[u64],
    window: ProjectionWindow,
    timezone: Tz,
) -> MemberDayProjection {
    let members: Vec<TeamMember> = team
        .iter()
        .filter(|member| member.enabled)
        .cloned()
        .collect();
    let day_count = window.day_count();
    let mut cells = vec![
        MemberDayCell {
            in_progress_count: 0,
            overdue_count: 0,
            level: LoadLevel::Free,
            issue_indices: Vec::new(),
        };
        members.len() * day_count
    ];
    let member_index_by_id: HashMap<u64, usize> = members
        .iter()
        .enumerate()
        .map(|(index, member)| (member.redmine_user_id, index))
        .collect();

    let mut tracked_statuses =
        Vec::with_capacity(in_progress_status_ids.len() + additional_calendar_status_ids.len());
    tracked_statuses.extend_from_slice(in_progress_status_ids);
    for id in additional_calendar_status_ids {
        if !tracked_statuses.contains(id) {
            tracked_statuses.push(*id);
        }
    }

    let mut diagnostics = ProjectionDiagnostics::default();

    for (issue_index, issue) in issues.iter().enumerate() {
        let Some(assignee) = &issue.assigned_to else {
            diagnostics.unassigned += 1;
            continue;
        };
        let Some(&member_index) = member_index_by_id.get(&assignee.id) else {
            diagnostics.outside_team += 1;
            continue;
        };
        if !tracked_statuses.contains(&issue.status.id) {
            continue;
        }
        let Ok(schedule) = issue_schedule(issue, timezone) else {
            diagnostics.invalid_date_ranges += 1;
            continue;
        };
        let Some(day_range) = intersection_indices(schedule.start, schedule.end_exclusive, window)
        else {
            continue;
        };
        let affects_load = in_progress_status_ids.contains(&issue.status.id);
        if is_overdue(issue, window.start, in_progress_status_ids) {
            cells[member_index * day_count].overdue_count += 1;
        }

        for day_index in day_range.clone() {
            let cell = &mut cells[member_index * day_count + day_index];
            cell.issue_indices.push(issue_index);
            cell.in_progress_count += usize::from(affects_load);
        }
    }

    for cell in &mut cells {
        cell.level = classify_load(cell.in_progress_count);
    }

    MemberDayProjection {
        window,
        members,
        cells,
        diagnostics,
    }
}

/// The window day indices covered by `[start, end_exclusive)`, if any.
fn intersection_indices(
    start: NaiveDate,
    end_exclusive: Option<NaiveDate>,
    window: ProjectionWindow,
) -> Option<Range<usize>> {
    let start_index = window.day_index(start.clamp(window.start, window.end_exclusive))?;
    let last_inclusive = end_exclusive
        .map_or(window.end_exclusive, |end| end.min(window.end_exclusive))
        .checked_sub_days(chrono::Days::new(1))?;
    let end_offset: usize = match (last_inclusive - window.start).num_days().try_into() {
        Ok(offset) => offset,
        Err(_) => return None,
    };
    let end_index = end_offset + 1;
    (start_index < end_index).then_some(start_index..end_index)
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, NaiveDate, TimeZone, Utc};

    use super::*;
    use crate::domain::Reference;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn created_on(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, day, 1, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn issue(id: u64, status_id: u64, assignee: Option<u64>) -> Issue {
        Issue {
            id,
            project: Reference {
                id: 12,
                name: "Orchestra".to_owned(),
            },
            status: Reference {
                id: status_id,
                name: format!("status-{status_id}"),
            },
            assigned_to: assignee.map(|id| Reference {
                id,
                name: format!("member-{id}"),
            }),
            start_date: None,
            due_date: None,
            created_on: created_on(10),
            updated_on: created_on(10),
        }
    }

    fn member(id: u64) -> TeamMember {
        TeamMember {
            redmine_user_id: id,
            display_name: format!("Member {id}"),
            enabled: true,
        }
    }

    const IN_PROGRESS: &[u64] = &[3];
    const ADDITIONAL: &[u64] = &[1];

    #[test]
    fn projection_window_counts_days_and_checks_overflow() {
        let window = projection_window(date(2026, 8, 30), 4).expect("window");
        assert_eq!(window.start, date(2026, 8, 30));
        assert_eq!(window.end_exclusive, date(2026, 9, 4));
        assert_eq!(window.day_count(), 5);
        assert_eq!(window.day_index(date(2026, 8, 30)), Some(0));
        assert_eq!(window.day_index(date(2026, 9, 3)), Some(4));
        assert_eq!(window.day_index(date(2026, 9, 4)), None);
        assert!(
            projection_window(
                NaiveDate::MAX
                    .checked_sub_days(chrono::Days::new(2))
                    .expect("date"),
                3
            )
            .is_err()
        );
    }

    #[test]
    fn exact_row_count_for_enabled_members_only() {
        let team = [
            member(1),
            member(2),
            member(3),
            TeamMember {
                enabled: false,
                ..member(4)
            },
            TeamMember {
                enabled: false,
                ..member(5)
            },
        ];
        let window = projection_window(date(2026, 8, 30), 30).expect("window");
        let projection = build_member_day_projection(
            &[],
            &team,
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert_eq!(projection.members.len(), 3);
        assert_eq!(projection.cells.len(), 3 * 31);
    }

    #[test]
    fn undated_issue_covers_whole_window_from_creation() {
        let mut issue = issue(101, 3, Some(1));
        issue.created_on = created_on(28);
        let window = projection_window(date(2026, 8, 30), 4).expect("window");
        let projection = build_member_day_projection(
            &[issue],
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        for day in 0..5 {
            let cell = &projection.cells[day];
            assert_eq!(cell.issue_indices, vec![0]);
            assert_eq!(cell.in_progress_count, 1);
            assert_eq!(cell.level, LoadLevel::Low);
        }
    }

    #[test]
    fn undated_issue_created_inside_window_starts_later() {
        let mut issue = issue(101, 3, Some(1));
        issue.created_on = DateTime::parse_from_rfc3339("2026-09-01T00:30:00Z")
            .expect("ts")
            .into();
        let window = projection_window(date(2026, 8, 30), 3).expect("window");
        let projection = build_member_day_projection(
            &[issue],
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert!(projection.cells[0].issue_indices.is_empty());
        assert!(projection.cells[1].issue_indices.is_empty());
        assert_eq!(projection.cells[2].issue_indices, vec![0]);
        assert_eq!(projection.cells[3].issue_indices, vec![0]);
    }

    #[test]
    fn bounded_issue_covers_only_its_range() {
        let mut issue = issue(101, 3, Some(1));
        issue.created_on = created_on(20);
        issue.start_date = Some(date(2026, 9, 1));
        issue.due_date = Some(date(2026, 9, 3));
        let window = projection_window(date(2026, 8, 31), 4).expect("window");
        let projection = build_member_day_projection(
            &[issue],
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert!(projection.cells[0].issue_indices.is_empty());
        assert_eq!(projection.cells[1].issue_indices, vec![0]);
        assert_eq!(projection.cells[2].issue_indices, vec![0]);
        assert_eq!(projection.cells[3].issue_indices, vec![0]);
        assert!(projection.cells[4].issue_indices.is_empty());
    }

    #[test]
    fn due_only_issue_covers_from_creation_to_due() {
        let mut issue = issue(101, 3, Some(1));
        issue.created_on = DateTime::parse_from_rfc3339("2026-08-30T01:00:00Z")
            .expect("ts")
            .into();
        issue.due_date = Some(date(2026, 9, 2));
        let window = projection_window(date(2026, 8, 30), 4).expect("window");
        let projection = build_member_day_projection(
            &[issue],
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        for day in 0..4 {
            assert_eq!(projection.cells[day].issue_indices, vec![0]);
        }
        assert!(projection.cells[4].issue_indices.is_empty());
    }

    #[test]
    fn start_only_issue_covers_from_start_forever() {
        let mut issue = issue(101, 3, Some(1));
        issue.created_on = created_on(20);
        issue.start_date = Some(date(2026, 9, 2));
        let window = projection_window(date(2026, 9, 1), 2).expect("window");
        let projection = build_member_day_projection(
            &[issue],
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert!(projection.cells[0].issue_indices.is_empty());
        assert_eq!(projection.cells[1].issue_indices, vec![0]);
        assert_eq!(projection.cells[2].issue_indices, vec![0]);
    }

    #[test]
    fn additional_statuses_count_towards_description_not_wip() {
        let issues = [
            issue(1, 3, Some(1)),
            issue(2, 1, Some(1)),
            issue(3, 1, Some(1)),
            issue(4, 1, Some(1)),
            issue(5, 1, Some(1)),
            issue(6, 1, Some(1)),
        ];
        let window = projection_window(date(2026, 8, 30), 1).expect("window");
        let projection = build_member_day_projection(
            &issues,
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        let cell = &projection.cells[0];
        assert_eq!(cell.issue_indices.len(), 6);
        assert_eq!(cell.in_progress_count, 1);
        assert_eq!(cell.level, LoadLevel::Low);
    }

    #[test]
    fn untracked_status_is_ignored() {
        let issues = [issue(1, 7, Some(1))];
        let window = projection_window(date(2026, 8, 30), 1).expect("window");
        let projection = build_member_day_projection(
            &issues,
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert!(projection.cells[0].issue_indices.is_empty());
        assert_eq!(projection.diagnostics, ProjectionDiagnostics::default());
    }

    #[test]
    fn unassigned_and_outside_team_are_counted() {
        let issues = [issue(1, 3, None), issue(2, 3, Some(9))];
        let window = projection_window(date(2026, 8, 30), 1).expect("window");
        let projection = build_member_day_projection(
            &issues,
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert_eq!(projection.diagnostics.unassigned, 1);
        assert_eq!(projection.diagnostics.outside_team, 1);
    }

    #[test]
    fn invalid_date_ranges_are_counted() {
        let mut issue = issue(1, 3, Some(1));
        issue.start_date = Some(date(2026, 8, 15));
        issue.due_date = Some(date(2026, 8, 12));
        let window = projection_window(date(2026, 8, 30), 1).expect("window");
        let projection = build_member_day_projection(
            &[issue],
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert_eq!(projection.diagnostics.invalid_date_ranges, 1);
    }

    #[test]
    fn duplicate_additional_status_is_not_double_tracked() {
        let issues = [issue(1, 3, Some(1))];
        let window = projection_window(date(2026, 8, 30), 1).expect("window");
        let projection = build_member_day_projection(
            &issues,
            &[member(1)],
            IN_PROGRESS,
            &[3],
            window,
            chrono_tz::Europe::Moscow,
        );
        assert_eq!(projection.cells[0].issue_indices, vec![0]);
    }

    #[test]
    fn timezone_shifts_creation_date() {
        let mut issue = issue(1, 3, Some(1));
        issue.created_on = DateTime::parse_from_rfc3339("2026-08-29T21:30:00Z")
            .expect("ts")
            .into();
        let window = projection_window(date(2026, 8, 29), 2).expect("window");
        let projection = build_member_day_projection(
            &[issue],
            &[member(1)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert!(projection.cells[0].issue_indices.is_empty());
        assert_eq!(projection.cells[1].issue_indices, vec![0]);
    }

    #[test]
    fn cell_lookup_by_member_and_date() {
        let issues = [issue(1, 3, Some(1)), issue(2, 3, Some(2))];
        let window = projection_window(date(2026, 8, 30), 2).expect("window");
        let projection = build_member_day_projection(
            &issues,
            &[member(1), member(2)],
            IN_PROGRESS,
            ADDITIONAL,
            window,
            chrono_tz::Europe::Moscow,
        );
        assert_eq!(projection.member_index(2), Some(1));
        assert_eq!(
            projection
                .cell(1, date(2026, 8, 31))
                .expect("cell")
                .issue_indices,
            vec![1]
        );
        assert!(projection.cell(1, date(2026, 9, 2)).is_none());
    }
}
