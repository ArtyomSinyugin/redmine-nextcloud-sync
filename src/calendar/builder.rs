use chrono::{DateTime, NaiveDate, Utc};
use icalendar::{Calendar, Component, Event, EventLike, Property};
use sha2::Digest;

use crate::domain::{Issue, LoadLevel, TeamMember, classify_load};
use crate::redmine::issue_url;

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
    /// Normalized Redmine base URL (trailing slash) for issue links.
    pub redmine_base_url: &'a url::Url,
    /// `DTSTAMP` value; only changes when the logical content changes.
    pub dtstamp: DateTime<Utc>,
    /// `LAST-MODIFIED` value; kept in sync with `dtstamp`.
    pub last_modified: DateTime<Utc>,
    /// `SEQUENCE` counter; bumped only on real content changes.
    pub sequence: u32,
}

/// The logical (non-rendered) description of one calendar object.
///
/// Change detection works on this spec, not on the rendered ICS: a `NoOp`
/// decision never serializes an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSpec {
    /// Stable iCalendar `UID`.
    pub uid: String,
    /// The DAV resource file name for the object.
    pub name: String,
    pub kind: crate::sync::ManagedKind,
    /// Stable object identity in storage form: `"381"` (task), `"17"`
    /// (member summary) or `"17:20260830"` (member day).
    pub object_id: String,
    /// All-day start (inclusive).
    pub start: NaiveDate,
    /// All-day end (exclusive).
    pub end_exclusive: NaiveDate,
    pub summary: String,
    pub description: String,
    /// RFC 7986 `COLOR` value.
    pub color: String,
    /// Comma-joined `CATEGORIES` value.
    pub categories: String,
    /// Redmine issue URL (`task` events only).
    pub url: Option<String>,
    /// Extra `X-REDMINE-*` properties in deterministic order.
    pub x_properties: Vec<(&'static str, String)>,
}

impl EventSpec {
    /// The fingerprint compared against the stored payload hash.
    ///
    /// It covers exactly the logical fields that survive across cycles;
    /// `DTSTAMP`/`LAST-MODIFIED`/`SEQUENCE` are excluded on purpose.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut hasher = sha2::Sha256::new();
        for line in [
            self.uid.as_str(),
            self.name.as_str(),
            self.kind.as_str(),
            self.object_id.as_str(),
            &self.start.format("%Y%m%d").to_string(),
            &self.end_exclusive.format("%Y%m%d").to_string(),
            &self.summary,
            &self.description,
            &self.color,
            &self.categories,
            self.url.as_deref().unwrap_or_default(),
        ] {
            hasher.update(line.as_bytes());
            hasher.update(b"\n");
        }
        for (key, value) in &self.x_properties {
            hasher.update(key.as_bytes());
            hasher.update(b":");
            hasher.update(value.as_bytes());
            hasher.update(b"\n");
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    /// Renders the full VCALENDAR document with the given `SEQUENCE`.
    ///
    /// # Errors
    ///
    /// Returns [`CalendarError::IssueDate`] on date overflow.
    pub fn render(
        &self,
        dtstamp: DateTime<Utc>,
        sequence: u32,
    ) -> Result<EventPayload, CalendarError> {
        let mut event = Event::new();
        event.uid(&self.uid);
        event.starts(self.start);
        event.ends(self.end_exclusive);
        event.summary(&self.summary);
        event.description(&self.description);
        event.timestamp(dtstamp);
        event.last_modified(dtstamp);
        event.sequence(sequence);
        event.status(icalendar::EventStatus::Confirmed);

        if let Some(url) = &self.url {
            event.url(url);
        }
        add_plain_property(&mut event, "TRANSP", "TRANSPARENT");
        add_plain_property(&mut event, "COLOR", &self.color);
        add_text_property(&mut event, "CATEGORIES", &self.categories);
        for (key, value) in &self.x_properties {
            add_plain_property(&mut event, key, value);
        }
        Ok(render_calendar(self.uid.clone(), event))
    }
}

/// Builds the logical spec of a task event.
///
/// # Errors
///
/// Returns [`CalendarError::IssueDate`] when the all-day range is invalid and
/// [`CalendarError::IssueWithoutDates`] when the issue has no dates at all.
#[allow(clippy::too_many_arguments)]
pub fn build_task_event(
    issue: &Issue,
    member: &TeamMember,
    level: LoadLevel,
    in_progress_count: usize,
    is_in_progress: bool,
    overdue: bool,
    colors: &ColorPalette,
    ctx: RenderContext<'_>,
) -> Result<EventSpec, CalendarError> {
    let range = crate::domain::event_date_range(issue)?;
    let Some(range) = range else {
        return Err(CalendarError::IssueWithoutDates);
    };

    let RenderContext {
        source_id,
        redmine_base_url,
        ..
    } = ctx;
    let issue_url = issue_url(redmine_base_url, issue.id).to_string();
    let uid = format!("rm-{source_id}-issue-{}@{UID_DOMAIN}", issue.id);
    let summary = task_summary(
        member,
        issue,
        level,
        in_progress_count,
        is_in_progress,
        overdue,
        &issue_url,
    );
    let description =
        task_description(issue, member, level, in_progress_count, overdue, &issue_url);
    let color = colors.for_issue(level, overdue).to_owned();

    let mut categories: Vec<&str> = vec!["REDMINE", "WORKLOAD", load_category(level)];
    if overdue {
        categories.push("OVERDUE");
    }

    let mut x_properties: Vec<(&'static str, String)> = vec![
        ("X-REDMINE-SOURCE-ID", source_id.to_owned()),
        ("X-REDMINE-ISSUE-ID", issue.id.to_string()),
        ("X-REDMINE-PROJECT-ID", issue.project.id.to_string()),
        ("X-REDMINE-STATUS-ID", issue.status.id.to_string()),
    ];
    if let Some(assignee) = &issue.assigned_to {
        x_properties.push(("X-REDMINE-ASSIGNEE-ID", assignee.id.to_string()));
    }
    x_properties.push(("X-WORKLOAD-LEVEL", level.as_str().to_owned()));
    if overdue {
        x_properties.push(("X-REDMINE-OVERDUE", "TRUE".to_owned()));
    }
    x_properties.push(("X-SYNC-OWNER", UID_DOMAIN.to_owned()));

    Ok(EventSpec {
        uid,
        name: crate::sync::ManagedResourceName::render(
            source_id,
            crate::sync::ManagedKind::Task,
            &issue.id.to_string(),
        ),
        kind: crate::sync::ManagedKind::Task,
        object_id: issue.id.to_string(),
        start: range.start,
        end_exclusive: range.end_exclusive,
        summary,
        description,
        color,
        categories: categories.join(","),
        url: Some(issue_url),
        x_properties,
    })
}

/// Builds the daily member summary event.
///
/// # Errors
///
/// Returns an error only on date overflow.
pub fn build_member_summary_event(
    member: &TeamMember,
    tracked_issues: &[&Issue],
    in_progress_count: usize,
    overdue_count: usize,
    today: NaiveDate,
    colors: &ColorPalette,
    ctx: RenderContext<'_>,
) -> Result<EventSpec, CalendarError> {
    let RenderContext {
        source_id,
        redmine_base_url,
        ..
    } = ctx;
    let level = classify_load(in_progress_count);
    let uid = format!(
        "rm-{source_id}-summary-{}@{UID_DOMAIN}",
        member.redmine_user_id
    );
    let summary = summary_title(member, level, in_progress_count, overdue_count);
    let description = summary_description(
        member,
        tracked_issues,
        redmine_base_url,
        in_progress_count,
        overdue_count,
    );

    Ok(EventSpec {
        uid,
        name: crate::sync::ManagedResourceName::render(
            source_id,
            crate::sync::ManagedKind::MemberSummary,
            &member.redmine_user_id.to_string(),
        ),
        kind: crate::sync::ManagedKind::MemberSummary,
        object_id: member.redmine_user_id.to_string(),
        start: today,
        end_exclusive: crate::domain::event_date_range_exclusive_end(today)?,
        summary,
        description,
        color: colors.for_level(level).to_owned(),
        categories: format!("REDMINE,WORKLOAD-SUMMARY,{}", load_category(level)),
        url: None,
        x_properties: vec![
            ("X-REDMINE-SOURCE-ID", source_id.to_owned()),
            ("X-REDMINE-ASSIGNEE-ID", member.redmine_user_id.to_string()),
            ("X-WORKLOAD-LEVEL", level.as_str().to_owned()),
            ("X-SYNC-OWNER", UID_DOMAIN.to_owned()),
        ],
    })
}

/// Builds the logical spec of one daily per-member row.
///
/// `issue_indices` are positions in the shared issue snapshot; only their ids
/// and statuses are read. The summary carries no issue links (the full list
/// lives in the description), so the event has no single `URL`.
///
/// # Errors
///
/// Returns [`CalendarError::IssueDate`] when the all-day range overflows.
#[allow(clippy::too_many_arguments)]
pub fn build_member_day_event(
    member: &TeamMember,
    date: NaiveDate,
    in_progress_count: usize,
    level: LoadLevel,
    issues: &[Issue],
    issue_indices: &[usize],
    status_order: &StatusOrder<'_>,
    colors: &ColorPalette,
    ctx: RenderContext<'_>,
) -> Result<EventSpec, CalendarError> {
    let RenderContext {
        source_id,
        redmine_base_url,
        ..
    } = ctx;
    let object_id = format!("{}:{}", member.redmine_user_id, date.format("%Y%m%d"));
    let uid = format!(
        "rm-{source_id}-member-day-{}-{}@{UID_DOMAIN}",
        member.redmine_user_id,
        date.format("%Y%m%d")
    );
    let summary = format!(
        "{} — {}",
        member.display_name,
        load_label(level, in_progress_count)
    );
    let description = member_day_description(
        member,
        date,
        issues,
        issue_indices,
        status_order,
        in_progress_count,
        redmine_base_url,
    );

    Ok(EventSpec {
        uid,
        name: crate::sync::ManagedResourceName::render(
            source_id,
            crate::sync::ManagedKind::MemberDay,
            &object_id,
        ),
        kind: crate::sync::ManagedKind::MemberDay,
        object_id,
        start: date,
        end_exclusive: crate::domain::event_date_range_exclusive_end(date)?,
        summary,
        description,
        color: colors.for_level(level).to_owned(),
        categories: format!(
            "REDMINE,WORKLOAD-SUMMARY,MEMBER-DAY,{}",
            load_category(level)
        ),
        url: None,
        x_properties: vec![
            ("X-REDMINE-SOURCE-ID", source_id.to_owned()),
            ("X-REDMINE-ASSIGNEE-ID", member.redmine_user_id.to_string()),
            (
                "X-REDMINE-SNAPSHOT-DATE",
                date.format("%Y-%m-%d").to_string(),
            ),
            ("X-WORKLOAD-LEVEL", level.as_str().to_owned()),
            ("X-SYNC-OWNER", UID_DOMAIN.to_owned()),
        ],
    })
}

/// The configured display order of tracked statuses: in-progress first, then
/// additional calendar statuses, each in configuration order.
#[derive(Debug, Clone, Copy)]
pub struct StatusOrder<'a> {
    pub in_progress: &'a [u64],
    pub additional: &'a [u64],
}

fn member_day_description(
    member: &TeamMember,
    date: NaiveDate,
    issues: &[Issue],
    issue_indices: &[usize],
    status_order: &StatusOrder<'_>,
    in_progress_count: usize,
    redmine_base_url: &url::Url,
) -> String {
    let mut lines = vec![
        format!("Дата: {}", date.format("%Y-%m-%d")),
        format!("Исполнитель: {}", member.display_name),
        format!("Задач в работе: {in_progress_count}"),
        format!("Всего отображаемых задач: {}", issue_indices.len()),
    ];
    if issue_indices.is_empty() {
        lines.push("Задач на эту дату нет.".to_owned());
    } else {
        // The snapshot is sorted by issue id, so each status group stays
        // deterministic without an extra sort.
        for status_id in status_order
            .in_progress
            .iter()
            .chain(status_order.additional)
        {
            let entries: Vec<&Issue> = issue_indices
                .iter()
                .map(|&index| &issues[index])
                .filter(|issue| issue.status.id == *status_id)
                .collect();
            if entries.is_empty() {
                continue;
            }
            let status_name = &entries[0].status.name;
            lines.push(format!("{status_name}:"));
            for issue in entries {
                lines.push(format!("- {}", issue_url(redmine_base_url, issue.id)));
            }
        }
    }
    lines.push("Управляется автоматически. Не редактировать.".to_owned());
    lines.join("\n")
}

fn task_summary(
    member: &TeamMember,
    issue: &Issue,
    level: LoadLevel,
    in_progress_count: usize,
    is_in_progress: bool,
    overdue: bool,
    issue_url: &str,
) -> String {
    let mut base = format!(
        "[{}] {} · {}",
        member.display_name, issue.status.name, issue_url
    );
    if is_in_progress {
        // Display-only issues must not look like they count toward the WIP.
        base.push_str(" · ");
        base.push_str(&load_label(level, in_progress_count));
    }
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
    in_progress_count: usize,
    overdue: bool,
    issue_url: &str,
) -> String {
    let mut lines = vec![
        "Источник: Redmine".to_owned(),
        format!("Ссылка на задачу: {issue_url}"),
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
        "Задач в работе у сотрудника: {in_progress_count} ({})",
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
    tracked_issues: &[&Issue],
    redmine_base_url: &url::Url,
    in_progress_count: usize,
    overdue_count: usize,
) -> String {
    let mut lines = vec![
        format!("Исполнитель: {}", member.display_name),
        format!("Задач в работе: {in_progress_count}"),
        format!("Всего отображаемых задач: {}", tracked_issues.len()),
    ];
    if tracked_issues.is_empty() {
        lines.push("Задач нет".to_owned());
    } else {
        lines.push("Задачи:".to_owned());
        // The snapshot is already sorted by issue id, so this list stays
        // deterministic without an extra sort.
        for issue in tracked_issues {
            let link = issue_url(redmine_base_url, issue.id).to_string();
            match crate::domain::event_date_range(issue) {
                Ok(None) => lines.push(format!(
                    "- {} — {link} — даты не указаны",
                    issue.status.name
                )),
                Err(_) => lines.push(format!(
                    "- {} — {link} — неверный диапазон дат",
                    issue.status.name
                )),
                Ok(Some(_)) => {
                    lines.push(format!("- {} — {link}", issue.status.name));
                }
            }
        }
    }
    if overdue_count > 0 {
        lines.push(format!("Просрочено задач в работе: {overdue_count}"));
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
    let content_len = ics.trim_end_matches(['\r', '\n']).len();
    ics.truncate(content_len);
    ics.push_str("\r\n");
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

/// Re-renders an existing all-day `VEVENT` payload with new inclusive
/// `DTSTART`/`DTEND` dates, the given `LAST-MODIFIED` and `SEQUENCE`, and
/// everything else (UID, SUMMARY, X-properties) preserved verbatim.
///
/// Used for the one-time legacy cutover truncation. The input must contain
/// exactly one `VEVENT`; `DTEND` is replaced even when absent. Lines are
/// unfolded first, then re-folded at 75 octets per RFC 5545.
///
/// # Errors
///
/// Returns a string error when the payload has no `VEVENT`.
pub fn truncate_event_dates(
    payload: &str,
    start_inclusive: NaiveDate,
    end_exclusive: NaiveDate,
    last_modified: DateTime<Utc>,
    sequence: u32,
) -> Result<String, String> {
    // Unfold continued lines (continuation = leading space or tab).
    let mut unfolded: Vec<String> = Vec::new();
    for physical_line in payload.lines() {
        let line = physical_line.trim_end_matches('\r');
        if line.starts_with([' ', '\t']) {
            if let Some(previous) = unfolded.last_mut() {
                previous.push_str(&line[1..]);
            }
        } else {
            unfolded.push(line.to_owned());
        }
    }

    let new_start = format!("DTSTART;VALUE=DATE:{}", start_inclusive.format("%Y%m%d"));
    let new_end = format!("DTEND;VALUE=DATE:{}", end_exclusive.format("%Y%m%d"));
    let new_modified = format!("LAST-MODIFIED:{}", last_modified.format("%Y%m%dT%H%M%SZ"));
    let new_sequence = format!("SEQUENCE:{sequence}");

    let mut out: Vec<String> = Vec::with_capacity(unfolded.len());
    let mut in_event = false;
    for line in &unfolded {
        if line.eq_ignore_ascii_case("BEGIN:VEVENT") {
            in_event = true;
            out.push(line.clone());
            continue;
        }
        if line.eq_ignore_ascii_case("END:VEVENT") {
            out.push(new_modified.clone());
            out.push(new_sequence.clone());
            out.push(line.clone());
            in_event = false;
            continue;
        }
        if in_event {
            let name = line
                .split_once(':')
                .map(|(name, _)| name.split(';').next().unwrap_or(name))
                .unwrap_or_default();
            if name.eq_ignore_ascii_case("DTSTART") {
                out.push(new_start.clone());
                continue;
            }
            if name.eq_ignore_ascii_case("DTEND") {
                out.push(new_end.clone());
                continue;
            }
            if name.eq_ignore_ascii_case("LAST-MODIFIED") || name.eq_ignore_ascii_case("SEQUENCE") {
                // Replaced right before END:VEVENT; drop the original line.
                continue;
            }
        }
        out.push(line.clone());
    }

    if !out
        .iter()
        .any(|line| line.eq_ignore_ascii_case("BEGIN:VEVENT"))
    {
        return Err("payload has no VEVENT to truncate".to_owned());
    }

    let mut ics = String::new();
    for line in &out {
        fold_line(&mut ics, line)?;
    }
    Ok(ics)
}

/// Appends one unfolded content line with CRLF endings, folded at 75 octets
/// per RFC 5545 (continuation lines start with a single space).
fn fold_line(out: &mut String, line: &str) -> Result<(), String> {
    use std::fmt::Write;
    let bytes = line.as_bytes();
    if bytes.len() <= 75 {
        write!(out, "{line}\r\n")
            .map_err(|error| format!("cannot write iCalendar line: {error}"))?;
        return Ok(());
    }
    // Cut on char boundaries, first segment up to 75 octets.
    let mut start = 0usize;
    let mut first = true;
    while start < line.len() {
        let limit = if first { 75 } else { 74 };
        let mut end = start + limit;
        while end > start && !line.is_char_boundary(end) {
            end -= 1;
        }
        let segment = &line[start..end];
        if first {
            write!(out, "{segment}\r\n")
                .map_err(|error| format!("cannot write iCalendar line: {error}"))?;
            first = false;
        } else {
            write!(out, " {segment}\r\n")
                .map_err(|error| format!("cannot write iCalendar line: {error}"))?;
        }
        start = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use chrono::{TimeZone, Utc};
    use url::Url;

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
            created_on: timestamp(),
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

    static TEST_BASE_URL: OnceLock<Url> = OnceLock::new();

    fn test_base_url() -> &'static Url {
        TEST_BASE_URL
            .get_or_init(|| Url::parse("https://redmine.example.test/").expect("valid URL"))
    }

    fn ctx(sequence: u32) -> RenderContext<'static> {
        RenderContext {
            source_id: "alt-orchestra",
            redmine_base_url: test_base_url(),
            dtstamp: timestamp(),
            last_modified: timestamp(),
            sequence,
        }
    }

    fn task_payload(overdue: bool) -> EventPayload {
        let spec = build_task_event(
            &issue(381, Some(date(13)), Some(date(24))),
            &member(),
            LoadLevel::High,
            3,
            true,
            overdue,
            &colors(),
            ctx(0),
        )
        .expect("task event must build");
        spec.render(timestamp(), 4).expect("render")
    }

    #[test]
    fn renders_full_document_with_crlf_endings() {
        let payload = task_payload(false);
        assert!(payload.ics.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(payload.ics.ends_with("END:VCALENDAR\r\n"));
        assert!(!payload.ics.ends_with("\r\n\r\n"));
        assert!(
            !payload
                .ics
                .as_bytes()
                .windows(2)
                .any(|pair| pair == b"\n\r")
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
        assert_eq!(
            summary,
            "[Иван Иванов] В работе · https://redmine.example.test/issues/381 · высокая загрузка (3)"
        );
        let description = property_value(&unfolded, "DESCRIPTION");
        assert!(description.contains("Источник: Redmine"));
        assert!(description.contains("Ссылка на задачу: https://redmine.example.test/issues/381"));
        assert!(description.contains("Задач в работе у сотрудника: 3 (высокая загрузка)"));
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
            "⚠ ПРОСРОЧЕНО · [Иван Иванов] В работе · https://redmine.example.test/issues/381 · высокая загрузка (3)"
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
        let spec = build_task_event(
            &issue,
            &member,
            LoadLevel::Low,
            1,
            true,
            false,
            &colors(),
            ctx(0),
        )
        .expect("task event must build");
        let payload = spec.render(timestamp(), 0).expect("render");

        let ics = &payload.ics;
        // SUMMARY is a Text property: ; , \ must be escaped.
        assert!(ics.contains(r#"Иван\; Иванов\, "Иванов" \\ test"#));
    }

    #[test]
    fn folds_long_lines() {
        let long_name = "Очень ".repeat(30);
        let mut member = member();
        member.display_name = long_name.clone();
        let issues = [
            issue(1, Some(date(13)), Some(date(24))),
            issue(2, Some(date(13)), Some(date(24))),
            issue(3, Some(date(13)), Some(date(24))),
        ];
        let refs: Vec<&Issue> = issues.iter().collect();
        let spec = build_member_summary_event(&member, &refs, 0, 0, date(25), &colors(), ctx(0))
            .expect("summary must build");
        let payload = spec.render(timestamp(), 0).expect("render");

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
        let spec = build_member_summary_event(&member(), &[], 0, 0, date(25), &colors(), ctx(0))
            .expect("summary must build");
        let payload = spec.render(timestamp(), 0).expect("render");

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
        let issues = [
            issue(101, Some(date(13)), Some(date(24))),
            issue(102, Some(date(13)), Some(date(24))),
            issue(103, Some(date(13)), Some(date(24))),
        ];
        let refs: Vec<&Issue> = issues.iter().collect();
        let spec = build_member_summary_event(&member(), &refs, 3, 1, date(25), &colors(), ctx(0))
            .expect("summary must build");
        let payload = spec.render(timestamp(), 0).expect("render");

        let unfolded = unfold(&payload.ics);
        assert_eq!(
            property_value(&unfolded, "SUMMARY"),
            "Иван Иванов — высокая загрузка (3), просрочено: 1"
        );
        let description = property_value(&unfolded, "DESCRIPTION");
        assert!(description.contains("Задач в работе: 3"));
        assert!(description.contains("Всего отображаемых задач: 3"));
        assert!(description.contains("- В работе — https://redmine.example.test/issues/101"));
        assert!(description.contains("- В работе — https://redmine.example.test/issues/102"));
        assert!(description.contains("- В работе — https://redmine.example.test/issues/103"));
        assert!(description.contains("Просрочено задач в работе: 1"));
    }

    #[test]
    fn task_without_dates_is_rejected() {
        let result = build_task_event(
            &issue(381, None, None),
            &member(),
            LoadLevel::Free,
            0,
            true,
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
            true,
            false,
            &colors(),
            ctx(0),
        );
        assert!(matches!(result, Err(CalendarError::IssueDate(_))));
    }

    #[test]
    fn due_only_renders_single_day_event() {
        let spec = build_task_event(
            &issue(381, None, Some(date(24))),
            &member(),
            LoadLevel::Low,
            1,
            true,
            false,
            &colors(),
            ctx(0),
        )
        .expect("task event must build");
        let payload = spec.render(timestamp(), 0).expect("render");
        let ics = &payload.ics;
        assert!(ics.contains("DTSTART;VALUE=DATE:20260724"));
        assert!(ics.contains("DTEND;VALUE=DATE:20260725"));
    }

    #[test]
    fn start_only_renders_single_day_event_and_missing_due_note() {
        let spec = build_task_event(
            &issue(381, Some(date(13)), None),
            &member(),
            LoadLevel::Low,
            1,
            true,
            false,
            &colors(),
            ctx(0),
        )
        .expect("task event must build");
        let payload = spec.render(timestamp(), 0).expect("render");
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
        assert!(description.contains("https://redmine.example.test/issues/381"));
        assert!(description.contains("Иван Иванов"));
    }

    #[test]
    fn payload_is_deterministic_for_identical_inputs() {
        let a = task_payload(false);
        let b = task_payload(false);
        assert_eq!(a.ics, b.ics);
    }

    fn member_day_spec(issues: &[Issue], indices: &[usize]) -> EventSpec {
        build_member_day_event(
            &member(),
            date(25),
            1,
            LoadLevel::Low,
            issues,
            indices,
            &StatusOrder {
                in_progress: &[3],
                additional: &[4],
            },
            &colors(),
            ctx(0),
        )
        .expect("member day must build")
    }

    #[test]
    fn member_day_renders_stable_identity_and_all_day_range() {
        let spec = member_day_spec(&[], &[]);
        assert_eq!(
            spec.uid,
            "rm-alt-orchestra-member-day-17-20260725@redmine-nextcloud-sync"
        );
        assert_eq!(spec.name, "rm-alt-orchestra-member-day-17-20260725.ics");
        assert_eq!(spec.object_id, "17:20260725");
        let ics = spec.render(timestamp(), 0).expect("render").ics;
        assert!(ics.contains("DTSTART;VALUE=DATE:20260725"));
        assert!(ics.contains("DTEND;VALUE=DATE:20260726"));
        assert!(ics.contains("TRANSP:TRANSPARENT"));
    }

    #[test]
    fn member_day_summary_uses_load_label_and_color() {
        let spec = member_day_spec(&[], &[]);
        let unfolded = unfold(&spec.render(timestamp(), 0).expect("render").ics);
        assert_eq!(
            property_value(&unfolded, "SUMMARY"),
            "Иван Иванов — низкая загрузка (1)"
        );
        assert!(
            spec.render(timestamp(), 0)
                .expect("render")
                .ics
                .contains("COLOR:#43A047")
        );
    }

    #[test]
    fn member_day_empty_day_has_plain_description() {
        let spec = member_day_spec(&[], &[]);
        assert_eq!(spec.url, None);
        let description = property_value(
            &unfold(&spec.render(timestamp(), 0).expect("render").ics),
            "DESCRIPTION",
        );
        assert!(description.contains("Дата: 2026-07-25"));
        assert!(description.contains("Исполнитель: Иван Иванов"));
        assert!(description.contains("Задач в работе: 1"));
        assert!(description.contains("Всего отображаемых задач: 0"));
        assert!(description.contains("Задач на эту дату нет."));
        assert!(description.contains("Управляется автоматически. Не редактировать."));
    }

    #[test]
    fn member_day_groups_issues_by_status_with_full_urls() {
        let mut issues = [
            issue(101, Some(date(25)), Some(date(28))),
            issue(102, Some(date(25)), Some(date(28))),
            issue(103, Some(date(25)), Some(date(28))),
        ];
        for issue in &mut issues {
            issue.status.id = 4;
        }
        let spec = member_day_spec(&issues, &[0, 1, 2]);
        let description = property_value(
            &unfold(&spec.render(timestamp(), 0).expect("render").ics),
            "DESCRIPTION",
        );
        assert!(description.contains("Всего отображаемых задач: 3"));
        assert!(description.contains("- https://redmine.example.test/issues/101"));
        assert!(description.contains("- https://redmine.example.test/issues/102"));
        assert!(description.contains("- https://redmine.example.test/issues/103"));
        assert!(!description.contains("RM#"));
    }

    #[test]
    fn member_day_uses_subpath_base_url_for_issue_links() {
        let issues = [issue(101, Some(date(25)), Some(date(28)))];
        let spec = build_member_day_event(
            &member(),
            date(25),
            1,
            LoadLevel::Low,
            &issues,
            &[0],
            &StatusOrder {
                in_progress: &[3],
                additional: &[],
            },
            &colors(),
            RenderContext {
                source_id: "alt-orchestra",
                redmine_base_url: &Url::parse("https://my.basealt.space/redmine/")
                    .expect("valid URL"),
                dtstamp: timestamp(),
                last_modified: timestamp(),
                sequence: 0,
            },
        )
        .expect("member day must build");
        let description = property_value(
            &unfold(&spec.render(timestamp(), 0).expect("render").ics),
            "DESCRIPTION",
        );
        assert!(description.contains("- https://my.basealt.space/redmine/issues/101"));
    }

    #[test]
    fn member_day_has_deterministic_fingerprint() {
        let a = member_day_spec(&[], &[]);
        let b = member_day_spec(&[], &[]);
        assert_eq!(a.fingerprint(), b.fingerprint());
        let changed = build_member_day_event(
            &member(),
            date(26),
            1,
            LoadLevel::Low,
            &[],
            &[],
            &StatusOrder {
                in_progress: &[3],
                additional: &[4],
            },
            &colors(),
            ctx(0),
        )
        .expect("member day must build");
        assert_ne!(a.fingerprint(), changed.fingerprint());
    }

    #[test]
    fn truncation_rewrites_dates_and_sequence_preserving_identity() {
        let payload = "BEGIN:VCALENDAR\r\nPRODID:-//x//y//EN\r\nBEGIN:VEVENT\r\nUID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync\r\nDTSTART;VALUE=DATE:20260720\r\nDTEND;VALUE=DATE:20260815\r\nSUMMARY:[Ivan] RM#381 high load (3)\r\nSEQUENCE:4\r\nLAST-MODIFIED:20260720T090000Z\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:alt-orchestra\r\nDESCRIPTION:Source: Redmine\\, long line that must be folded by the truncation renderer because it is definitely longer than seventy five octets in total length.\r\nEND:VEVENT\r\nEND:VCALENDAR";
        let start = NaiveDate::from_ymd_opt(2026, 7, 20).expect("date");
        let end = NaiveDate::from_ymd_opt(2026, 8, 30).expect("date");
        let modified = Utc
            .with_ymd_and_hms(2026, 8, 30, 9, 0, 0)
            .single()
            .expect("ts");
        let ics = truncate_event_dates(payload, start, end, modified, 5).expect("truncated");

        // Dates and sequence are rewritten...
        assert!(ics.contains("DTSTART;VALUE=DATE:20260720"));
        assert!(ics.contains("DTEND;VALUE=DATE:20260830"));
        assert!(ics.contains("SEQUENCE:5\r\n"));
        assert!(ics.contains("LAST-MODIFIED:20260830T090000Z\r\n"));
        // ...while identity and content are preserved.
        assert!(ics.contains("UID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync"));
        assert!(ics.contains("X-SYNC-OWNER:redmine-nextcloud-sync"));
        assert!(ics.contains("X-REDMINE-SOURCE-ID:alt-orchestra"));
        assert!(ics.contains("SUMMARY:[Ivan] RM#381 high load (3)"));
        // The folded description unfolds back to the original text.
        let unfolded: String = ics.lines().map(|line| line.trim_end_matches('\r')).fold(
            String::new(),
            |mut acc, line| {
                if line.starts_with([' ', '\t']) {
                    let cut = acc.len().saturating_sub(1);
                    acc.truncate(cut);
                    acc.push_str(&line[1..]);
                } else {
                    acc.push_str(line);
                    acc.push('\n');
                }
                acc
            },
        );
        assert!(
            unfolded.contains("Source: Redmine") && unfolded.contains("octets in"),
            "unfolded={unfolded:?}"
        );
    }

    #[test]
    fn truncation_rejects_payloads_without_vevent() {
        assert!(
            truncate_event_dates(
                "BEGIN:VCALENDAR\r\nEND:VCALENDAR",
                NaiveDate::from_ymd_opt(2026, 7, 20).expect("date"),
                NaiveDate::from_ymd_opt(2026, 8, 30).expect("date"),
                Utc.with_ymd_and_hms(2026, 8, 30, 9, 0, 0)
                    .single()
                    .expect("ts"),
                1
            )
            .is_err()
        );
    }
}
