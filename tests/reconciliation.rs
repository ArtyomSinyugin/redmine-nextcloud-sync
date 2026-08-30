// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! End-to-end reconciliation tests: real CalDAV client (wiremock) + real SQLite,
//! driving a full `run_sync_once` cycle and asserting idempotency and safety.
//!
//! Each sync run gets its own mock server so request expectations are unambiguous.

mod support;

use chrono::{NaiveDate, TimeZone, Utc};
use redmine_nextcloud_sync::{
    calendar::parse_identity,
    domain::Issue,
    state::StateRepository,
    sync::runner::{run_sync_dry_run, run_sync_once},
};
use wiremock::matchers::{body_string_contains, header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SOURCE: &str = "alt-orchestra";

use support::{
    OwnedRunParams, caldav_client as client, colors, issue as support_issue,
    issue_with_status as support_issue_with_status, listing_response, team,
};

fn issue(id: u64, assignee: u64, due_day: u32) -> Issue {
    support_issue(id, Some(assignee), Some(due_day))
}

/// An in-progress or display-only (status 4) issue for transition scenarios.
fn status_issue(
    id: u64,
    assignee: u64,
    status_id: u64,
    status_name: &str,
    due_day: Option<u32>,
) -> Issue {
    support_issue_with_status(id, Some(assignee), status_id, status_name, due_day)
}

fn params(issues: Vec<Issue>) -> OwnedRunParams {
    params_with_statuses(issues, &[3])
}

/// Like `params`, but with an explicit in-progress status list (transitions).
fn params_with_statuses(issues: Vec<Issue>, in_progress_status_ids: &[u64]) -> OwnedRunParams {
    OwnedRunParams {
        source_id: SOURCE.to_owned(),
        redmine_base_url: redmine_nextcloud_sync::redmine::normalize_base_url(
            &"https://redmine.example.test".parse().expect("valid URL"),
        ),
        issues,
        team: team(),
        in_progress_status_ids: in_progress_status_ids.to_vec(),
        today: NaiveDate::from_ymd_opt(2026, 7, 25).expect("date"),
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
    let issues = vec![issue(381, 17, 24)];

    // --- First run: empty calendar -> creates task + summary. ---
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .and(body_string_contains(
                "rm-alt-orchestra-issue-381@redmine-nextcloud-sync",
            ))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"task-created\""))
            .expect(1) // task
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(body_string_contains(
                "rm-alt-orchestra-summary-17@redmine-nextcloud-sync",
            ))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"summary-created\""))
            .expect(1) // summary
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(issues.clone()).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("first sync must succeed");
        assert_eq!(outcome.created, 2);
        assert_eq!(outcome.updated, 0);
        assert_eq!(outcome.deleted, 0);
    }

    // --- Second run: calendar has both objects -> the unconfirmed summary is re-adopted. ---
    {
        let server = MockServer::start().await;
        mount_listing(
            &server,
            &[
                "rm-alt-orchestra-issue-381.ics",
                "rm-alt-orchestra-summary-17.ics",
            ],
        )
        .await;
        // The REPORT body proves ownership, so re-adoption needs no GET.
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"re-adopted\""))
            .expect(2)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(issues.clone()).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("second sync must succeed");
        assert_eq!(outcome.created, 0, "no creates on second run");
        assert_eq!(outcome.updated, 2, "unconfirmed objects are re-adopted");
        assert_eq!(outcome.deleted, 0, "no deletes when content unchanged");
        let requests = server.received_requests().await.expect("request log");
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "REPORT")
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "PUT")
                .count(),
            2
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "GET")
                .count(),
            0
        );
    }

    // The task was manually removed from Nextcloud while SQLite still has it.
    // The next complete snapshot must recreate it.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &["rm-alt-orchestra-summary-17.ics"]).await;
        // The task is recreated; the summary (stored ETag no longer matches the
        // live one) is re-adopted as an update.
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"restored\""))
            .expect(2)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, 24)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("missing task must be restored");
        assert_eq!(outcome.created, 1, "the manually removed task is recreated");
        // The summary's stored ETag (from the previous run) no longer matches
        // the live one in the listing -> re-adopted as an update.
        assert_eq!(outcome.updated, 1);
    }
}

#[tokio::test]
async fn closed_issue_is_deleted_and_state_row_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: one active issue creates the task + summary.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"created\""))
            .expect(2)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, 24)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("seed sync");
        assert_eq!(outcome.created, 2);
    }

    // Now the issue is closed: no active issues. The task must be deleted; the
    // (now free) summary content changes -> one update.
    {
        let server = MockServer::start().await;
        mount_listing(
            &server,
            &[
                "rm-alt-orchestra-issue-381.ics",
                "rm-alt-orchestra-summary-17.ics",
            ],
        )
        .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1) // the task event
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(body_string_contains("SEQUENCE:2\r\n"))
            .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"updated\""))
            .expect(1) // the summary (level changed low -> free)
            .mount(&server)
            .await;

        let outcome = run_sync_once(&params(vec![]).borrow(), &client(&server.uri()), &state)
            .await
            .expect("close sync");
        assert_eq!(
            outcome.deleted, 1,
            "the closed issue's task event is deleted"
        );
        // The free summary differs from the calendar stub -> re-adopted.
        assert_eq!(outcome.updated, 1);
        let requests = server.received_requests().await.expect("request log");
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "REPORT")
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "DELETE")
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "GET")
                .count(),
            0
        );
    }

    // The task row must be gone from SQLite.
    let rows = state.list_managed(SOURCE).expect("list");
    assert!(
        !rows
            .iter()
            .any(|row| row.object_id == "381" && row.object_kind == "task"),
        "task row removed after delete"
    );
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
        .expect(1)
        .mount(&server)
        .await;
    // No DELETE mock is mounted: if the service tried to delete the foreign object,
    // wiremock would return 404 and the sync would error. Success proves safety.

    let outcome = run_sync_once(&params(vec![]).borrow(), &client(&server.uri()), &state)
        .await
        .expect("sync must not touch foreign objects");
    assert_eq!(outcome.deleted, 0);
    assert_eq!(outcome.created, 1, "only the member summary is created");
}

#[tokio::test]
async fn crash_between_put_and_state_is_recovered_by_next_cycle() {
    // Simulates a process death after successful CalDAV writes but before the
    // state transaction committed: the next full cycle must re-adopt the live
    // objects (ownership verified from calendar-data) and converge.
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // First run: creates both objects; then the process "crashes" before the
    // state transaction — emulate by truncating the managed_objects table.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &[]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"crashed\""))
            .expect(2)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, 24)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("first sync");
        assert_eq!(outcome.created, 2);
    }

    // Emulate the crash: drop all state rows (the transaction never committed).
    {
        let connection = rusqlite::Connection::open(&state_path).expect("inspect");
        connection
            .execute("DELETE FROM managed_objects", [])
            .expect("wipe state");
    }

    // Second run: the calendar still has both objects (the mock listing returns
    // them); with no SQLite rows they must be re-adopted, not deleted.
    {
        let server = MockServer::start().await;
        mount_listing(
            &server,
            &[
                "rm-alt-orchestra-issue-381.ics",
                "rm-alt-orchestra-summary-17.ics",
            ],
        )
        .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"recovered\""))
            .expect(2)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, 24)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("recovery sync");
        assert_eq!(outcome.deleted, 0, "live objects are never deleted blindly");
        assert_eq!(outcome.updated, 2, "both objects are re-adopted");

        // State is repopulated by the single batch transaction.
        let rows = state.list_managed(SOURCE).expect("list");
        assert_eq!(rows.len(), 2);
    }
}

#[tokio::test]
async fn dry_run_does_not_write_sync_journal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");
    let server = MockServer::start().await;
    mount_listing(&server, &[]).await;
    let dry_run = params(vec![issue(381, 17, 24)]);
    let state_rows = state.list_managed(SOURCE).expect("read state");
    let outcome = run_sync_dry_run(&dry_run.borrow(), &client(&server.uri()), &state_rows)
        .await
        .expect("dry run");
    assert_eq!(outcome.created, 2);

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
    let outcome = run_sync_once(
        &params_with_statuses(issues, in_progress_status_ids).borrow(),
        &client(&server.uri()),
        state,
    )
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
async fn status_transitions_reuse_the_same_resource_without_duplicates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // Seed: one in-progress issue (381) + one display-only (400, status 4).
    let seed = vec![
        issue(381, 17, 24),
        status_issue(400, 17, 4, "Приостановлено", Some(24)),
    ];
    let (outcome, puts) = sync_cycle(&state, seed, &[3], &[]).await;
    assert_eq!(outcome.created, 3, "two tasks + one summary");
    assert_eq!(puts.len(), 3);

    // --- In progress -> display-only: same resource/UID, no create/delete. ---
    let live = [
        "rm-alt-orchestra-issue-381.ics",
        "rm-alt-orchestra-issue-400.ics",
        "rm-alt-orchestra-summary-17.ics",
    ];
    let (outcome, puts) = sync_cycle(
        &state,
        vec![
            status_issue(381, 17, 4, "Приостановлено", Some(24)),
            status_issue(400, 17, 4, "Приостановлено", Some(24)),
        ],
        &[3],
        &live,
    )
    .await;
    assert_eq!(outcome.created, 0, "no creates on a status transition");
    assert_eq!(outcome.deleted, 0, "no deletes on a status transition");
    // The task itself changes; the summary may also be rewritten because its
    // tracked-issue list changed. Neither is a create or delete.
    let put = puts
        .iter()
        .find(|put| put.contains("UID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync"))
        .expect("the changed task is rewritten in place");
    assert!(put.contains("Приостановлено"), "status text switched");
    assert!(!put.contains("ПРОСРОЧЕНО"));
    assert!(!put.contains("X-REDMINE-OVERDUE"));
    let identity = parse_identity(put).expect("valid identity");
    assert_eq!(
        identity.uid,
        "rm-alt-orchestra-issue-381@redmine-nextcloud-sync"
    );

    // --- Display-only -> display-only: status text changes, WIP unchanged. ---
    let (outcome, puts) = sync_cycle(
        &state,
        vec![
            status_issue(381, 17, 5, "Решена", Some(24)),
            status_issue(400, 17, 4, "Приостановлено", Some(24)),
        ],
        &[3],
        &live,
    )
    .await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.deleted, 0);
    let put = puts
        .iter()
        .find(|put| put.contains("UID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync"))
        .expect("the changed task is rewritten in place");
    assert!(put.contains("Решена"));

    // --- Tracked -> untracked: exactly one delete after a complete snapshot. ---
    let (outcome, puts) = sync_cycle(
        &state,
        vec![status_issue(400, 17, 4, "Приостановлено", Some(24))],
        &[3],
        &live,
    )
    .await;
    assert_eq!(outcome.created, 0);
    assert!(
        !puts
            .iter()
            .any(|put| put.contains("UID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync")),
        "the untracked task is deleted, never rewritten"
    );
    assert_eq!(outcome.deleted, 1, "the untracked issue's task is deleted");
    let rows = state.list_managed(SOURCE).expect("list");
    assert!(
        !rows
            .iter()
            .any(|row| row.object_id == "381" && row.object_kind == "task"),
        "deleted task row removed from SQLite"
    );
}

#[tokio::test]
async fn additional_statuses_render_full_snapshot_and_are_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");

    // First cycle: 4 dated additional + 1 dated in-progress -> 5 task creates + 1 summary.
    let issues = vec![
        issue(381, 17, 24),
        status_issue(400, 17, 1, "Новая", Some(24)),
        status_issue(401, 17, 4, "Обратная связь", Some(24)),
        status_issue(402, 17, 5, "Решена", Some(24)),
        status_issue(403, 17, 6, "Приостановлено", Some(24)),
    ];
    let (outcome, _) = sync_cycle(&state, issues.clone(), &[3], &[]).await;
    assert_eq!(outcome.created, 6, "five task events + one summary");
    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.deleted, 0);

    // Second identical cycle: 0 create / 0 update / 0 delete.
    let live = [
        "rm-alt-orchestra-issue-381.ics",
        "rm-alt-orchestra-issue-400.ics",
        "rm-alt-orchestra-issue-401.ics",
        "rm-alt-orchestra-issue-402.ics",
        "rm-alt-orchestra-issue-403.ics",
        "rm-alt-orchestra-summary-17.ics",
    ];
    let (outcome, puts) = sync_cycle(&state, issues.clone(), &[3], &live).await;
    assert_eq!(outcome.created, 0);
    // The live calendar-data stubs do not carry SEQUENCE, so every managed
    // object is re-adopted exactly once; a real Nextcloud body (SEQUENCE:0)
    // would make this cycle fully no-op.
    assert_eq!(
        puts.len(),
        6,
        "re-adoption sends one PUT per managed object"
    );
    assert_eq!(outcome.updated, 6);
    assert_eq!(outcome.deleted, 0);

    // One issue changes status: its task is rewritten in place (no create/delete).
    let mut changed = issues;
    changed[3] = status_issue(402, 17, 6, "Приостановлено", Some(24));
    let (outcome, puts) = sync_cycle(&state, changed, &[3], &live).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.deleted, 0);
    assert!(
        puts.iter()
            .any(|put| put.contains("UID:rm-alt-orchestra-issue-402@redmine-nextcloud-sync")),
        "the changed task is rewritten in place"
    );
}
