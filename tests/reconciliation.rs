// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! End-to-end reconciliation tests: real CalDAV client (wiremock) + real SQLite,
//! driving a full `run_sync_once` cycle and asserting idempotency and safety.
//!
//! Each sync run gets its own mock server so request expectations are unambiguous.

use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use redmine_nextcloud_sync::{
    calendar::ColorPalette,
    config::{NextcloudConfig, ServiceConfig},
    domain::{Issue, Reference, TeamMember},
    nextcloud::caldav::CalDavClient,
    state::StateRepository,
    sync::runner::{OwnedRunParams, run_sync_once},
};
use url::Url;
use wiremock::matchers::{body_string_contains, header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SOURCE: &str = "alt-orchestra";

fn service_config() -> ServiceConfig {
    ServiceConfig {
        source_id: SOURCE.to_owned(),
        timezone: chrono_tz::Tz::Europe__Moscow,
        poll_interval_seconds: 120,
        request_timeout_seconds: 20,
        max_parallel_requests: 4,
        state_path: std::path::PathBuf::from("/tmp/state.sqlite3"),
        listen_address: "127.0.0.1:9187".to_owned(),
        dry_run: false,
        development_allow_http: true,
        ca_file: None,
    }
}

fn client(server_url: &str) -> CalDavClient {
    let nc = NextcloudConfig {
        calendar_url: Url::parse(&format!(
            "{server_url}/remote.php/dav/calendars/redmine-sync/team/"
        ))
        .expect("valid URL"),
        username: "redmine-sync".to_owned(),
        app_password_env: "NEXTCLOUD_APP_PASSWORD".to_owned(),
    };
    CalDavClient::new(&nc, &service_config(), "pw", Duration::from_secs(10), None)
        .expect("client must build")
}

fn colors() -> ColorPalette {
    ColorPalette {
        free: "#607D8B".into(),
        low: "#43A047".into(),
        normal: "#F9A825".into(),
        high: "#E53935".into(),
        overdue: "#000000".into(),
    }
}

fn issue(id: u64, assignee: u64, due_day: u32) -> Issue {
    Issue {
        id,
        project: Reference {
            id: 12,
            name: "P".into(),
        },
        status: Reference {
            id: 3,
            name: "В работе".into(),
        },
        assigned_to: Some(Reference {
            id: assignee,
            name: "A".into(),
        }),
        start_date: None,
        due_date: Some(NaiveDate::from_ymd_opt(2026, 7, due_day).expect("date")),
        updated_on: Utc
            .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
            .single()
            .expect("ts"),
    }
}

fn team() -> Vec<TeamMember> {
    vec![TeamMember {
        redmine_user_id: 17,
        display_name: "Иван Иванов".into(),
        enabled: true,
    }]
}

fn params(issues: Vec<Issue>) -> OwnedRunParams {
    OwnedRunParams {
        source_id: SOURCE.to_owned(),
        redmine_base_url: "https://redmine.example.test".to_owned(),
        issues,
        team: team(),
        in_progress_status_ids: vec![3],
        today: NaiveDate::from_ymd_opt(2026, 7, 25).expect("date"),
        colors: colors(),
        dry_run: false,
        dtstamp: Utc
            .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
            .single()
            .expect("ts"),
    }
}

/// A PROPFIND Depth-1 listing of the given resource names (with ETags).
fn listing_response(names: &[&str]) -> ResponseTemplate {
    let mut body =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">");
    body.push_str("<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/</d:href>");
    body.push_str(
        "<d:propstat><d:prop><d:getetag>\"cal\"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
    );
    for name in names {
        use std::fmt::Write;
        let _ = write!(
            body,
            "<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/{name}</d:href>"
        );
        body.push_str(
            "<d:propstat><d:prop><d:getetag>\"e1\"</d:getetag><d:getcontenttype>text/calendar</d:getcontenttype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        );
    }
    body.push_str("</d:multistatus>");
    ResponseTemplate::new(207)
        .insert_header("Content-Type", "application/xml; charset=utf-8")
        .set_body_string(body)
}

async fn mount_listing(server: &MockServer, names: &[&str]) {
    Mock::given(method("PROPFIND"))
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
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"created\""))
            .expect(2) // task + summary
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

    // --- Second run: calendar has both objects, content unchanged -> no-op. ---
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

        let outcome = run_sync_once(&params(issues).borrow(), &client(&server.uri()), &state)
            .await
            .expect("second sync must succeed");
        assert_eq!(outcome.created, 0, "no creates on second run");
        assert_eq!(outcome.updated, 0, "no updates when content unchanged");
        assert_eq!(outcome.deleted, 0, "no deletes when content unchanged");
    }

    // The task was manually removed from Nextcloud while SQLite still has it.
    // The next complete snapshot must recreate it.
    {
        let server = MockServer::start().await;
        mount_listing(&server, &["rm-alt-orchestra-summary-17.ics"]).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"restored\""))
            .expect(1)
            .mount(&server)
            .await;

        let outcome = run_sync_once(
            &params(vec![issue(381, 17, 24)]).borrow(),
            &client(&server.uri()),
            &state,
        )
        .await
        .expect("missing task must be restored");
        assert_eq!(outcome.created, 1);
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
            .and(body_string_contains("SEQUENCE:1\r\n"))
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
async fn dry_run_does_not_write_sync_journal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_path = dir.path().join("state.sqlite3");
    let state = StateRepository::open(&state_path).expect("state must open");
    let server = MockServer::start().await;
    mount_listing(&server, &[]).await;
    let mut dry_run = params(vec![issue(381, 17, 24)]);
    dry_run.dry_run = true;

    let outcome = run_sync_once(&dry_run.borrow(), &client(&server.uri()), &state)
        .await
        .expect("dry run");
    assert_eq!(outcome.created, 2);

    let connection = rusqlite::Connection::open(&state_path).expect("inspect state");
    let runs: i64 = connection
        .query_row("SELECT count(*) FROM sync_runs", [], |row| row.get(0))
        .expect("count runs");
    assert_eq!(runs, 0);
}
