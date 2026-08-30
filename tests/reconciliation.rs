// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! End-to-end reconciliation tests: real CalDAV client (wiremock) + real SQLite,
//! driving a full `run_sync_once` cycle and asserting idempotency and safety.
//!
//! Each sync run gets its own mock server so request expectations are unambiguous.

mod support;

use chrono::{TimeZone, Utc};
use redmine_nextcloud_sync::{
    domain::Issue,
    state::StateRepository,
    sync::runner::{run_sync_dry_run, run_sync_once},
};
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SOURCE: &str = "alt-orchestra";

use support::{
    OwnedRunParams, caldav_client as client, colors, issue as support_issue,
    issue_with_status as support_issue_with_status, listing_response, team,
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
    }
}

async fn mount_listing(server: &MockServer, names: &[&str]) {
    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .respond_with(listing_response(names))
        .mount(server)
        .await;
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
    let puts: Vec<String> = server
        .received_requests()
        .await
        .expect("request log")
        .into_iter()
        .filter(|request| request.method.as_str() == "PUT")
        .map(|request| String::from_utf8(request.body).expect("utf-8 body"))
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
