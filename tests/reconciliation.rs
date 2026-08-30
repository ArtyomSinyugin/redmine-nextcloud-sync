// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! End-to-end reconciliation tests: real CalDAV client (wiremock) + real SQLite,
//! driving a full `run_sync_once` cycle and asserting idempotency and safety.
//!
//! Each sync run gets its own mock server so request expectations are unambiguous.

mod support;

use chrono::{NaiveDate, TimeZone, Utc};
use redmine_nextcloud_sync::{
    domain::Issue,
    state::StateRepository,
    sync::runner::{run_sync_dry_run, run_sync_once},
};
use wiremock::matchers::{body_string_contains, header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SOURCE: &str = "alt-orchestra";

use support::{
    OwnedRunParams, caldav_client as client, colors, issue as support_issue, listing_response, team,
};

fn issue(id: u64, assignee: u64, due_day: u32) -> Issue {
    support_issue(id, Some(assignee), Some(due_day))
}

fn params(issues: Vec<Issue>) -> OwnedRunParams {
    OwnedRunParams {
        source_id: SOURCE.to_owned(),
        redmine_base_url: redmine_nextcloud_sync::redmine::normalize_base_url(
            &"https://redmine.example.test".parse().expect("valid URL"),
        ),
        issues,
        team: team(),
        in_progress_status_ids: vec![3],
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
