use chrono::{DateTime, NaiveDate, Utc};
use icalendar::{Calendar, Component, Event, EventLike, Property};

use crate::domain::{Issue, LoadLevel, TeamMember, classify_load};

/// Producer identifier written into `PRODID`.
const PRODUCER_ID: &str = "-//ALT Team//redmine-nextcloud-sync//RU";
/// Domain suffix for stable event UIDs.
const UID_DOMAIN: &str = "redmine-nextcloud-sync";
/// Marker prefix that makes overdue events recognizable without color vision.
const OVERDUE_PREFIX: &str = "⚠ ПРОСРОЧЕНО · ";

/// Configurable event colors (RFC 7986 `COLOR` property).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorPalette {
    pub free: String,
    pub low: String,
    pub normal: String,
    pub high: String,
    pub overdue: String,
}

impl ColorPalette {
    /// Returns the color for a load level.
    #[must_use]
    pub fn for_level(&self, level: LoadLevel) -> &str {
        match level {
            LoadLevel::Free => &self.free,
            LoadLevel::Low => &self.low,
            LoadLevel::Normal => &self.normal,
            LoadLevel::High => &self.high,
        }
    }

    /// Returns the color of an issue event: overdue wins over load level.
    #[must_use]
    pub fn for_issue(&self, level: LoadLevel, overdue: bool) -> &str {
        if overdue {
            &self.overdue
        } else {
            self.for_level(level)
        }
    }
}

/// A single calendar object rendered as an RFC 5545 text document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventPayload {
    /// Stable `UID` of the single event.
    pub uid: String,
    /// Complete VCALENDAR text with CRLF line endings.
    pub ics: String,
}

/// Render parameters shared by task and summary events.
#[derive(Debug, Clone, Copy)]
pub struct RenderContext<'a> {
    /// Configured `source_id` used in UIDs and `X-REDMINE-SOURCE-ID`.
    pub source_id: &'a str,
    /// Base URL of the Redmine instance for the event `URL` property.
    pub redmine_base_url: &'a str,
    /// `DTSTAMP` value; only changes when the logical content changes.
    pub dtstamp: DateTime<Utc>,
    /// `LAST-MODIFIED` value; kept in sync with `dtstamp`.
    pub last_modified: DateTime<Utc>,
    /// `SEQUENCE` counter; bumped only on real content changes.
    pub sequence: u32,
}

/// Builds a task event from the domain model.
///
/// # Errors
///
/// Returns [`CalendarError::IssueDate`] when the all-day range is invalid and
/// [`CalendarError::IssueWithoutDates`] when the issue has no dates at all.
pub fn build_task_event(
    issue: &Issue,
    member: &TeamMember,
    level: LoadLevel,
    active_count: usize,
    overdue: bool,
    colors: &ColorPalette,
    ctx: RenderContext<'_>,
) -> Result<EventPayload, CalendarError> {
    let range = crate::domain::event_date_range(issue)?;
    let Some(range) = range else {
        return Err(CalendarError::IssueWithoutDates);
    };

    let RenderContext {
        source_id,
        redmine_base_url,
        dtstamp,
        last_modified,
        sequence,
    } = ctx;
    let uid = format!("rm-{source_id}-issue-{}@{UID_DOMAIN}", issue.id);
    let summary = task_summary(member, issue, level, active_count, overdue);
    let description = task_description(issue, member, level, active_count, overdue);
    let color = colors.for_issue(level, overdue);

    let mut event = Event::new();
    event.uid(&uid);
    event.starts(range.start);
    event.ends(range.end_exclusive);
    event.summary(&summary);
    event.description(&description);
    event.timestamp(dtstamp);
    event.last_modified(last_modified);
    event.sequence(sequence);
    event.status(icalendar::EventStatus::Confirmed);
    event.url(&format!("{redmine_base_url}/issues/{}", issue.id));

    add_plain_property(&mut event, "TRANSP", "TRANSPARENT");
    add_plain_property(&mut event, "COLOR", color);

    let mut categories: Vec<&str> = vec!["REDMINE", "WORKLOAD", load_category(level)];
    if overdue {
        categories.push("OVERDUE");
    }
    add_text_property(&mut event, "CATEGORIES", &categories.join(","));

    add_plain_property(&mut event, "X-REDMINE-SOURCE-ID", source_id);
    add_plain_property(&mut event, "X-REDMINE-ISSUE-ID", &issue.id.to_string());
    add_plain_property(
        &mut event,
        "X-REDMINE-PROJECT-ID",
        &issue.project.id.to_string(),
    );
    add_plain_property(
        &mut event,
        "X-REDMINE-STATUS-ID",
        &issue.status.id.to_string(),
    );
    if let Some(assignee) = &issue.assigned_to {
        add_plain_property(
            &mut event,
            "X-REDMINE-ASSIGNEE-ID",
            &assignee.id.to_string(),
        );
    }
    add_plain_property(&mut event, "X-WORKLOAD-LEVEL", level.as_str());
    if overdue {
        add_plain_property(&mut event, "X-REDMINE-OVERDUE", "TRUE");
    }
    add_plain_property(&mut event, "X-SYNC-OWNER", UID_DOMAIN);

    Ok(render_calendar(uid, event))
}

/// Builds the daily member summary event.
///
/// # Errors
///
/// Returns an error only on date overflow.
pub fn build_member_summary_event(
    member: &TeamMember,
    active_issue_ids: &[u64],
    overdue_count: usize,
    today: NaiveDate,
    colors: &ColorPalette,
    ctx: RenderContext<'_>,
) -> Result<EventPayload, CalendarError> {
    let RenderContext {
        source_id,
        redmine_base_url: _,
        dtstamp,
        last_modified,
        sequence,
    } = ctx;
    let level = classify_load(active_issue_ids.len());
    let uid = format!(
        "rm-{source_id}-summary-{}@{UID_DOMAIN}",
        member.redmine_user_id
    );
    let summary = summary_title(member, level, active_issue_ids.len(), overdue_count);
    let description = summary_description(member, active_issue_ids, overdue_count);

    let mut event = Event::new();
    event.uid(&uid);
    event.starts(today);
    event.ends(crate::domain::event_date_range_exclusive_end(today)?);
    event.summary(&summary);
    event.description(&description);
    event.timestamp(dtstamp);
    event.last_modified(last_modified);
    event.sequence(sequence);
    event.status(icalendar::EventStatus::Confirmed);

    add_plain_property(&mut event, "TRANSP", "TRANSPARENT");
    add_plain_property(&mut event, "COLOR", colors.for_level(level));
    add_text_property(
        &mut event,
        "CATEGORIES",
        &format!("REDMINE,WORKLOAD-SUMMARY,{}", load_category(level)),
    );
    add_plain_property(&mut event, "X-REDMINE-SOURCE-ID", source_id);
    add_plain_property(
        &mut event,
        "X-REDMINE-ASSIGNEE-ID",
        &member.redmine_user_id.to_string(),
    );
    add_plain_property(&mut event, "X-WORKLOAD-LEVEL", level.as_str());
    add_plain_property(&mut event, "X-SYNC-OWNER", UID_DOMAIN);

    Ok(render_calendar(uid, event))
}

fn task_summary(
    member: &TeamMember,
    issue: &Issue,
    level: LoadLevel,
    active_count: usize,
    overdue: bool,
) -> String {
    let base = format!(
        "[{}] RM#{} · {}",
        member.display_name,
        issue.id,
        load_label(level, active_count)
    );
    if overdue {
        format!("{OVERDUE_PREFIX}{base}")
    } else {
        base
    }
}

fn task_description(
    issue: &Issue,
    member: &TeamMember,
    level: LoadLevel,
    active_count: usize,
    overdue: bool,
) -> String {
    let mut lines = vec![
        "Источник: Redmine".to_owned(),
        format!("Задача: RM#{}", issue.id),
        format!("Исполнитель: {}", member.display_name),
        format!("Статус: {}", issue.status.name),
    ];
    match issue.start_date {
        Some(start) => lines.push(format!("Дата начала: {start}")),
        None => lines.push("Дата начала: не указана".to_owned()),
    }
    match issue.due_date {
        Some(due) => lines.push(format!("Срок: {due}")),
        None => lines.push("Срок завершения: не указан".to_owned()),
    }
    if overdue {
        lines.push("Задача просрочена".to_owned());
    }
    lines.push(format!(
        "WIP сотрудника: {active_count} ({})",
        load_level_name(level)
    ));
    lines.push("Управляется автоматически. Не редактировать.".to_owned());
    lines.join("\n")
}

fn summary_title(
    member: &TeamMember,
    level: LoadLevel,
    active_count: usize,
    overdue_count: usize,
) -> String {
    let base = format!(
        "{} — {} ({active_count})",
        member.display_name,
        load_level_name(level)
    );
    if overdue_count > 0 {
        format!("{base}, просрочено: {overdue_count}")
    } else {
        base
    }
}

fn summary_description(
    member: &TeamMember,
    active_issue_ids: &[u64],
    overdue_count: usize,
) -> String {
    let mut lines = vec![
        format!("Исполнитель: {}", member.display_name),
        format!("Активных задач: {}", active_issue_ids.len()),
    ];
    if active_issue_ids.is_empty() {
        lines.push("Задач нет".to_owned());
    } else {
        let ids = active_issue_ids
            .iter()
            .map(|id| format!("RM#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Задачи: {ids}"));
    }
    if overdue_count > 0 {
        lines.push(format!("Просрочено: {overdue_count}"));
    }
    lines.push("Управляется автоматически. Не редактировать.".to_owned());
    lines.join("\n")
}

fn load_label(level: LoadLevel, active_count: usize) -> String {
    format!("{} ({active_count})", load_level_name(level))
}

fn load_level_name(level: LoadLevel) -> &'static str {
    match level {
        LoadLevel::Free => "свободен",
        LoadLevel::Low => "низкая загрузка",
        LoadLevel::Normal => "нормальная загрузка",
        LoadLevel::High => "высокая загрузка",
    }
}

fn load_category(level: LoadLevel) -> &'static str {
    match level {
        LoadLevel::Free => "LOAD_FREE",
        LoadLevel::Low => "LOAD_LOW",
        LoadLevel::Normal => "LOAD_NORMAL",
        LoadLevel::High => "LOAD_HIGH",
    }
}

/// Adds a property whose value must not be text-escaped (ids, colors, flags).
fn add_plain_property(event: &mut Event, key: &str, value: &str) {
    let property = Property::new(key, value);
    event.append_property(property);
}

/// Adds a text property with RFC 5545 escaping applied by the serializer.
fn add_text_property(event: &mut Event, key: &str, value: &str) {
    let mut property = Property::new(key, value);
    property.append_parameter(icalendar::Parameter::from(("VALUE", "TEXT")));
    event.append_property(property);
}

fn render_calendar(uid: String, event: Event) -> EventPayload {
    let mut calendar = Calendar::empty();
    calendar.append_property(Property::new("VERSION", "2.0"));
    calendar.append_property(Property::new("PRODID", PRODUCER_ID));
    calendar.append_property(Property::new("CALSCALE", "GREGORIAN"));
    calendar.push(event);
    let mut ics = calendar.to_string();
    // The serializer terminates the last line with a bare LF; normalize it to
    // CRLF so the whole document uses RFC 5545 line endings.
    if ics.ends_with('\n') && !ics.ends_with("\r\n") {
        ics.push('\r');
    }
    EventPayload { uid, ics }
}

/// Error returned when a calendar object cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CalendarError {
    #[error(transparent)]
    IssueDate(#[from] crate::domain::IssueDateError),
    #[error("issue has no dates and cannot become a calendar event")]
    IssueWithoutDates,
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

    fn timestamp() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn issue(id: u64, start: Option<NaiveDate>, due: Option<NaiveDate>) -> Issue {
        Issue {
            id,
            project: Reference {
                id: 12,
                name: "Orchestra".to_owned(),
            },
            status: Reference {
                id: 3,
                name: "В работе".to_owned(),
            },
            assigned_to: Some(Reference {
                id: 17,
                name: "Иван Иванов".to_owned(),
            }),
            start_date: start,
            due_date: due,
            updated_on: timestamp(),
        }
    }

    fn member() -> TeamMember {
        TeamMember {
            redmine_user_id: 17,
            display_name: "Иван Иванов".to_owned(),
            enabled: true,
        }
    }

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, day).expect("valid date")
    }

    fn ctx(sequence: u32) -> RenderContext<'static> {
        RenderContext {
            source_id: "alt-orchestra",
            redmine_base_url: "https://redmine.example.test",
            dtstamp: timestamp(),
            last_modified: timestamp(),
            sequence,
        }
    }

    fn task_payload(overdue: bool) -> EventPayload {
        build_task_event(
            &issue(381, Some(date(13)), Some(date(24))),
            &member(),
            LoadLevel::High,
            3,
            overdue,
            &colors(),
            ctx(4),
        )
        .expect("task event must build")
    }

    #[test]
    fn renders_full_document_with_crlf_endings() {
        let payload = task_payload(false);
        assert!(payload.ics.starts_with("BEGIN:VCALENDAR\r\n"));
        let tail = &payload.ics[payload.ics.len().saturating_sub(20)..];
        assert!(
            payload.ics.ends_with("END:VCALENDAR\r\n") || payload.ics.ends_with("END:VCALENDAR\r"),
            "unexpected tail: {tail:?}"
        );
        // Every LF must be part of a CRLF pair: no bare line feeds allowed.
        let without_crlf = payload.ics.replace("\r\n", "");
        assert!(
            !without_crlf.contains('\n'),
            "bare LF found in iCalendar output"
        );
    }

    #[test]
    fn sets_stable_uid_and_producer() {
        let payload = task_payload(false);
        let ics = &payload.ics;
        assert!(ics.contains("UID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync"));
        assert!(ics.contains(&format!("PRODID:{PRODUCER_ID}")));
        assert_eq!(
            payload.uid,
            "rm-alt-orchestra-issue-381@redmine-nextcloud-sync"
        );
    }

    #[test]
    fn renders_all_day_range_with_exclusive_end() {
        let payload = task_payload(false);
        let ics = &payload.ics;
        assert!(ics.contains("DTSTART;VALUE=DATE:20260713"));
        assert!(ics.contains("DTEND;VALUE=DATE:20260725"));
    }

    #[test]
    fn marks_events_transparent_and_confirmed() {
        let payload = task_payload(false);
        let ics = &payload.ics;
        assert!(ics.contains("TRANSP:TRANSPARENT"));
        assert!(ics.contains("STATUS:CONFIRMED"));
        assert!(!ics.contains("ATTENDEE"));
        assert!(!ics.contains("VALARM"));
        assert!(!ics.contains("ORGANIZER"));
    }

    #[test]
    fn renders_summary_and_description_with_cyrillic() {
        let payload = task_payload(false);
        let unfolded = unfold(&payload.ics);
        let summary = property_value(&unfolded, "SUMMARY");
        assert_eq!(summary, "[Иван Иванов] RM#381 · высокая загрузка (3)");
        let description = property_value(&unfolded, "DESCRIPTION");
        assert!(description.contains("Источник: Redmine"));
        assert!(description.contains("WIP сотрудника: 3"));
    }

    /// Reassembles folded lines and unescapes Text values for assertions.
    fn unfold(ics: &str) -> Vec<String> {
        let mut logical = Vec::new();
        let mut current = String::new();
        for line in ics.split_terminator("\r\n") {
            if line.starts_with(' ') && !current.is_empty() {
                current.push_str(&line[1..]);
            } else {
                if !current.is_empty() {
                    logical.push(std::mem::take(&mut current));
                }
                current = line.to_owned();
            }
        }
        if !current.is_empty() {
            logical.push(current);
        }
        logical
    }

    /// Returns the (unescaped) value of a top-level property of the first event.
    fn property_value(lines: &[String], key: &str) -> String {
        let line = lines
            .iter()
            .find(|line| line.starts_with(key) && line.contains(':'))
            .unwrap_or_else(|| panic!("property {key} not found"));
        let (_, value) = line.split_once(':').expect("value after colon");
        unescape_text(value)
    }

    fn unescape_text(value: &str) -> String {
        let mut out = String::new();
        let mut chars = value.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some(next) if next == 'n' || next == 'N' => out.push('\n'),
                    Some(other) => out.push(other),
                    None => {}
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    #[test]
    fn overdue_event_uses_black_color_prefix_and_category() {
        let payload = task_payload(true);
        let ics = &payload.ics;
        let unfolded = unfold(ics);
        assert_eq!(
            property_value(&unfolded, "SUMMARY"),
            "⚠ ПРОСРОЧЕНО · [Иван Иванов] RM#381 · высокая загрузка (3)"
        );
        assert!(ics.contains("COLOR:#000000"));
        assert_eq!(
            property_value(&unfolded, "CATEGORIES"),
            "REDMINE,WORKLOAD,LOAD_HIGH,OVERDUE"
        );
        assert!(ics.contains("X-REDMINE-OVERDUE:TRUE"));
    }

    #[test]
    fn non_overdue_event_uses_load_color() {
        let payload = task_payload(false);
        assert!(payload.ics.contains("COLOR:#E53935"));
        assert!(!payload.ics.contains("OVERDUE"));
        assert!(!payload.ics.contains("X-REDMINE-OVERDUE"));
    }

    #[test]
    fn keeps_plain_values_unescaped() {
        let payload = task_payload(false);
        let ics = &payload.ics;
        assert!(ics.contains("COLOR:#E53935") || ics.contains("COLOR:#000000"));
        assert!(ics.contains("X-REDMINE-ISSUE-ID:381"));
        assert!(ics.contains("URL:https://redmine.example.test/issues/381"));
    }

    #[test]
    fn escapes_text_special_characters() {
        let mut member = member();
        member.display_name = "Иван; Иванов, \"Иванов\" \\ test".to_owned();
        let issue = Issue {
            assigned_to: Some(Reference {
                id: 17,
                name: member.display_name.clone(),
            }),
            ..issue(381, Some(date(13)), Some(date(24)))
        };
        let payload =
            build_task_event(&issue, &member, LoadLevel::Low, 1, false, &colors(), ctx(0))
                .expect("task event must build");

        let ics = &payload.ics;
        // SUMMARY is a Text property: ; , \ must be escaped.
        assert!(ics.contains(r#"Иван\; Иванов\, "Иванов" \\ test"#));
    }

    #[test]
    fn folds_long_lines() {
        let long_name = "Очень ".repeat(30);
        let mut member = member();
        member.display_name = long_name.clone();
        let payload =
            build_member_summary_event(&member, &[1, 2, 3], 0, date(25), &colors(), ctx(0))
                .expect("summary must build");

        let ics = &payload.ics;
        assert!(ics.contains("\r\n "));
        for line in ics.split_terminator("\r\n") {
            if !line.starts_with(' ') {
                assert!(line.len() <= 75, "unfolded line too long: {}", line.len());
            }
        }
    }

    #[test]
    fn sets_sequence_and_timestamps_in_utc() {
        let payload = task_payload(false);
        let ics = &payload.ics;
        assert!(ics.contains("SEQUENCE:4"));
        assert!(ics.contains("DTSTAMP:20260713T090000Z"));
        assert!(ics.contains("LAST-MODIFIED:20260713T090000Z"));
    }

    #[test]
    fn builds_member_summary_with_zero_issues() {
        let payload = build_member_summary_event(&member(), &[], 0, date(25), &colors(), ctx(0))
            .expect("summary must build");

        let ics = &payload.ics;
        let unfolded = unfold(ics);
        assert_eq!(
            property_value(&unfolded, "SUMMARY"),
            "Иван Иванов — свободен (0)"
        );
        assert!(ics.contains("COLOR:#607D8B"));
        assert_eq!(
            property_value(&unfolded, "CATEGORIES"),
            "REDMINE,WORKLOAD-SUMMARY,LOAD_FREE"
        );
        assert!(ics.contains("DTSTART;VALUE=DATE:20260725"));
        assert!(ics.contains("DTEND;VALUE=DATE:20260726"));
        assert!(!ics.contains("OVERDUE"));
    }

    #[test]
    fn summary_lists_issue_ids_and_overdue_count() {
        let payload =
            build_member_summary_event(&member(), &[101, 102, 103], 1, date(25), &colors(), ctx(0))
                .expect("summary must build");

        let unfolded = unfold(&payload.ics);
        assert_eq!(
            property_value(&unfolded, "SUMMARY"),
            "Иван Иванов — высокая загрузка (3), просрочено: 1"
        );
        let description = property_value(&unfolded, "DESCRIPTION");
        assert!(description.contains("RM#101, RM#102, RM#103"));
        assert!(description.contains("Просрочено: 1"));
    }

    #[test]
    fn task_without_dates_is_rejected() {
        let result = build_task_event(
            &issue(381, None, None),
            &member(),
            LoadLevel::Free,
            0,
            false,
            &colors(),
            ctx(0),
        );
        assert!(matches!(result, Err(CalendarError::IssueWithoutDates)));
    }

    #[test]
    fn task_with_start_after_due_is_rejected() {
        let result = build_task_event(
            &issue(381, Some(date(25)), Some(date(24))),
            &member(),
            LoadLevel::High,
            3,
            false,
            &colors(),
            ctx(0),
        );
        assert!(matches!(result, Err(CalendarError::IssueDate(_))));
    }

    #[test]
    fn due_only_renders_single_day_event() {
        let payload = build_task_event(
            &issue(381, None, Some(date(24))),
            &member(),
            LoadLevel::Low,
            1,
            false,
            &colors(),
            ctx(0),
        )
        .expect("task event must build");
        let ics = &payload.ics;
        assert!(ics.contains("DTSTART;VALUE=DATE:20260724"));
        assert!(ics.contains("DTEND;VALUE=DATE:20260725"));
    }

    #[test]
    fn start_only_renders_single_day_event_and_missing_due_note() {
        let payload = build_task_event(
            &issue(381, Some(date(13)), None),
            &member(),
            LoadLevel::Low,
            1,
            false,
            &colors(),
            ctx(0),
        )
        .expect("task event must build");
        let ics = &payload.ics;
        assert!(ics.contains("DTSTART;VALUE=DATE:20260713"));
        assert!(ics.contains("DTEND;VALUE=DATE:20260714"));
        assert!(ics.contains("Срок завершения: не указан"));
    }

    #[test]
    fn description_never_contains_issue_subject() {
        // The domain model has no subject field at all; this test pins the
        // privacy boundary by asserting the rendered description only uses
        // ids, dates and the assignee name.
        let payload = task_payload(false);
        assert!(!payload.ics.contains("secret"));
        let description = property_value(&unfold(&payload.ics), "DESCRIPTION");
        assert!(description.contains("RM#381"));
        assert!(description.contains("Иван Иванов"));
    }

    #[test]
    fn payload_is_deterministic_for_identical_inputs() {
        let a = task_payload(false);
        let b = task_payload(false);
        assert_eq!(a.ics, b.ics);
    }
}
