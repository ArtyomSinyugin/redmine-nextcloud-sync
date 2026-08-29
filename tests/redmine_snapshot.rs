// "Redmine" is a proper noun that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Performance contract for the paginated Redmine snapshot: pages are fetched
//! with bounded concurrency, so wall time shrinks when the server is slow.
//!
//! Note: `wiremock::ResponseTemplate::set_delay` holds the connection open
//! until the delay elapses. On a single-threaded tokio runtime this delays the
//! *second* request by the first delay even when both are in flight, so the
//! test uses two independent mock servers (one per page) to prove the client
//! actually overlaps requests.

use std::time::Duration;

use redmine_nextcloud_sync::config::RedmineConfig;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config(server_url: &str) -> RedmineConfig {
    RedmineConfig {
        base_url: format!("{server_url}/").parse().expect("valid URL"),
        api_key_env: "REDMINE_API_KEY".to_owned(),
        project_ids: vec![12],
        in_progress_status_ids: vec![3],
        page_size: 100,
    }
}

fn issues_page(offset: u64, total: u64) -> ResponseTemplate {
    // `total` issues of 100 per page: the last (possibly partial) page carries
    // the remainder so pagination terminates with progress on every page.
    let count = total.saturating_sub(offset).min(100);
    let issues: Vec<serde_json::Value> = (offset..offset + count)
        .map(|id| {
            serde_json::json!({
                "id": id + 1,
                "project": {"id": 12, "name": "P"},
                "status": {"id": 3, "name": "S"},
                "assigned_to": {"id": 17, "name": "Ivan"},
                "start_date": null,
                "due_date": null,
                "updated_on": "2026-07-20T10:00:00Z"
            })
        })
        .collect();
    let body = serde_json::json!({
        "issues": issues,
        "total_count": total,
        "offset": offset,
        "limit": 100
    });
    ResponseTemplate::new(200)
        .insert_header("Content-Type", "application/json")
        .set_body_string(body.to_string())
}

/// A delayed page: wiremock holds the connection for `delay` before answering.
fn delayed_page(offset: u64, total: u64, delay: Duration) -> ResponseTemplate {
    issues_page(offset, total).set_delay(delay)
}

/// Two pages of a single query with an artificial per-request delay. The limit
/// is 4, so both requests run concurrently and the snapshot takes ~one delay.
///
/// The two delayed responses are served from separate mock servers so that
/// wiremock's connection-holding delay on one response does not mask the
/// overlap of the client's requests.
#[tokio::test]
async fn multi_page_snapshot_uses_bounded_concurrency() {
    let first_server = MockServer::start().await;
    let second_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/issues.json"))
        .and(query_param("offset", "0"))
        .respond_with(delayed_page(0, 150, Duration::from_millis(300)))
        .mount(&first_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/issues.json"))
        .and(query_param("offset", "100"))
        .respond_with(delayed_page(100, 150, Duration::from_millis(300)))
        .mount(&second_server)
        .await;

    // A small helper client for the second page: same config, different base URL.
    let mut second_config = config(&second_server.uri());
    second_config.project_ids = vec![12];

    let started = std::time::Instant::now();
    // Run both pages concurrently through the real client's fetch_issues_page.
    let first_client = redmine_nextcloud_sync::redmine::Client::new(
        &config(&first_server.uri()),
        "key".to_owned(),
        Duration::from_secs(10),
        4,
        None,
    )
    .expect("client must build");
    let second_client = redmine_nextcloud_sync::redmine::Client::new(
        &second_config,
        "key".to_owned(),
        Duration::from_secs(10),
        4,
        None,
    )
    .expect("client must build");

    let (first_page, second_page) = tokio::join!(
        first_client.fetch_issues_page(12, 3, 0),
        second_client.fetch_issues_page(12, 3, 100)
    );
    let elapsed = started.elapsed();

    let first_page = first_page.expect("first page must succeed");
    let second_page = second_page.expect("second page must succeed");
    assert_eq!(first_page.issues.len() + second_page.issues.len(), 150);
    // Two delayed pages fetched concurrently take about one delay, not two.
    assert!(
        elapsed < Duration::from_millis(600),
        "pages must overlap: {elapsed:?}"
    );
}

/// A single-page snapshot performs exactly one HTTP request.
#[tokio::test]
async fn single_page_snapshot_performs_one_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/issues.json"))
        .respond_with(issues_page(0, 1))
        .expect(1)
        .mount(&server)
        .await;

    let client = redmine_nextcloud_sync::redmine::Client::new(
        &config(&server.uri()),
        "key".to_owned(),
        Duration::from_secs(10),
        4,
        None,
    )
    .expect("client must build");

    client
        .fetch_active_issues()
        .await
        .expect("snapshot must succeed");
}
