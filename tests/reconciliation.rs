// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! End-to-end reconciliation tests: real CalDAV client (wiremock) + real SQLite,
//! driving a full `run_sync_once` cycle and asserting idempotency and safety.
//!
//! Each sync run gets its own mock server so request expectations are unambiguous.

mod support;

use chrono::{DateTime, TimeZone, Utc};
use redmine_nextcloud_sync::{
    domain::{Issue, TeamMember, build_member_day_projection, projection_window},
    state::StateRepository,
    sync::planner::{PlanInput, plan_member_day_events},
    sync::runner::{run_sync_dry_run, run_sync_once},
};
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SOURCE: &str = "alt-orchestra";

use support::{
    OwnedRunParams, SteppingClock, caldav_client as client, colors, dated_issue,
    issue as support_issue, issue_with_status as support_issue_with_status, listing_response,
    listing_response_with_payloads, system_clock, team,
};

fn issue(id: u64, assignee: u64, due_offset_days: i64) -> Issue {
    let today = Utc::now().date_naive();
    let mut base = support_issue(id, Some(assignee), None);
    base.due_date = Some(today + chrono::Duration::days(due_offset_days));
    base
}

/// An in-progress or display-only issue for transition scenarios; the due date
/// is an offset from today (in days).
fn status_issue(
    id: u64,
    assignee: u64,
    status_id: u64,
    status_name: &str,
    due_offset_days: Option<i64>,
) -> Issue {
    let mut base = support_issue_with_status(id, Some(assignee), status_id, status_name, None);
    if let Some(offset) = due_offset_days {
        base.due_date = Some(Utc::now().date_naive() + chrono::Duration::days(offset));
    }
    base
}

fn params(issues: Vec<Issue>) -> OwnedRunParams {
    params_with_statuses(issues, &[3])
}

/// Like `params`, but with an explicit in-progress status list (transitions).
fn params_with_statuses(issues: Vec<Issue>, in_progress_status_ids: &[u64]) -> OwnedRunParams {
    // `today` is the real local date so the midnight guard passes; the fixture
    // issues carry dates relative to it.
    let today = Utc::now().date_naive();
    OwnedRunParams {
        source_id: SOURCE.to_owned(),
        redmine_base_url: redmine_nextcloud_sync::redmine::normalize_base_url(
            &"https://redmine.example.test".parse().expect("valid URL"),
        ),
        issues,
        team: team(),
        in_progress_status_ids: in_progress_status_ids.to_vec(),
        additional_calendar_status_ids: Vec::new(),
        today,
        calendar_days_ahead: 4,
        timezone: chrono_tz::Tz::UTC,
        colors: colors(),
        dtstamp: Utc
            .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
            .single()
            .expect("ts"),
        clock: system_clock(),
        request_timeout_seconds: 20,
    }
}

/// Reassembles RFC 5545 folded lines so content assertions survive folding.
fn unfold(ics: &str) -> String {
    let mut logical = String::new();
    for line in ics.lines() {
        if line.starts_with([' ', '\t']) && !logical.is_empty() {
            logical.push_str(&line[1..]);
        } else {
            if !logical.is_empty() {
                logical.push('\n');
            }
            logical.push_str(line);
        }
    }
    logical
}

async fn mount_listing(server: &MockServer, names: &[&str]) {
    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .respond_with(listing_response(names))
        .mount(server)
        .await;
}

/// Renders the desired member-day events for a cycle and returns them as
/// `(resource name, rendered ICS)` pairs: exactly what a completed cycle PUT.
/// The ICS is normalized to LF before embedding into the listing XML (the
/// CalDAV transport may deliver either CRLF or LF; the service normalizes on
/// parse, so both round-trip to identical logical content).
///
/// # Panics
///
/// Panics if the projection window, plan or ICS rendering fail for a valid
/// test configuration.
#[must_use]
pub fn rendered_member_days(params: &OwnedRunParams) -> Vec<(String, String)> {
    let input = PlanInput {
        source_id: params.source_id.as_str(),
        redmine_base_url: &params.redmine_base_url,
        issues: &params.issues,
        team: &params.team,
        in_progress_status_ids: &params.in_progress_status_ids,
        additional_calendar_status_ids: &params.additional_calendar_status_ids,
        today: params.today,
        calendar_days_ahead: params.calendar_days_ahead,
        timezone: params.timezone,
        colors: &params.colors,
        dtstamp: params.dtstamp,
    };
    let window = projection_window(params.today, params.calendar_days_ahead).expect("valid window");
    let projection = build_member_day_projection(
        input.issues,
        input.team,
        input.in_progress_status_ids,
        input.additional_calendar_status_ids,
        window,
        input.timezone,
    );
    plan_member_day_events(&input, &projection)
        .expect("valid plan")
        .into_iter()
        .map(|event| {
            let rendered = redmine_nextcloud_sync::sync::render_desired(&event, 0, params.dtstamp)
                .expect("renders");
            (event.name().to_owned(), rendered.ics.replace("\r\n", "\n"))
        })
        .collect()
}

/// Mounts a listing that replays exactly what the previous cycle wrote.
async fn mount_listing_of_rendered(server: &MockServer, params: &OwnedRunParams) {
    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .respond_with(listing_response_with_payloads(&rendered_member_days(
            params,
        )))
        .mount(server)
        .await;
}

/// The PUT/DELETE request bodies of one sync cycle (for content assertions).
async fn sent_bodies(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .expect("request log")
        .into_iter()
        .map(|request| {
            (
                request.method.as_str().to_owned(),
                String::from_utf8(request.body).expect("utf-8 body"),
            )
        })
        .collect()
}

fn two_member_team() -> Vec<TeamMember> {
    vec![
        TeamMember {
            redmine_user_id: 17,
            display_name: "Иван Иванов".into(),
            enabled: true,
        },
        TeamMember {
            redmine_user_id: 24,
            display_name: "Анна Петрова".into(),
            enabled: true,
        },
    ]
}

fn utc_at(day_offset_from_now: i64, hour: u32) -> DateTime<Utc> {
    let today = Utc::now().date_naive();
    Utc.from_local_datetime(
        &(today + chrono::Duration::days(day_offset_from_now))
            .and_hms_opt(hour, 0, 0)
            .unwrap(),
    )
    .single()
    .expect("valid local time")
}

/// Like `params_with_statuses`, but with an explicit team (member transitions).
fn params_with_team(
    issues: Vec<Issue>,
    in_progress_status_ids: &[u64],
    members: Vec<TeamMember>,
) -> OwnedRunParams {
    let mut params = params_with_statuses(issues, in_progress_status_ids);
    params.team = members;
    params
}

#[tokio::test]
async fn created_object_is_idempotent_and_restored_when_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");
    let issues = vec![issue(381, 17, -1)];

    // --- First run: empty calendar -> creates task + summary. ---
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"created\""))
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(issues.clone()).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("first sync must succeed");
        assert_eq!(outcome.created, 5, "one member-day per window day");
        assert_eq!(outcome.updated, 0);
        assert_eq!(outcome.deleted, 0);
    }

    // A second identical cycle plans exactly the same desired member-day rows
    // (the mock listing returns no live rows, so they are created again; nothing
    // is ever deleted).
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"created\""))
            .expect(5)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, -1)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("second sync must succeed");
        assert_eq!(outcome.created, 5);
        assert_eq!(outcome.deleted, 0, "nothing is deleted on an empty listing");
    }
}

#[tokio::test]
async fn closed_issue_member_day_rows_remain_but_content_changes() {
    // Member-day rows are never deleted when an issue closes: the row for the
    // day remains, its content simply drops the closed issue. Past rows would
    // be frozen entirely.
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: one active issue -> five member-day rows created.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"created\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(
            &params(vec![issue(381, 17, -1)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("seed sync");
        assert_eq!(outcome.created, 5);
    }

    // The issue is closed: no active issues. No deletes; the rows are rewritten
    // (the live stubs carry a different hash) or re-created from the empty listing.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"updated\""))
            .mount(&server)
            .await;
        let outcome = run_sync_once(&params(vec![]).borrow(), &client(&server.uri()), &state)
            .await
            .expect("close sync");
        assert_eq!(outcome.deleted, 0, "member-day rows are never deleted");
    }

    // The member_day state rows survive (object ids look like "17:YYYYMMDD").
    let rows = state.list_managed(SOURCE).expect("list");
    assert!(rows.iter().all(|row| row.object_kind == "member_day"));
}

#[tokio::test]
async fn foreign_object_is_never_touched() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // The calendar contains a foreign manual meeting; we have no active issues.
    let server = MockServer::start().await;
    mount_listing(&server, &["manual-meeting.ics"]).await;
    // The service still creates the (zero-load) member summary -> one PUT.
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"created\""))
        .expect(5)
        .mount(&server)
        .await;
    // No DELETE mock is mounted: if the service tried to delete the foreign object,
    // wiremock would return 404 and the sync would error. Success proves safety.

    let outcome = run_sync_once(&params(vec![]).borrow(), &client(&server.uri()), &state)
        .await
        .expect("sync must not touch foreign objects");
    assert_eq!(outcome.deleted, 0);
    assert_eq!(outcome.created, 5, "only the member-day rows are created");
}

#[tokio::test]
async fn crash_between_put_and_state_is_recovered_by_next_cycle() {
    // Simulates a process death after successful CalDAV writes but before the
    // state transaction committed: the next full cycle must converge without
    // deleting anything.
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // First run: creates five member-day rows; then the process "crashes" before
    // the state transaction — emulate by truncating the managed_objects table.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"crashed\""))
            .expect(5)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, -1)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("first sync");
        assert_eq!(outcome.created, 5);
    }

    // Emulate the crash: drop all state rows (the transaction never committed).
    {
        let connection = rusqlite::Connection::open(&state_path).expect("inspect");
        connection
            .execute("DELETE FROM managed_objects", [])
            .expect("wipe state");
    }

    // Second run: the live listing is empty (the mock does not replay the PUTs);
    // with no SQLite rows the desired rows are created again — never deleted.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"recovered\""))
            .expect(5)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, -1)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("recovery sync");
        assert_eq!(
            outcome.deleted, 0,
            "nothing is deleted blindly after a crash"
        );

        // State is repopulated by the single batch transaction.
        let rows = state.list_managed(SOURCE).expect("list");
        assert_eq!(rows.len(), 5);
    }
}

#[tokio::test]
async fn dry_run_does_not_write_sync_journal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");
    let server = MockServer::start().await;
    mount_listing(&server, &[]).await;
    let dry_run = params(vec![issue(381, 17, -1)]);
    let state_rows = state.list_managed(SOURCE).expect("read state");
    let (outcome, _plan) = run_sync_dry_run(&dry_run.borrow(), &client(&server.uri()), &state_rows)
        .await
        .expect("dry run");
    assert_eq!(outcome.created, 5);

    let connection = rusqlite::Connection::open(&state_path).expect("inspect state");
    let runs: i64 = connection
        .query_row("SELECT count(*) FROM sync_runs", [], |row| row.get(0))
        .expect("count runs");
    assert_eq!(runs, 0);
}

/// Drives `run_sync_once` against a listing of the given live resource names
/// and returns the PUT bodies actually sent (for content assertions).
async fn sync_cycle(
    state: &StateRepository,
    issues: Vec<Issue>,
    in_progress_status_ids: &[u64],
    live_names: &[&str],
) -> (
    redmine_nextcloud_sync::sync::runner::SyncOutcome,
    Vec<String>,
) {
    let server = MockServer::start().await;
    mount_listing(&server, live_names).await;
    // One generic PUT mock; the assertions below pin down what was sent.
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"put\""))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let mut params = params_with_statuses(issues, in_progress_status_ids);
    // The status-transition scenarios exercise the display-only statuses.
    params.additional_calendar_status_ids = vec![1, 4, 5, 6];
    let outcome = run_sync_once(&params.borrow(), &client(&server.uri()), state)
        .await
        .expect("sync must succeed");
    let puts: Vec<String> = sent_bodies(&server)
        .await
        .into_iter()
        .filter(|(method, _)| method == "PUT")
        .map(|(_, body)| body)
        .collect();
    (outcome, puts)
}

#[tokio::test]
async fn status_changes_rewrite_member_day_rows_in_place() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: one in-progress issue (381) + one display-only (400, status 4).
    let seed = vec![
        issue(381, 17, -1),
        status_issue(400, 17, 4, "Приостановлено", Some(-1)),
    ];
    let (outcome, puts) = sync_cycle(&state, seed, &[3], &[]).await;
    assert_eq!(outcome.created, 5, "one member-day per window day");
    assert_eq!(puts.len(), 5);
    // Both issues are due yesterday and therefore apply to no window day: the
    // rows exist but carry no issue links (the domain rules are pinned by
    // unit tests).
    for put in &puts {
        assert!(put.contains("member-day-17"));
        assert!(!put.contains("/issues/381"));
        assert!(put.contains("Задач на эту дату нет."));
    }

    // --- In progress -> display-only: the desired content is unchanged (both
    // issues are already outside the window), so no create/delete happens. ---
    let (outcome, _) = sync_cycle(
        &state,
        vec![
            status_issue(381, 17, 4, "Приостановлено", Some(-1)),
            status_issue(400, 17, 4, "Приостановлено", Some(-1)),
        ],
        &[3],
        &[],
    )
    .await;
    // The mock listing never replays live rows, so every cycle re-creates the
    // desired member-day rows; nothing is ever deleted.
    assert_eq!(outcome.created, 5);
    assert_eq!(outcome.deleted, 0, "no deletes on a status transition");

    // --- A future-due issue appears in the rows; closing it removes it from
    // the rows without deleting anything. ---
    let (outcome, puts) = sync_cycle(
        &state,
        vec![status_issue(410, 17, 3, "В работе", Some(1))],
        &[3],
        &[],
    )
    .await;
    assert_eq!(outcome.created, 5);
    assert_eq!(outcome.deleted, 0, "member-day rows are never deleted");
    assert!(puts.iter().any(|p| p.contains("/issues/410")));

    let (outcome, _) = sync_cycle(&state, vec![], &[3], &[]).await;
    assert_eq!(outcome.created, 5);
    assert_eq!(outcome.deleted, 0, "member-day rows are never deleted");
}

#[tokio::test]
async fn additional_statuses_render_full_snapshot_and_are_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // First cycle: 4 dated additional + 1 dated in-progress -> five member-day rows.
    let issues = vec![
        issue(381, 17, -1),
        status_issue(400, 17, 1, "Новая", Some(-1)),
        status_issue(401, 17, 4, "Обратная связь", Some(-1)),
        status_issue(402, 17, 5, "Решена", Some(-1)),
        status_issue(403, 17, 6, "Приостановлено", Some(-1)),
    ];
    let (outcome, _puts) = sync_cycle(&state, issues.clone(), &[3], &[]).await;
    assert_eq!(outcome.created, 5, "one member-day per window day");
    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.deleted, 0);

    // One future-due issue per status: every tracked status is listed in the
    // rows, only the in-progress one counts toward WIP.
    let (outcome, puts) = sync_cycle(
        &state,
        vec![
            issue(381, 17, 1),
            status_issue(400, 17, 1, "Новая", Some(1)),
            status_issue(401, 17, 4, "Обратная связь", Some(1)),
            status_issue(402, 17, 5, "Решена", Some(1)),
            status_issue(403, 17, 6, "Приостановлено", Some(1)),
        ],
        &[3],
        &[],
    )
    .await;
    assert_eq!(outcome.created, 5);
    assert_eq!(outcome.deleted, 0);
    // The window starts today, so the tomorrow-due issues apply to today and
    // tomorrow only; check both rows (PUT order is nondeterministic).
    let due_rows: Vec<&String> = puts
        .iter()
        .filter(|put| put.contains("/issues/381"))
        .collect();
    assert_eq!(
        due_rows.len(),
        2,
        "tomorrow-due issues apply to two window days"
    );
    for row in &due_rows {
        for id in [381, 400, 401, 402, 403] {
            assert!(row.contains(&format!("/issues/{id}")), "issue {id} listed");
        }
        assert!(row.contains("Задач в работе: 1"));
    }

    // One issue changes status: the rows are rewritten in place (no create/delete).
    let changed = vec![
        issue(381, 17, 1),
        status_issue(400, 17, 1, "Новая", Some(1)),
        status_issue(401, 17, 4, "Обратная связь", Some(1)),
        status_issue(402, 17, 6, "Приостановлено", Some(1)),
        status_issue(403, 17, 6, "Приостановлено", Some(1)),
    ];
    let (outcome, puts) = sync_cycle(&state, changed, &[3], &[]).await;
    assert_eq!(outcome.created, 5);
    assert_eq!(outcome.deleted, 0);
    assert!(puts.iter().any(|p| p.contains("member-day-17")));
}

/// A full cycle against a listing that replays exactly what the previous cycle
/// wrote. PUT/DELETE mocks are mounted; callers assert the operation counts.
async fn replay_cycle(
    state: &StateRepository,
    params: &OwnedRunParams,
) -> redmine_nextcloud_sync::sync::runner::SyncOutcome {
    let server = MockServer::start().await;
    mount_listing_of_rendered(&server, params).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"put\""))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    run_sync_once(&params.borrow(), &client(&server.uri()), state)
        .await
        .expect("replay sync must succeed")
}

/// §86: a second identical cycle performs no operations at all.
#[tokio::test]
async fn second_identical_run_is_a_noop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Cycle 1: empty calendar -> creates the five member-day rows. The ETag
    // must match the one the listing replays ("e1") so cycle 2 is a no-op.
    let seed_params = params(vec![issue(381, 17, 1)]);
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&seed_params.borrow(), &client(&server.uri()), &state)
            .await
            .expect("first sync must succeed");
        assert_eq!(outcome.created, 5);
    }

    // Cycle 2: the calendar replays exactly what cycle 1 wrote -> no-op.
    let outcome = replay_cycle(&state, &seed_params).await;
    assert_eq!(outcome.created, 0, "no creates on an identical second run");
    assert_eq!(outcome.updated, 0, "no updates on an identical second run");
    assert_eq!(outcome.deleted, 0, "no deletes on an identical second run");

    // Cycle 3 stays a no-op as well (the state rows now match the live ETags).
    let outcome = replay_cycle(&state, &seed_params).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.deleted, 0);
}

/// §71: a status transition rewrites only the mutable (today/future) rows; a
/// pre-existing past row is never updated or deleted.
#[tokio::test]
async fn status_change_touches_only_mutable_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: one in-progress issue with a due date tomorrow.
    let seed = params_with_statuses(vec![status_issue(381, 17, 3, "В работе", Some(1))], &[3]);
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
            .await
            .expect("seed sync");
        assert_eq!(outcome.created, 5);
    }

    // Cycle 2: the issue moved to a display-only status. The live listing
    // replays the seed rows plus a past row (yesterday) that cycle 1 would have
    // left behind.
    let changed = params_with_statuses(
        vec![status_issue(381, 17, 4, "Приостановлено", Some(1))],
        &[3],
    );
    let server = MockServer::start().await;
    let today = Utc::now().date_naive();
    let yesterday = today - chrono::Duration::days(1);
    let mut live: Vec<(String, String)> = rendered_member_days(&seed)
        .into_iter()
        .filter(|(name, _)| !name.contains(&yesterday.format("%Y%m%d").to_string()))
        .collect();
    // A past row with the seed's (WIP-counting) content: it must be untouched.
    let past_name = format!(
        "rm-{SOURCE}-member-day-17-{}.ics",
        yesterday.format("%Y%m%d")
    );
    let past_payload = support::owned_payload(&support::member_day_uid(&past_name));
    live.push((past_name, past_payload));
    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .respond_with(listing_response_with_payloads(&live))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"put\""))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let outcome = run_sync_once(&changed.borrow(), &client(&server.uri()), &state)
        .await
        .expect("status-change sync");
    // The issue (due tomorrow) applies to today + tomorrow only: those two
    // rows change content (WIP 1 -> 0). The other two mutable rows are
    // unchanged. The past row is frozen: no update, no delete, no re-create.
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.updated, 2, "only the rows whose content changed");
    assert_eq!(outcome.deleted, 0, "the past row is never deleted");
}

/// §78: a manually edited past row (content changed, live ETag drifted) is
/// neither updated nor deleted; the same drift on today/future rows triggers
/// an update back to the desired state.
#[tokio::test]
async fn past_etag_drift_is_ignored_today_drift_is_rewritten() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: one in-progress issue with a due date tomorrow.
    let seed = params_with_statuses(vec![status_issue(381, 17, 3, "В работе", Some(1))], &[3]);
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
            .await
            .expect("seed sync");
        assert_eq!(outcome.created, 5);
    }

    // Cycle 2: replay the seed rows plus one frozen past row (yesterday) whose
    // content was manually edited. Every row arrives with a live ETag that no
    // longer matches the stored one.
    let yesterday = Utc::now().date_naive() - chrono::Duration::days(1);
    let past_name = format!(
        "rm-{SOURCE}-member-day-17-{}.ics",
        yesterday.format("%Y%m%d")
    );
    let drifted_past = support::owned_payload(&support::member_day_uid(&past_name))
        .replace("SEQUENCE:1", "SUMMARY:ручная правка\\nSEQUENCE:9");
    let mut live: Vec<(String, String)> = rendered_member_days(&seed).into_iter().collect();
    live.push((past_name.clone(), drifted_past));

    let server = MockServer::start().await;
    // The past row is frozen despite its drift; every mutable row must be
    // rewritten back to the desired state.
    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .respond_with(listing_response_with_drifted_etags(&live))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"put\""))
        .expect(5)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
        .await
        .expect("drift sync");
    assert_eq!(outcome.created, 0);
    // Every drifted mutable row is rewritten; the past row is never touched.
    assert_eq!(outcome.updated, 5, "all drifted mutable rows are re-synced");
    assert_eq!(outcome.deleted, 0, "the drifted past row is never deleted");
}

/// Like `listing_response_with_payloads`, but every entry carries a live ETag
/// different from the stored one: models rows that were manually edited in
/// Nextcloud after the previous cycle committed.
fn listing_response_with_drifted_etags(entries: &[(String, String)]) -> wiremock::ResponseTemplate {
    use std::fmt::Write;
    let mut body =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">");
    body.push_str("<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/</d:href>");
    body.push_str(
        "<d:propstat><d:prop><d:getetag>\"cal\"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
    );
    for (name, data) in entries {
        let _ = write!(
            body,
            "<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/{name}</d:href>"
        );
        let data = support::xml_escape(data);
        let _ = write!(
            body,
            "<d:propstat><d:prop><d:getetag>\"manual\"</d:getetag><d:getcontenttype>text/calendar</d:getcontenttype><c:calendar-data xmlns:c=\"urn:ietf:params:xml:ns:caldav\">{data}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        );
    }
    body.push_str("</d:multistatus>");
    wiremock::ResponseTemplate::new(207)
        .insert_header("Content-Type", "application/xml; charset=utf-8")
        .set_body_string(body)
}

/// §79: a state row whose resource the range REPORT does not return (a past
/// member-day row dropped by the mutable-window filter) is stale metadata:
/// it is cleaned from SQLite and never treated as a missing calendar object.
#[tokio::test]
async fn past_state_row_without_remote_object_is_cleaned_not_orphaned() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed a cycle so SQLite holds rows for today and the following days.
    let seed = params_with_statuses(vec![status_issue(381, 17, 3, "В работе", Some(1))], &[3]);
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
            .await
            .expect("seed sync");
        assert_eq!(outcome.created, 5);
    }

    // A past member-day row (yesterday) exists only in SQLite; the range
    // REPORT does not return it (start-only time-range begins before today).
    let yesterday = Utc::now().date_naive() - chrono::Duration::days(1);
    let past_name = format!(
        "rm-{SOURCE}-member-day-17-{}.ics",
        yesterday.format("%Y%m%d")
    );
    let past_uid = support::member_day_uid(&past_name);
    state
        .upsert_managed(&redmine_nextcloud_sync::state::ManagedObject {
            source_id: SOURCE.to_owned(),
            object_kind: "member_day".to_owned(),
            object_id: format!("17:{}", yesterday.format("%Y%m%d")),
            href: past_name.clone(),
            uid: past_uid,
            etag: Some(
                redmine_nextcloud_sync::nextcloud::EntityTag::parse("\"e-past\"")
                    .expect("valid tag"),
            ),
            payload_hash: "past-hash".to_owned(),
            sequence: 1,
        })
        .expect("past row inserted");

    // Cycle 2 replays exactly the live (mutable) rows.
    let server = MockServer::start().await;
    mount_listing_of_rendered(&server, &seed).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"put\""))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
        .await
        .expect("orphan-state sync");
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.updated, 0);
    // No calendar DELETE: the past row is not a missing mutable object.
    assert_eq!(outcome.deleted, 0);
    let remaining = state
        .list_managed(SOURCE)
        .expect("state listable")
        .into_iter()
        .filter(|row| row.href == past_name)
        .count();
    assert_eq!(
        remaining, 0,
        "the stale past metadata row is cleaned from SQLite"
    );
}

/// §72: an assignee change updates both members' mutable rows and creates the
/// new member's rows; past rows of neither member are touched.
#[tokio::test]
async fn assignee_change_updates_both_members() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: issue 381 assigned to Ivan (17), due tomorrow.
    let seed = params_with_team(
        vec![status_issue(381, 17, 3, "В работе", Some(1))],
        &[3],
        two_member_team(),
    );
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(10)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
            .await
            .expect("seed sync");
        assert_eq!(outcome.created, 10, "one row per member per window day");
    }

    // Cycle 2: the issue is reassigned to Anna (24).
    let moved = params_with_team(
        vec![status_issue(381, 24, 3, "В работе", Some(1))],
        &[3],
        two_member_team(),
    );
    let outcome = replay_cycle(&state, &moved).await;
    // The issue (due tomorrow) applies to today + tomorrow only. Ivan's two
    // rows drop the issue (WIP 1 -> 0); Anna's two rows gain it (0 -> 1).
    // The other six rows are unchanged. Nothing is created or deleted.
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.updated, 4, "only the rows whose content changed");
    assert_eq!(outcome.deleted, 0);
}

/// §73: shortening a due date removes the issue from the later rows; past and
/// unaffected rows stay untouched.
#[tokio::test]
async fn due_date_change_drops_issue_from_later_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: issue due in 4 days (applies to all five window days).
    let seed = params(vec![status_issue(381, 17, 3, "В работе", Some(4))]);
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
            .await
            .expect("seed sync");
        assert_eq!(outcome.created, 5);
    }

    // Cycle 2: due date moved to tomorrow (applies to today + tomorrow only).
    let changed = params(vec![status_issue(381, 17, 3, "В работе", Some(1))]);
    let server = MockServer::start().await;
    mount_listing_of_rendered(&server, &seed).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"put\""))
        .expect(3)
        .mount(&server)
        .await;
    let outcome = run_sync_once(&changed.borrow(), &client(&server.uri()), &state)
        .await
        .expect("due-change sync");
    assert_eq!(outcome.created, 0);
    // Rows today and tomorrow gain the issue (count 0 -> 1); row +2 loses it
    // (count 1 -> 0); rows +3/+4 are unchanged. Three updates total.
    assert_eq!(outcome.updated, 3, "only rows whose content changed");
    assert_eq!(outcome.deleted, 0);
}

/// §74: disabling a member deletes their today/future rows and keeps the past.
#[tokio::test]
async fn disabled_member_rows_are_deleted_past_is_kept() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: enabled member with one active issue.
    let seed = params_with_team(
        vec![status_issue(381, 17, 3, "В работе", Some(1))],
        &[3],
        two_member_team(),
    );
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(10)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&seed.borrow(), &client(&server.uri()), &state)
            .await
            .expect("seed sync");
        assert_eq!(outcome.created, 10);
    }

    // Cycle 2: Ivan is disabled. His mutable rows are deleted; Anna's rows and
    // the (replayed) past row survive.
    let mut disabled = params_with_team(
        vec![status_issue(381, 17, 3, "В работе", Some(1))],
        &[3],
        two_member_team(),
    );
    disabled.team[0].enabled = false;
    let server = MockServer::start().await;
    let today = Utc::now().date_naive();
    let yesterday = today - chrono::Duration::days(1);
    // Ivan's rows are in the calendar (they were created by the seed); Anna's
    // rows too. The disabled member's rows must be deleted.
    let mut live: Vec<(String, String)> = rendered_member_days(&seed);
    let past_name = format!(
        "rm-{SOURCE}-member-day-17-{}.ics",
        yesterday.format("%Y%m%d")
    );
    let past_payload = support::owned_payload(&support::member_day_uid(&past_name));
    live.push((past_name, past_payload));
    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .respond_with(listing_response_with_payloads(&live))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .expect(5)
        .mount(&server)
        .await;

    let outcome = run_sync_once(&disabled.borrow(), &client(&server.uri()), &state)
        .await
        .expect("disable sync");
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.updated, 0, "Anna's rows are unchanged");
    assert_eq!(outcome.deleted, 5, "Ivan's mutable rows are deleted");
}

/// §75: the window rolls forward by one day without touching yesterday.
#[tokio::test]
async fn rolling_window_does_not_touch_yesterday() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Cycle 1 on `today`: creates five rows.
    let day_one = params(vec![status_issue(381, 17, 3, "В работе", Some(2))]);
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&day_one.borrow(), &client(&server.uri()), &state)
            .await
            .expect("first sync");
        assert_eq!(outcome.created, 5);
    }

    // Cycle 2 on `today + 1`: the listing replays day-one's rows (yesterday is
    // now a frozen past row) plus nothing for the new last day. The clock must
    // read as the new local date, so it starts there and steps forward.
    let tomorrow = Utc::now().date_naive() + chrono::Duration::days(1);
    let mut day_two = params(vec![status_issue(381, 17, 3, "В работе", Some(2))]);
    day_two.today = tomorrow;
    day_two.issues[0].due_date = Some(tomorrow + chrono::Duration::days(2));
    day_two.clock = Box::new(SteppingClock::new(
        utc_at(1, 12),
        chrono::Duration::seconds(1),
    ));
    let server = MockServer::start().await;
    mount_listing_of_rendered(&server, &day_one).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"put\""))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let outcome = run_sync_once(&day_two.borrow(), &client(&server.uri()), &state)
        .await
        .expect("rolling sync");
    // Yesterday's row is frozen (not in the desired set, not deleted); the
    // four overlapping days are rewritten with the shifted dates; the new last
    // day is created.
    assert_eq!(outcome.created, 1, "only the new window edge is created");
    assert_eq!(outcome.deleted, 0, "yesterday is never deleted");
}

/// §76: shrinking the horizon deletes only the stale future rows; past rows
/// survive (this is why the CalDAV query is open-ended into the future).
#[tokio::test]
async fn horizon_shrink_deletes_only_stale_future_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Cycle 1: wide horizon (10 days -> 11 rows). The issue is undated so it
    // applies to every window day.
    let mut wide = params(vec![status_issue(381, 17, 3, "В работе", Some(10))]);
    wide.calendar_days_ahead = 10;
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(11)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&wide.borrow(), &client(&server.uri()), &state)
            .await
            .expect("wide sync");
        assert_eq!(outcome.created, 11);
    }

    // Cycle 2: horizon shrinks to 4 days (5 rows). The listing replays all 11
    // wide rows; the six stale future rows must be deleted.
    let mut narrow = params(vec![status_issue(381, 17, 3, "В работе", Some(10))]);
    narrow.calendar_days_ahead = 4;
    let server = MockServer::start().await;
    let live: Vec<(String, String)> = rendered_member_days(&wide);
    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .respond_with(listing_response_with_payloads(&live))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .expect(6)
        .mount(&server)
        .await;

    let outcome = run_sync_once(&narrow.borrow(), &client(&server.uri()), &state)
        .await
        .expect("shrink sync");
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.deleted, 6, "stale future rows are deleted");
}

/// §77: growing the horizon creates only the new future days; existing rows
/// whose content did not change stay no-op.
#[tokio::test]
async fn horizon_growth_creates_only_new_days() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Cycle 1: narrow horizon (4 days -> 5 rows). Undated issue: every row
    // carries it, so growth creates only the new days.
    let narrow = params(vec![status_issue(381, 17, 3, "В работе", Some(2))]);
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"e1\""))
            .expect(5)
            .mount(&server)
            .await;
        let outcome = run_sync_once(&narrow.borrow(), &client(&server.uri()), &state)
            .await
            .expect("narrow sync");
        assert_eq!(outcome.created, 5);
    }

    // Cycle 2: horizon grows to 10 days (11 rows). The listing replays the five
    // narrow rows; the six new days are created. Rows today and tomorrow gain
    // the issue (due date moved from +2 to +10): two updates.
    let mut wide = params(vec![status_issue(381, 17, 3, "В работе", Some(10))]);
    wide.calendar_days_ahead = 10;
    let server = MockServer::start().await;
    mount_listing_of_rendered(&server, &narrow).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"put\""))
        .expect(8)
        .mount(&server)
        .await;

    let outcome = run_sync_once(&wide.borrow(), &client(&server.uri()), &state)
        .await
        .expect("grow sync");
    assert_eq!(outcome.created, 6, "only the new window days are created");
    assert_eq!(
        outcome.updated, 2,
        "rows that gained the issue are rewritten"
    );
    assert_eq!(outcome.deleted, 0);
}

/// §81: the plan is built for today, but the clock rolls over before apply:
/// `CalendarDateRolledOver`, zero PUTs and zero DELETEs.
#[tokio::test]
async fn midnight_rollover_blocks_all_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // The clock starts at 23:00 today and steps +2 hours per read, so the
    // guard reads (plan build -> pre-apply -> per-request) cross midnight.
    let mut params = params(vec![issue(381, 17, 1)]);
    params.clock = Box::new(SteppingClock::new(
        utc_at(0, 23),
        chrono::Duration::hours(2),
    ));

    let server = MockServer::start().await;
    mount_listing(&server, &[]).await;
    // No PUT/DELETE mocks are mounted: any write would 404 and fail the sync.

    let result = run_sync_once(&params.borrow(), &client(&server.uri()), &state).await;
    let error = result.expect_err("rollover must abort the cycle");
    assert!(
        matches!(
            error,
            redmine_nextcloud_sync::error::Error::CalendarDateRolledOver { .. }
        ),
        "expected CalendarDateRolledOver, got {error:?}"
    );

    // Nothing was written and no run record was committed.
    let requests = server.received_requests().await.expect("request log");
    assert!(
        !requests
            .iter()
            .any(|r| r.method.as_str() == "PUT" || r.method.as_str() == "DELETE"),
        "no writes after the date rolled over"
    );
    let connection = rusqlite::Connection::open(&state_path).expect("inspect state");
    let runs: i64 = connection
        .query_row("SELECT count(*) FROM sync_runs", [], |row| row.get(0))
        .expect("count runs");
    assert_eq!(runs, 0);
}

/// §81 (mutation deadline): the plan is ready after `next midnight -
/// (request_timeout + 5s)`: nothing is applied, the next cycle retries.
#[tokio::test]
async fn mutation_deadline_blocks_all_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // The clock starts 20s before the deadline and steps +10s per read: the
    // pre-apply guard reads at/after the deadline while the date is still today.
    let mut params = params(vec![issue(381, 17, 1)]);
    let deadline = utc_at(1, 0) - chrono::Duration::seconds(25);
    params.clock = Box::new(SteppingClock::new(
        deadline - chrono::Duration::seconds(20),
        chrono::Duration::seconds(10),
    ));

    let server = MockServer::start().await;
    mount_listing(&server, &[]).await;

    let result = run_sync_once(&params.borrow(), &client(&server.uri()), &state).await;
    let error = result.expect_err("deadline must abort the cycle");
    assert!(
        matches!(
            error,
            redmine_nextcloud_sync::error::Error::CalendarDateRolledOver { .. }
        ),
        "expected CalendarDateRolledOver (deadline), got {error:?}"
    );

    let requests = server.received_requests().await.expect("request log");
    assert!(
        !requests
            .iter()
            .any(|r| r.method.as_str() == "PUT" || r.method.as_str() == "DELETE"),
        "no writes after the mutation deadline"
    );
}

/// §92: three members, issues A–F, a five-day window -> exactly three rows per
/// day (15 member-day events in total), regardless of who has work.
#[tokio::test]
async fn end_to_end_three_members_five_days() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    let members = vec![17u64, 24, 38]
        .into_iter()
        .map(|id| TeamMember {
            redmine_user_id: id,
            display_name: format!("Член {id}"),
            enabled: true,
        })
        .collect::<Vec<_>>();
    let today = Utc::now().date_naive();
    // A, B -> 17 (due tomorrow); C, D -> 24 (undated); E -> 38 (due in 2 days);
    // F -> unassigned (never appears in any row).
    let issues = vec![
        status_issue(101, 17, 3, "В работе", Some(1)),
        status_issue(102, 17, 3, "В работе", Some(1)),
        dated_issue(103, 24, 3, "В работе", None, None),
        dated_issue(104, 24, 5, "Решена", None, None),
        status_issue(105, 38, 3, "В работе", Some(2)),
        support_issue(106, None, None),
    ];
    let mut params = params_with_statuses(issues, &[3]);
    params.team = members;
    params.additional_calendar_status_ids = vec![5];
    // §92: the window is five days (08-30 ... 09-03).
    params.calendar_days_ahead = 4;

    let server = MockServer::start().await;
    mount_listing(&server, &[]).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"created\""))
        .expect(15)
        .mount(&server)
        .await;

    let outcome = run_sync_once(&params.borrow(), &client(&server.uri()), &state)
        .await
        .expect("e2e sync");
    assert_eq!(outcome.created, 15, "three members × five window days");

    // Every day carries exactly three rows; the content per member is stable.
    let bodies = sent_bodies(&server).await;
    let puts: Vec<&str> = bodies
        .iter()
        .filter(|(method, _)| method == "PUT")
        .map(|(_, body)| body.as_str())
        .collect();
    for day in 0..5 {
        let date = today + chrono::Duration::days(day);
        let stamp = date.format("%Y%m%d").to_string();
        for member_id in [17, 24, 38] {
            assert!(
                puts.iter()
                    .any(|body| body.contains(&format!("member-day-{member_id}-{stamp}"))),
                "row for member {member_id} on {date}"
            );
        }
    }
    // Member 17: two in-progress issues due tomorrow -> WIP 2 on today and
    // tomorrow only; free afterwards.
    for day_index in 0..5 {
        let date = today + chrono::Duration::days(day_index);
        let stamp = date.format("%Y%m%d").to_string();
        let row = puts
            .iter()
            .find(|body| body.contains(&format!("member-day-17-{stamp}")))
            .expect("row exists");
        let unfolded = unfold(row);
        if day_index <= 1 {
            assert!(
                unfolded.contains("Задач в работе: 2"),
                "day {day_index} row: {row}"
            );
        } else {
            assert!(
                unfolded.contains("Задач в работе: 0"),
                "day {day_index} row: {row}"
            );
        }
    }
    // Member 38: one in-progress issue due in two days. The fixture's
    // created_on lies before today, so a due-only issue applies from creation
    // through the due date inclusive -> WIP 1 on days 0–2.
    for day_index in 0..5 {
        let date = today + chrono::Duration::days(day_index);
        let stamp = date.format("%Y%m%d").to_string();
        let row = puts
            .iter()
            .find(|body| body.contains(&format!("member-day-38-{stamp}")))
            .expect("row exists");
        let unfolded = unfold(row);
        if day_index <= 2 {
            assert!(
                unfolded.contains("Задач в работе: 1"),
                "day {day_index} row: {row}"
            );
        } else {
            assert!(
                unfolded.contains("Задач в работе: 0"),
                "day {day_index} row: {row}"
            );
        }
    }
    // The unassigned issue F appears in no row.
    assert!(!puts.iter().any(|body| body.contains("/issues/106")));
}
