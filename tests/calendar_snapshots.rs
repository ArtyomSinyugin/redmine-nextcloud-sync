//! Snapshot tests for the iCalendar renderer pinned to the specification
//! examples (task event and member summary).

use chrono::{NaiveDate, TimeZone, Utc};
use redmine_nextcloud_sync::calendar::{
    ColorPalette, RenderContext, build_member_summary_event, build_task_event,
};
use redmine_nextcloud_sync::domain::{Issue, LoadLevel, Reference, TeamMember};

fn ts() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
        .single()
        .expect("valid timestamp")
}

fn palette() -> ColorPalette {
    ColorPalette {
        free: "#607D8B".to_owned(),
        low: "#43A047".to_owned(),
        normal: "#F9A825".to_owned(),
        high: "#E53935".to_owned(),
        overdue: "#000000".to_owned(),
    }
}

fn ctx(sequence: u32) -> RenderContext {
    RenderContext {
        source_id: "alt-orchestra",
        redmine_base_url: "https://redmine.example.test",
        dtstamp: ts(),
        last_modified: Utc
            .with_ymd_and_hms(2026, 7, 13, 8, 55, 0)
            .single()
            .expect("valid"),
        sequence,
    }
}

fn issue() -> Issue {
    Issue {
        id: 381,
        project: Reference {
            id: 12,
            name: "Orchestra".into(),
        },
        status: Reference {
            id: 3,
            name: "В работе".into(),
        },
        assigned_to: Some(Reference {
            id: 17,
            name: "Иван Иванов".into(),
        }),
        start_date: Some(NaiveDate::from_ymd_opt(2026, 7, 13).expect("valid")),
        due_date: Some(NaiveDate::from_ymd_opt(2026, 7, 24).expect("valid")),
        updated_on: ts(),
    }
}

fn member() -> TeamMember {
    TeamMember {
        redmine_user_id: 17,
        display_name: "Иван Иванов".into(),
        enabled: true,
    }
}

/// Unfolds folded lines and unescapes Text values (except `\n`, which stays
/// literal so the whole DESCRIPTION remains one logical line) for stable
/// snapshot comparison.
fn unfold(ics: &str) -> String {
    let mut logical_lines: Vec<String> = Vec::new();
    for line in ics.split_terminator("\r\n") {
        if line.starts_with(' ') && !logical_lines.is_empty() {
            // continuation line: strip the single leading space
            let last = logical_lines.last_mut().expect("non-empty list");
            last.push_str(&line[1..]);
        } else {
            logical_lines.push(line.to_owned());
        }
    }
    logical_lines
        .into_iter()
        .map(|line| unescape(&line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn unescape(value: &str) -> String {
    let mut out = String::new();
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            // Drop the backslash and keep the escaped char as-is. "\\n" stays
            // literal (not a real newline) so the logical DESCRIPTION line
            // remains one line for per-line assertions.
            out.push(ch);
            escaped = false;
        } else if ch == char::from(92u8) {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    out
}

#[test]
fn high_load_task_event_matches_specification_snapshot() {
    let payload = build_task_event(
        &issue(),
        &member(),
        LoadLevel::High,
        3,
        false,
        &palette(),
        ctx(4),
    )
    .expect("task event must build");
    let unfolded = unfold(&payload.ics);

    assert!(unfolded.contains("BEGIN:VCALENDAR"));
    assert!(unfolded.contains("VERSION:2.0"));
    assert!(unfolded.contains("PRODID:-//ALT Team//redmine-nextcloud-sync//RU"));
    assert!(unfolded.contains("CALSCALE:GREGORIAN"));
    assert!(unfolded.contains("BEGIN:VEVENT"));
    assert!(unfolded.contains("UID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync"));
    assert!(unfolded.contains("DTSTAMP:20260713T090000Z"));
    assert!(unfolded.contains("LAST-MODIFIED:20260713T085500Z"));
    assert!(unfolded.contains("SEQUENCE:4"));
    assert!(unfolded.contains("DTSTART;VALUE=DATE:20260713"));
    assert!(unfolded.contains("DTEND;VALUE=DATE:20260725"));
    assert!(unfolded.contains("SUMMARY:[Иван Иванов] RM#381 · высокая загрузка (3)"));
    assert!(unfolded.contains("URL:https://redmine.example.test/issues/381"));
    assert!(unfolded.contains("STATUS:CONFIRMED"));
    assert!(unfolded.contains("TRANSP:TRANSPARENT"));
    assert!(unfolded.contains("COLOR:#E53935"));
    assert!(unfolded.contains("CATEGORIES;VALUE=TEXT:REDMINE,WORKLOAD,LOAD_HIGH"));
    assert!(unfolded.contains("X-REDMINE-SOURCE-ID:alt-orchestra"));
    assert!(unfolded.contains("X-REDMINE-ISSUE-ID:381"));
    assert!(unfolded.contains("X-REDMINE-PROJECT-ID:12"));
    assert!(unfolded.contains("X-REDMINE-STATUS-ID:3"));
    assert!(unfolded.contains("X-REDMINE-ASSIGNEE-ID:17"));
    assert!(unfolded.contains("X-WORKLOAD-LEVEL:HIGH"));
    assert!(unfolded.contains("X-SYNC-OWNER:redmine-nextcloud-sync"));
    assert!(unfolded.contains("END:VEVENT"));
    assert!(unfolded.contains("END:VCALENDAR"));

    let description = unfolded
        .lines()
        .find(|line| line.starts_with("DESCRIPTION"))
        .expect("description present")
        .to_owned();
    assert!(description.contains("Источник: Redmine"));
    assert!(description.contains("Задача: RM#381"));
    assert!(description.contains("Исполнитель: Иван Иванов"));
    assert!(description.contains("Статус: В работе"));
    assert!(description.contains("Дата начала: 2026-07-13"));
    assert!(description.contains("Срок: 2026-07-24"));
    assert!(description.contains("WIP сотрудника: 3"));
    assert!(description.contains("Уровень: высокая") || description.contains("высокая загрузка"));
    assert!(description.contains("Управляется автоматически. Не редактировать."));

    // Privacy boundary: no subject or description of the issue leaks in.
    assert!(!unfolded.contains("secret"));
}

#[test]
fn overdue_task_event_matches_specification_snapshot() {
    let payload = build_task_event(
        &issue(),
        &member(),
        LoadLevel::High,
        3,
        true,
        &palette(),
        ctx(5),
    )
    .expect("task event must build");
    let unfolded = unfold(&payload.ics);

    assert!(
        unfolded.contains("SUMMARY:⚠ ПРОСРОЧЕНО · [Иван Иванов] RM#381 · высокая загрузка (3)")
    );
    assert!(unfolded.contains("COLOR:#000000"));
    assert!(unfolded.contains("CATEGORIES;VALUE=TEXT:REDMINE,WORKLOAD,LOAD_HIGH,OVERDUE"));
    assert!(unfolded.contains("X-REDMINE-OVERDUE:TRUE"));
}

#[test]
fn free_member_summary_matches_specification_snapshot() {
    let payload = build_member_summary_event(
        &member(),
        &[],
        0,
        NaiveDate::from_ymd_opt(2026, 7, 25).expect("valid"),
        &palette(),
        ctx(1),
    )
    .expect("summary must build");
    let unfolded = unfold(&payload.ics);

    assert!(unfolded.contains("UID:rm-alt-orchestra-summary-17@redmine-nextcloud-sync"));
    assert!(unfolded.contains("SUMMARY:Иван Иванов — свободен (0)"));
    assert!(unfolded.contains("DTSTART;VALUE=DATE:20260725"));
    assert!(unfolded.contains("DTEND;VALUE=DATE:20260726"));
    assert!(unfolded.contains("COLOR:#607D8B"));
    assert!(unfolded.contains("CATEGORIES;VALUE=TEXT:REDMINE,WORKLOAD-SUMMARY,LOAD_FREE"));
    assert!(unfolded.contains("TRANSP:TRANSPARENT"));
    assert!(!unfolded.contains("ATTENDEE"));
    assert!(!unfolded.contains("VALARM"));
}

#[test]
fn high_member_summary_with_overdue_matches_specification_snapshot() {
    let payload = build_member_summary_event(
        &member(),
        &[101, 102, 103],
        1,
        NaiveDate::from_ymd_opt(2026, 7, 25).expect("valid"),
        &palette(),
        ctx(2),
    )
    .expect("summary must build");
    let unfolded = unfold(&payload.ics);

    assert!(unfolded.contains("SUMMARY:Иван Иванов — высокая загрузка (3), просрочено: 1"));
    assert!(unfolded.contains("COLOR:#E53935"));
    assert!(unfolded.contains("X-WORKLOAD-LEVEL:HIGH"));

    let description = unfolded
        .lines()
        .find(|line| line.starts_with("DESCRIPTION"))
        .expect("description present")
        .to_owned();
    assert!(description.contains("RM#101, RM#102, RM#103"));
    assert!(description.contains("Просрочено: 1"));
}
