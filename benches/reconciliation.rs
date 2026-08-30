//! Baseline benchmark: desired-state reconciliation planning.

use chrono::{NaiveDate, TimeZone, Utc};
use divan::black_box;
use std::sync::OnceLock;
use url::Url;

use redmine_nextcloud_sync::{
    calendar::ColorPalette,
    domain::{Issue, Reference, TeamMember},
    domain::{build_member_day_projection, projection_window},
    nextcloud::{EntityTag, multistatus::Resource},
    state::ManagedObject,
    sync::{PlanInput, plan_member_day_events, reconcile},
};

const SOURCE: &str = "alt-orchestra";

fn build_issue(index: usize, members: usize) -> Issue {
    let base = Utc
        .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
        .single()
        .expect("timestamp");
    Issue {
        id: u64::try_from(index + 1).expect("id fits"),
        project: Reference {
            id: 12,
            name: "P".to_owned(),
        },
        status: Reference {
            id: 3,
            name: "В работе".to_owned(),
        },
        assigned_to: Some(Reference {
            id: u64::try_from(index % members + 1).expect("id fits"),
            name: "A".to_owned(),
        }),
        start_date: None,
        due_date: Some(NaiveDate::from_ymd_opt(2026, 7, 24).expect("date")),
        created_on: base,
        updated_on: base,
    }
}

fn build_team(count: usize) -> Vec<TeamMember> {
    (1..=count)
        .map(|id| TeamMember {
            redmine_user_id: u64::try_from(id).expect("id fits"),
            display_name: format!("M{id}"),
            enabled: true,
        })
        .collect()
}

fn colors() -> ColorPalette {
    ColorPalette {
        free: "#607D8B".to_owned(),
        low: "#43A047".to_owned(),
        normal: "#F9A825".to_owned(),
        high: "#E53935".to_owned(),
        overdue: "#000000".to_owned(),
    }
}

static BASE_URL: OnceLock<Url> = OnceLock::new();

/// Plans `count` task events and reconciles them against an empty calendar.
fn run_reconciliation(count: usize) {
    let members = count.min(50);
    let team = build_team(members);
    let issues: Vec<Issue> = (0..count).map(|i| build_issue(i, members)).collect();
    let input = PlanInput {
        source_id: SOURCE,
        redmine_base_url: BASE_URL
            .get_or_init(|| Url::parse("https://r.test/").expect("valid URL")),
        issues: &issues,
        team: &team,
        in_progress_status_ids: &[3],
        additional_calendar_status_ids: &[],
        today: NaiveDate::from_ymd_opt(2026, 7, 25).expect("date"),
        calendar_days_ahead: 4,
        timezone: chrono_tz::Tz::UTC,
        colors: &colors(),
        dtstamp: Utc
            .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
            .single()
            .expect("timestamp"),
    };
    let window = projection_window(input.today, input.calendar_days_ahead).expect("window");
    let projection = build_member_day_projection(
        &issues,
        &team,
        input.in_progress_status_ids,
        input.additional_calendar_status_ids,
        window,
        input.timezone,
    );
    let desired = plan_member_day_events(&input, &projection).expect("valid plan");

    // Second run: identical state -> no-op path (the hot case in production).
    let current: Vec<Resource> = desired
        .iter()
        .map(|event| Resource {
            href: event.name().to_owned(),
            etag: Some(EntityTag::parse("\"live\"").expect("valid tag")),
            content_type: None,
            calendar_data: Some(format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:{}\r\nSEQUENCE:1\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:{SOURCE}\r\nEND:VEVENT\r\nEND:VCALENDAR",
                event.uid()
            )),
        })
        .collect();
    let state: Vec<ManagedObject> = desired
        .iter()
        .map(|event| ManagedObject {
            source_id: SOURCE.to_owned(),
            object_kind: event.kind().as_str().to_owned(),
            object_id: event.object_id().to_string(),
            href: format!("/cal/team/{}", event.name()),
            uid: event.uid().to_owned(),
            etag: Some(EntityTag::parse("\"live\"").expect("valid tag")),
            payload_hash: event.payload_hash.clone(),
            sequence: 1,
        })
        .collect();

    black_box(
        reconcile(
            SOURCE,
            desired,
            &current,
            &state,
            NaiveDate::from_ymd_opt(2026, 7, 25).expect("date"),
            chrono_tz::Tz::UTC,
            Utc.with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
                .single()
                .expect("ts"),
        )
        .expect("plan"),
    );
}

#[divan::bench]
fn reconciliation_small(bencher: divan::Bencher) {
    bencher.bench(|| run_reconciliation(100));
}

#[divan::bench]
fn reconciliation_medium(bencher: divan::Bencher) {
    bencher.bench(|| run_reconciliation(10_000));
}

#[divan::bench]
fn reconciliation_large(bencher: divan::Bencher) {
    bencher.bench(|| run_reconciliation(100_000));
}

fn main() {
    divan::main();
}
