//! Baseline benchmark: event fingerprint and ICS serialization.

use chrono::{NaiveDate, TimeZone, Utc};
use divan::black_box;
use std::sync::OnceLock;
use url::Url;

use redmine_nextcloud_sync::{
    calendar::{ColorPalette, RenderContext, build_task_event},
    domain::{Issue, LoadLevel, Reference, TeamMember},
};

fn issue() -> Issue {
    Issue {
        id: 381,
        project: Reference {
            id: 12,
            name: "P".to_owned(),
        },
        status: Reference {
            id: 3,
            name: "В работе".to_owned(),
        },
        assigned_to: Some(Reference {
            id: 17,
            name: "Иван Иванов".to_owned(),
        }),
        start_date: Some(NaiveDate::from_ymd_opt(2026, 7, 13).expect("date")),
        due_date: Some(NaiveDate::from_ymd_opt(2026, 7, 24).expect("date")),
        created_on: Utc
            .with_ymd_and_hms(2026, 7, 10, 9, 0, 0)
            .single()
            .expect("timestamp"),
        updated_on: Utc
            .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
            .single()
            .expect("timestamp"),
    }
}

fn member() -> TeamMember {
    TeamMember {
        redmine_user_id: 17,
        display_name: "Иван Иванов".to_owned(),
        enabled: true,
    }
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

struct Fixture {
    issue: Issue,
    member: TeamMember,
    colors: ColorPalette,
    dtstamp: chrono::DateTime<Utc>,
    ctx: RenderContext<'static>,
}

fn fixture() -> Fixture {
    let dtstamp = Utc
        .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
        .single()
        .expect("timestamp");
    Fixture {
        issue: issue(),
        member: member(),
        colors: colors(),
        dtstamp,
        ctx: RenderContext {
            source_id: "alt-orchestra",
            redmine_base_url: BASE_URL
                .get_or_init(|| Url::parse("https://redmine.example.test/").expect("valid URL")),
            dtstamp,
            last_modified: dtstamp,
            sequence: 0,
        },
    }
}

#[divan::bench]
fn build_task_spec(bencher: divan::Bencher) {
    let f = fixture();
    bencher.bench(|| {
        black_box(
            build_task_event(
                &f.issue,
                &f.member,
                LoadLevel::High,
                3,
                true,
                false,
                &f.colors,
                f.ctx,
            )
            .expect("event"),
        )
    });
}

#[divan::bench]
fn spec_fingerprint(bencher: divan::Bencher) {
    let f = fixture();
    let spec = build_task_event(
        &f.issue,
        &f.member,
        LoadLevel::High,
        3,
        true,
        false,
        &f.colors,
        f.ctx,
    )
    .expect("event");
    bencher.bench(|| black_box(spec.fingerprint()));
}

#[divan::bench]
fn render_task_event(bencher: divan::Bencher) {
    let f = fixture();
    let spec = build_task_event(
        &f.issue,
        &f.member,
        LoadLevel::High,
        3,
        true,
        false,
        &f.colors,
        f.ctx,
    )
    .expect("event");
    bencher.bench(|| black_box(spec.render(f.dtstamp, 0).expect("render")));
}

fn main() {
    divan::main();
}
