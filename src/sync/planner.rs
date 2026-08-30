// "CalDAV" is an acronym that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Builds the desired set of calendar objects from a Redmine snapshot.

use chrono::{DateTime, NaiveDate, Utc};

use crate::{
    calendar::{ColorPalette, RenderContext, StatusOrder, build_member_day_event},
    domain::{Issue, MemberDayProjection, TeamMember},
};

/// The inputs required to compute a sync plan for one cycle.
pub struct PlanInput<'a> {
    pub source_id: &'a str,
    /// Normalized Redmine base URL (trailing slash) for issue links.
    pub redmine_base_url: &'a url::Url,
    pub issues: &'a [Issue],
    pub team: &'a [TeamMember],
    pub in_progress_status_ids: &'a [u64],
    pub additional_calendar_status_ids: &'a [u64],
    /// The mutable window start (today); `end_exclusive` is derived from the
    /// configured horizon.
    pub today: NaiveDate,
    /// Configured `calendar_days_ahead` horizon.
    pub calendar_days_ahead: u16,
    /// Timezone used to convert UTC timestamps into local calendar dates.
    pub timezone: chrono_tz::Tz,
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

/// A legacy task/summary object whose whole range lies in the future:
/// replaced by member-day rows, so it is deleted on cutover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedLegacyDelete {
    pub kind: String,
    pub object_id: String,
    pub name: String,
    pub uid: String,
    pub etag: crate::nextcloud::EntityTag,
}

/// A legacy task/summary object that straddles today: its `DTEND` is
/// truncated to today with a one-time update; the past part is preserved.
#[derive(Debug, Clone)]
pub struct PlannedLegacyTruncate {
    pub kind: String,
    pub object_id: String,
    pub name: String,
    pub uid: String,
    pub etag: crate::nextcloud::EntityTag,
    /// The rendered truncated payload (original content, `DTEND = today`).
    pub ics: String,
}

/// A complete sync plan for one cycle.
#[derive(Debug, Clone, Default)]
pub struct SyncPlan {
    pub creates: Vec<RenderedEvent>,
    pub updates: Vec<PlannedUpdate>,
    /// Current-state objects (by `name`) that are not in the desired set.
    pub deletes: Vec<PlannedDelete>,
    /// Legacy objects to remove because member-day rows replace them.
    pub legacy_deletes: Vec<PlannedLegacyDelete>,
    /// Legacy objects straddling today, truncated to `DTEND = today`.
    pub legacy_truncations: Vec<PlannedLegacyTruncate>,
    /// Frozen past member-day rows skipped by reconciliation (dry-run report).
    pub frozen_past_ignored: usize,
    /// SQLite metadata keys removed in the same batch as the plan.
    pub orphaned_state: Vec<StateObjectKey>,
}

/// Builds one daily event per enabled member per window day.
///
/// The desired set is exactly `enabled members × window days` `MemberDay`
/// events; workload and issue lists come from the shared projection, so there
/// is a single source of truth for WIP.
///
/// # Errors
///
/// Returns [`crate::error::Error::CalendarPayload`] when a member-day event
/// cannot be rendered (date overflow).
///
/// # Panics
///
/// Panics on the per-day index conversion, which fits `i64` for any window
/// that survives date arithmetic.
pub fn plan_member_day_events(
    input: &PlanInput<'_>,
    projection: &MemberDayProjection,
) -> Result<Vec<DesiredEvent>, crate::error::Error> {
    let status_order = StatusOrder {
        in_progress: input.in_progress_status_ids,
        additional: input.additional_calendar_status_ids,
    };
    let ctx = RenderContext {
        source_id: input.source_id,
        redmine_base_url: input.redmine_base_url,
        dtstamp: input.dtstamp,
        last_modified: input.dtstamp,
        sequence: 0,
    };

    let mut desired: Vec<DesiredEvent> = Vec::new();
    for (member_index, member) in projection.members.iter().enumerate() {
        for day_index in 0..projection.window.day_count() {
            let date = projection.window.start
                + chrono::Duration::days(
                    i64::try_from(day_index).expect("window day index fits in i64"),
                );
            let cell = &projection.cells[member_index * projection.window.day_count() + day_index];
            let spec = build_member_day_event(
                member,
                date,
                cell.in_progress_count,
                cell.level,
                input.issues,
                &cell.issue_indices,
                &status_order,
                input.colors,
                ctx,
            )
            .map_err(|error| crate::error::Error::CalendarPayload(error.to_string()))?;
            desired.push(desired_from_spec(spec));
        }
    }

    Ok(desired)
}

fn desired_from_spec(spec: crate::calendar::EventSpec) -> DesiredEvent {
    let payload_hash = spec.fingerprint();
    DesiredEvent { payload_hash, spec }
}

/// Renders a desired event at `sequence` for the given `dtstamp`.
///
/// Test support: lets fixtures replay exactly what a previous cycle wrote,
/// so a second identical run is observable as a no-op.
///
/// # Errors
///
/// Returns [`crate::error::Error::CalendarPayload`] if the event cannot be
/// rendered to iCalendar.
pub fn render_desired(
    event: &DesiredEvent,
    sequence: u32,
    dtstamp: chrono::DateTime<chrono::Utc>,
) -> Result<RenderedEvent, crate::error::Error> {
    let payload = event.spec.render(dtstamp, sequence).map_err(|error| {
        crate::error::Error::CalendarPayload(format!("{}: {error}", event.name()))
    })?;
    Ok(RenderedEvent {
        desired: event.clone(),
        sequence,
        ics: payload.ics,
    })
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use chrono_tz::Tz;

    use super::*;
    use crate::domain::{Reference, build_member_day_projection, projection_window};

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

    /// Builds an in-progress (status 3) issue; `due` is relative to the test month.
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

    /// The base URL is parsed once per test binary; it is valid by construction.
    static TEST_BASE_URL: std::sync::OnceLock<url::Url> = std::sync::OnceLock::new();

    /// The color palette is reused across all planner tests (identical values).
    static PALETTE: std::sync::OnceLock<ColorPalette> = std::sync::OnceLock::new();

    /// Builds the desired events for the one-member team with the given issues.
    /// Builds the desired events for the one-member planner tests.
    fn plan(issues: &[Issue]) -> Vec<DesiredEvent> {
        let team = [member(17)];
        let input = PlanInput {
            source_id: "alt-orchestra",
            redmine_base_url: TEST_BASE_URL.get_or_init(|| {
                crate::redmine::normalize_base_url(
                    &"https://redmine.example.test".parse().expect("valid URL"),
                )
            }),
            issues,
            team: &team,
            in_progress_status_ids: &[3],
            additional_calendar_status_ids: &[1],
            today: date(25),
            calendar_days_ahead: 4,
            timezone: Tz::UTC,
            colors: PALETTE.get_or_init(colors),
            dtstamp: Utc
                .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
                .single()
                .expect("ts"),
        };
        let window = projection_window(input.today, input.calendar_days_ahead).expect("window");
        let projection = build_member_day_projection(
            issues,
            &team,
            input.in_progress_status_ids,
            input.additional_calendar_status_ids,
            window,
            input.timezone,
        );
        plan_member_day_events(&input, &projection).expect("valid plan")
    }

    #[test]
    fn plans_one_event_per_member_per_window_day() {
        let plan = plan(&[]);
        assert_eq!(plan.len(), 5, "one member x five window days");
        assert!(
            plan.iter()
                .all(|event| event.kind() == crate::sync::ManagedKind::MemberDay)
        );
        assert!(plan[0].spec.summary.contains("свободен (0)"));
    }

    #[test]
    fn in_progress_and_additional_issues_appear_in_the_same_member_day() {
        // Both issues apply to the whole window (due after the last day).
        let issues = vec![
            issue(101, Some(17), Some(date(31))),
            issue_with_status(102, Some(17), 1, Some(date(31))),
        ];
        let plan = plan(&issues);
        assert_eq!(plan.len(), 5);
        // The WIP label counts only the in-progress issue; both full URLs are
        // listed in the description.
        let today = &plan[0];
        assert!(today.spec.summary.contains("низкая загрузка (1)"));
        assert!(today.spec.description.contains("/issues/101"));
        assert!(today.spec.description.contains("/issues/102"));
    }

    #[test]
    fn issue_url_uses_the_configured_base() {
        let issues = vec![issue(4352, Some(17), None)];
        let plan = plan(&issues);
        assert!(
            plan[0]
                .spec
                .description
                .contains("https://redmine.example.test/issues/4352")
        );
    }

    #[test]
    fn undated_issue_stays_in_the_member_day_description() {
        let issues = vec![issue_with_status(4370, Some(17), 1, None)]; // display-only status
        let plan = plan(&issues);
        assert_eq!(plan.len(), 5);
        assert!(
            plan[0]
                .spec
                .description
                .contains("https://redmine.example.test/issues/4370")
        );
    }

    #[test]
    fn fingerprints_are_stable_for_identical_plans() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        let a = plan(&issues);
        let b = plan(&issues);
        assert_eq!(a[0].payload_hash, b[0].payload_hash);
    }

    #[test]
    fn fingerprint_changes_when_the_due_date_moves() {
        let before = vec![issue(381, Some(17), Some(date(24)))];
        let after = vec![issue(381, Some(17), Some(date(30)))];
        let a = plan(&before);
        let b = plan(&after);
        assert_ne!(a[0].payload_hash, b[0].payload_hash);
    }

    #[test]
    fn desired_events_are_unrendered_until_reconcile() {
        let issues = vec![issue(381, Some(17), Some(date(24)))];
        assert_eq!(plan(&issues).len(), 5);
    }
}
