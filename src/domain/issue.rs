use chrono::{DateTime, Days, NaiveDate, Utc};
use chrono_tz::Tz;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub id: u64,
    pub name: String,
}

/// Minimal issue data allowed by the privacy boundary of the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub id: u64,
    pub project: Reference,
    pub status: Reference,
    pub assigned_to: Option<Reference>,
    pub start_date: Option<NaiveDate>,
    pub due_date: Option<NaiveDate>,
    pub created_on: DateTime<Utc>,
    pub updated_on: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllDayRange {
    pub start: NaiveDate,
    pub end_exclusive: NaiveDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum IssueDateError {
    #[error("start date {start} is later than due date {due}")]
    StartAfterDue { start: NaiveDate, due: NaiveDate },
    #[error("cannot calculate exclusive end date after {date}")]
    EndDateOverflow { date: NaiveDate },
}

/// Convert Redmine's inclusive dates to an iCalendar all-day range.
///
/// `Ok(None)` means the issue has no dates and must only appear in a member summary.
///
/// # Errors
///
/// Returns an error when the start is after the due date or the exclusive end date
/// cannot be represented.
pub fn event_date_range(issue: &Issue) -> Result<Option<AllDayRange>, IssueDateError> {
    match (issue.start_date, issue.due_date) {
        (Some(start), Some(due)) if start > due => {
            Err(IssueDateError::StartAfterDue { start, due })
        }
        (Some(start), Some(due)) => Ok(Some(AllDayRange {
            start,
            end_exclusive: next_day(due)?,
        })),
        (None, Some(due)) => Ok(Some(AllDayRange {
            start: due,
            end_exclusive: next_day(due)?,
        })),
        (Some(start), None) => Ok(Some(AllDayRange {
            start,
            end_exclusive: next_day(start)?,
        })),
        (None, None) => Ok(None),
    }
}

/// Returns the exclusive end date (`date + 1 day`) for an all-day event.
///
/// # Errors
///
/// Returns [`IssueDateError::EndDateOverflow`] when the next day cannot be
/// represented.
pub fn event_date_range_exclusive_end(date: NaiveDate) -> Result<NaiveDate, IssueDateError> {
    next_day(date)
}

#[must_use]
pub fn is_overdue(issue: &Issue, today: NaiveDate, in_progress_status_ids: &[u64]) -> bool {
    in_progress_status_ids.contains(&issue.status.id)
        && issue.due_date.is_some_and(|due| due < today)
}

/// The inclusive applicability interval of a tracked issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IssueSchedule {
    pub start: NaiveDate,
    /// `None` means an open-ended (undated) task that applies from `start`
    /// until its status or assignee changes.
    pub end_exclusive: Option<NaiveDate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum IssueScheduleError {
    #[error("due date {due} is earlier than effective start {start}")]
    EndBeforeStart { start: NaiveDate, due: NaiveDate },
    #[error("cannot represent the exclusive end date after {date}")]
    EndOverflow { date: NaiveDate },
}

/// Compute which calendar dates an issue applies to.
///
/// Undated issues are open-ended from their local creation date; dated issues
/// apply only inside their inclusive interval, clamped by the creation date.
///
/// # Errors
///
/// Returns [`IssueScheduleError::EndBeforeStart`] when the due date is earlier
/// than the effective start and [`IssueScheduleError::EndOverflow`] when the
/// exclusive end date cannot be represented.
pub fn issue_schedule(issue: &Issue, timezone: Tz) -> Result<IssueSchedule, IssueScheduleError> {
    let created = issue.created_on.with_timezone(&timezone).date_naive();
    let start = issue.start_date.map_or(created, |start| start.max(created));
    let end_exclusive = match issue.due_date {
        Some(due) => {
            if due < start {
                return Err(IssueScheduleError::EndBeforeStart { start, due });
            }
            Some(next_day(due).map_err(|_| IssueScheduleError::EndOverflow { date: due })?)
        }
        None => None,
    };
    Ok(IssueSchedule {
        start,
        end_exclusive,
    })
}

fn next_day(date: NaiveDate) -> Result<NaiveDate, IssueDateError> {
    date.checked_add_days(Days::new(1))
        .ok_or(IssueDateError::EndDateOverflow { date })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    type Case = (
        Option<u32>,
        Option<u32>,
        Result<IssueSchedule, IssueScheduleError>,
    );

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, day).expect("test date must be valid")
    }

    fn issue(start_date: Option<NaiveDate>, due_date: Option<NaiveDate>) -> Issue {
        issue_created(start_date, due_date, 10)
    }

    fn issue_created(
        start_date: Option<NaiveDate>,
        due_date: Option<NaiveDate>,
        created_day: u32,
    ) -> Issue {
        Issue {
            id: 381,
            project: Reference {
                id: 12,
                name: "Project".to_owned(),
            },
            status: Reference {
                id: 3,
                name: "Localized status".to_owned(),
            },
            assigned_to: None,
            start_date,
            due_date,
            created_on: Utc
                .with_ymd_and_hms(2026, 7, created_day, 9, 0, 0)
                .single()
                .expect("test timestamp must be valid"),
            updated_on: Utc
                .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
                .single()
                .expect("test timestamp must be valid"),
        }
    }

    #[test]
    fn converts_start_and_due_to_exclusive_range() {
        let range = event_date_range(&issue(Some(date(13)), Some(date(24))))
            .expect("date range must be valid")
            .expect("calendar range must exist");

        assert_eq!(range.start, date(13));
        assert_eq!(range.end_exclusive, date(25));
    }

    #[test]
    fn converts_due_only_to_one_day_range() {
        let range = event_date_range(&issue(None, Some(date(24))))
            .expect("date range must be valid")
            .expect("calendar range must exist");

        assert_eq!(range.start, date(24));
        assert_eq!(range.end_exclusive, date(25));
    }

    #[test]
    fn converts_start_only_to_one_day_range() {
        let range = event_date_range(&issue(Some(date(13)), None))
            .expect("date range must be valid")
            .expect("calendar range must exist");

        assert_eq!(range.start, date(13));
        assert_eq!(range.end_exclusive, date(14));
    }

    #[test]
    fn returns_none_when_both_dates_are_missing() {
        assert_eq!(
            event_date_range(&issue(None, None)).expect("missing dates are not an error"),
            None
        );
    }

    #[test]
    fn rejects_start_after_due() {
        assert!(matches!(
            event_date_range(&issue(Some(date(25)), Some(date(24)))),
            Err(IssueDateError::StartAfterDue { .. })
        ));
    }

    /// Table from the member-day plan: created = 2026-07-10, timezone UTC.
    #[test]
    fn issue_schedule_matrix() {
        let tz = Tz::UTC;
        let cases: [Case; 8] = [
            // (start, due, expected schedule) — created = 2026-07-10.
            (
                None,
                None,
                Ok(IssueSchedule {
                    start: date(10),
                    end_exclusive: None,
                }),
            ),
            (
                Some(12),
                None,
                Ok(IssueSchedule {
                    start: date(12),
                    end_exclusive: None,
                }),
            ),
            (
                Some(1),
                None,
                Ok(IssueSchedule {
                    start: date(10),
                    end_exclusive: None,
                }),
            ),
            (
                None,
                Some(15),
                Ok(IssueSchedule {
                    start: date(10),
                    end_exclusive: Some(date(16)),
                }),
            ),
            (
                Some(12),
                Some(15),
                Ok(IssueSchedule {
                    start: date(12),
                    end_exclusive: Some(date(16)),
                }),
            ),
            (
                Some(1),
                Some(15),
                Ok(IssueSchedule {
                    start: date(10),
                    end_exclusive: Some(date(16)),
                }),
            ),
            (
                Some(15),
                Some(12),
                Err(IssueScheduleError::EndBeforeStart {
                    start: date(15),
                    due: date(12),
                }),
            ),
            (
                None,
                Some(9),
                Err(IssueScheduleError::EndBeforeStart {
                    start: date(10),
                    due: date(9),
                }),
            ),
        ];
        for (start_day, due_day, expected) in cases {
            let issue = issue_created(start_day.map(date), due_day.map(date), 10);
            assert_eq!(
                issue_schedule(&issue, tz),
                expected,
                "case start={start_day:?} due={due_day:?}"
            );
        }
    }

    #[test]
    fn rejects_due_on_max_date_overflow() {
        let issue = Issue {
            due_date: Some(NaiveDate::MAX),
            ..issue(None, None)
        };
        assert!(matches!(
            issue_schedule(&issue, Tz::UTC),
            Err(IssueScheduleError::EndOverflow { .. })
        ));
    }

    #[test]
    fn created_on_uses_the_configured_timezone() {
        // 2026-07-29T21:30:00Z is already 2026-07-30 in Europe/Moscow.
        let issue = Issue {
            created_on: Utc
                .with_ymd_and_hms(2026, 7, 29, 21, 30, 0)
                .single()
                .expect("test timestamp must be valid"),
            ..issue(None, None)
        };
        let schedule = issue_schedule(&issue, Tz::Europe__Moscow).expect("valid schedule");
        assert_eq!(
            schedule.start,
            NaiveDate::from_ymd_opt(2026, 7, 30).expect("date")
        );
    }

    #[test]
    fn calculates_overdue_only_for_working_status_and_past_due_date() {
        let today = date(25);
        assert!(is_overdue(&issue(None, Some(date(24))), today, &[3]));
        assert!(!is_overdue(&issue(None, Some(date(25))), today, &[3]));
        assert!(!is_overdue(&issue(None, Some(date(26))), today, &[3]));
        assert!(!is_overdue(&issue(None, None), today, &[3]));
        assert!(!is_overdue(&issue(None, Some(date(24))), today, &[4]));
    }
}
