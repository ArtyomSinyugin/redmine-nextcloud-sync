//! Baseline benchmark: team workload calculation.

use chrono::{NaiveDate, TimeZone, Utc};
use divan::black_box;
use redmine_nextcloud_sync::domain::{
    Issue, Reference, TeamMember, build_member_day_projection, projection_window,
};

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

fn run_workload(
    member_count: usize,
    issue_count: usize,
) -> redmine_nextcloud_sync::domain::MemberDayProjection {
    let team = build_team(member_count);
    let issues: Vec<Issue> = (0..issue_count)
        .map(|i| build_issue(i, member_count))
        .collect();
    let today = NaiveDate::from_ymd_opt(2026, 7, 25).expect("date");
    let window = projection_window(today, 4).expect("window");
    build_member_day_projection(&issues, &team, &[3], &[], window, chrono_tz::Tz::UTC)
}

#[divan::bench]
fn workload_small(bencher: divan::Bencher) {
    bencher.bench(|| black_box(run_workload(10, 100)));
}

#[divan::bench]
fn workload_medium(bencher: divan::Bencher) {
    bencher.bench(|| black_box(run_workload(50, 10_000)));
}

#[divan::bench]
fn workload_large(bencher: divan::Bencher) {
    bencher.bench(|| black_box(run_workload(500, 100_000)));
}

fn main() {
    divan::main();
}
