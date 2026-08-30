use chrono::{DateTime, Days, NaiveDate, Utc};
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

fn next_day(date: NaiveDate) -> Result<NaiveDate, IssueDateError> {
    date.checked_add_days(Days::new(1))
        .ok_or(IssueDateError::EndDateOverflow { date })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, day).expect("test date must be valid")
    }

    fn issue(start_date: Option<NaiveDate>, due_date: Option<NaiveDate>) -> Issue {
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
                .with_ymd_and_hms(2026, 7, 10, 9, 0, 0)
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
