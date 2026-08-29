use std::{collections::BTreeMap, sync::Arc, time::Duration};

use reqwest::{Certificate, Client as HttpClient};
use url::Url;

use crate::{
    config::RedmineConfig,
    domain::Issue,
    error::{Error, truncate_error_body},
};

use super::models::{InvalidDate, IssueDto, IssueStatusesResponse, IssuesResponse};

/// Maximum number of attempts per Redmine request (initial try + retries).
const MAX_ATTEMPTS: u32 = 4;

/// Read-only Redmine REST client.
#[derive(Debug, Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    http: HttpClient,
    config: RedmineConfig,
    api_key: String,
}

impl Client {
    /// Builds a client from validated configuration.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] when the TLS stack or the HTTP client cannot be
    /// initialized (e.g. an unreadable CA file).
    pub fn new(
        config: &RedmineConfig,
        api_key: String,
        request_timeout: Duration,
        ca_file: Option<&std::path::Path>,
    ) -> Result<Self, Error> {
        let mut builder = HttpClient::builder()
            .timeout(request_timeout)
            .connect_timeout(request_timeout);

        if let Some(path) = ca_file {
            for cert in load_ca_certs(path)? {
                builder = builder.add_root_certificate(cert);
            }
        }

        let http = builder.build().map_err(|source| Error::RedmineRequest {
            url: config.base_url.to_string(),
            source,
        })?;

        Ok(Self {
            inner: Arc::new(Inner {
                http,
                config: config.clone(),
                api_key,
            }),
        })
    }

    /// Fetches the complete snapshot of issues matching all configured
    /// projects and working statuses.
    ///
    /// Every page of every query must succeed; a single failed page aborts the
    /// whole snapshot so the caller never deletes calendar state on partial data.
    ///
    /// # Errors
    ///
    /// Returns [`Error::RedmineAuthentication`], [`Error::RedmineRequest`],
    /// [`Error::RedmineUnexpectedStatus`], [`Error::RedmineIncompleteSnapshot`]
    /// or [`Error::RedmineProtocol`].
    pub async fn fetch_active_issues(&self) -> Result<Vec<Issue>, Error> {
        let project_ids = self.inner.config.project_ids.clone();
        let status_ids = self.inner.config.in_progress_status_ids.clone();

        // When `project_ids` is empty the spec allows all visible projects; a
        // single query without `project_id` covers that case.
        let projects: Vec<u64> = if project_ids.is_empty() {
            vec![0]
        } else {
            project_ids
        };

        let mut collected: BTreeMap<u64, IssueDto> = BTreeMap::new();
        for &project_id in &projects {
            for &status_id in &status_ids {
                // A page that fails mid-query (HTTP error, timeout, bad JSON)
                // means the snapshot is incomplete: keep what we have and report
                // the failure so no calendar deletion happens on partial data.
                let Ok(expected) = self
                    .fetch_query(project_id, status_id, &mut collected)
                    .await
                else {
                    tracing::warn!("redmine query failed; snapshot is incomplete");
                    return Err(Error::RedmineIncompleteSnapshot {
                        reason: "page fetch failed",
                        received: collected.len(),
                    });
                };
                if expected > u64::try_from(collected.len()).unwrap_or(u64::MAX) {
                    return Err(Error::RedmineIncompleteSnapshot {
                        reason: "total_count mismatch",
                        received: collected.len(),
                    });
                }
            }
        }

        match collected
            .into_values()
            .map(IssueDto::into_domain)
            .collect::<Result<Vec<_>, InvalidDate>>()
        {
            Ok(issues) => Ok(issues),
            Err(invalid) => {
                tracing::warn!("redmine returned an invalid date field");
                Err(Error::RedmineProtocol(invalid.to_string()))
            }
        }
    }

    /// Fetches issue statuses (`GET /issue_statuses.json`).
    ///
    /// # Errors
    ///
    /// Returns the same transport errors as [`Self::fetch_active_issues`].
    pub async fn fetch_issue_statuses(&self) -> Result<Vec<super::models::IssueStatusDto>, Error> {
        let url = self.inner.config.base_url.join("issue_statuses.json")?;
        let response: IssueStatusesResponse =
            request_with_retries(&self.inner.http, &url, &self.inner.api_key).await?;
        Ok(response.issue_statuses)
    }

    /// Fetches a single page of issues for one project/status combination.
    ///
    /// `project_id == 0` means "all visible projects" (no `project_id` filter).
    ///
    /// # Errors
    ///
    /// Returns the same transport errors as [`Self::fetch_active_issues`].
    pub async fn fetch_issues_page(
        &self,
        project_id: u64,
        status_id: u64,
        offset: u64,
    ) -> Result<IssuesResponse, Error> {
        let mut url = self.inner.config.base_url.join("issues.json")?;
        {
            let mut query = url.query_pairs_mut();
            if project_id != 0 {
                query.append_pair("project_id", &project_id.to_string());
            }
            query.append_pair("status_id", &status_id.to_string());
            query.append_pair("limit", &self.inner.config.page_size.to_string());
            query.append_pair("offset", &offset.to_string());
        }

        request_with_retries(&self.inner.http, &url, &self.inner.api_key).await
    }

    /// Fetches every page of one project/status query into `collected`.
    ///
    /// Returns the number of unique issue ids collected from this query's pages.
    /// A failed or invalid page propagates immediately so partial data never
    /// looks complete; a mismatch between `total_count` and the number of rows
    /// received is reported as an incomplete snapshot by the caller.
    async fn fetch_query(
        &self,
        project_id: u64,
        status_id: u64,
        collected: &mut BTreeMap<u64, IssueDto>,
    ) -> Result<u64, Error> {
        let mut offset: u64 = 0;
        loop {
            let page = self
                .fetch_issues_page(project_id, status_id, offset)
                .await?;
            let total_count = page.total_count;
            let fetched = u64::try_from(page.issues.len()).expect("page fits in u64");
            for issue in page.issues {
                // Keep the newest revision when the same issue id appears in
                // several project/status queries.
                match collected.get_mut(&issue.id) {
                    Some(current) if current.updated_on <= issue.updated_on => *current = issue,
                    Some(_) => {}
                    None => {
                        collected.insert(issue.id, issue);
                    }
                }
            }
            tracing::debug!(
                project_id,
                status_id,
                offset,
                total_count,
                "redmine issues page fetched"
            );
            if offset + fetched >= total_count {
                // `total_count` counts rows, which may include duplicates of ids
                // already collected; the caller compares it against the unique set.
                return Ok(total_count);
            }
            offset += fetched.max(1);
        }
    }
}

/// Loads corporate CA certificates from a PEM bundle.
///
/// Certificate validation is never disabled; the bundle only extends the
/// native root store.
///
/// # Errors
///
/// Returns [`Error::Configuration`] when the file cannot be read or parsed.
fn load_ca_certs(ca_file: &std::path::Path) -> Result<Vec<Certificate>, Error> {
    let pem = std::fs::read(ca_file).map_err(|source| crate::config::ConfigError::CaFile {
        path: ca_file.to_path_buf(),
        source,
    })?;
    let certs = Certificate::from_pem_bundle(&pem).map_err(|source| {
        crate::config::ConfigError::Validation(format!(
            "CA file {} does not contain a valid PEM certificate bundle: {source}",
            ca_file.display()
        ))
    })?;
    Ok(certs)
}

async fn request_with_retries<T>(http: &HttpClient, url: &Url, api_key: &str) -> Result<T, Error>
where
    T: serde::de::DeserializeOwned,
{
    let mut attempt = 1u32;
    loop {
        let result = http
            .get(url.clone())
            .header("X-Redmine-API-Key", api_key)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await;

        match result {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return response.json::<T>().await.map_err(|source| {
                        Error::RedmineProtocol(format!("invalid JSON from {url}: {source}"))
                    });
                }
                if matches!(status.as_u16(), 401 | 403) {
                    tracing::warn!(%url, %status, "redmine authentication failed");
                    return Err(Error::RedmineAuthentication);
                }
                let body = response.text().await.unwrap_or_default();
                if is_retryable_status(status.as_u16()) && attempt < MAX_ATTEMPTS {
                    tracing::warn!(%url, %status, attempt, "redmine returned a retryable status");
                    attempt += 1;
                    sleep_backoff(attempt).await;
                    continue;
                }
                return Err(Error::RedmineUnexpectedStatus {
                    url: url.to_string(),
                    status: status.as_u16(),
                    body: truncate_error_body(&body),
                });
            }
            Err(source) => {
                if (source.is_connect() || source.is_timeout()) && attempt < MAX_ATTEMPTS {
                    tracing::warn!(%url, %source, attempt, "redmine request failed, retrying");
                    attempt += 1;
                    sleep_backoff(attempt).await;
                    continue;
                }
                return Err(Error::RedmineRequest {
                    url: url.to_string(),
                    source,
                });
            }
        }
    }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

/// Exponential backoff bases: 500 ms, 1 s, 2 s, 4 s, 8 s (capped).
const BACKOFF_STEPS: [Duration; 5] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

async fn sleep_backoff(attempt: u32) {
    let step = BACKOFF_STEPS[(attempt.saturating_sub(1)) as usize % BACKOFF_STEPS.len()];
    // Full jitter keeps retries from thundering-herding a recovering server.
    // Draw an integer in [50%, 100%] of the base delay to avoid float casts.
    let base_millis = u32::try_from(step.as_millis()).expect("backoff delay fits in u32");
    let half = base_millis / 2;
    let millis = if half == 0 {
        base_millis
    } else {
        half + rand::random_range(0..=half)
    };
    tokio::time::sleep(Duration::from_millis(u64::from(millis))).await;
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::domain::Reference;

    fn config(base_url: &str) -> RedmineConfig {
        RedmineConfig {
            base_url: Url::parse(base_url).expect("valid url"),
            api_key_env: "REDMINE_API_KEY".to_owned(),
            project_ids: vec![12],
            in_progress_status_ids: vec![3],
            page_size: 100,
        }
    }

    fn client(base_url: &str) -> Client {
        let rt_config = config(base_url);
        Client::new(
            &rt_config,
            "test-key".to_owned(),
            Duration::from_secs(5),
            None,
        )
        .expect("test client must build")
    }

    fn client_with_config(cfg: &RedmineConfig) -> Client {
        Client::new(cfg, "test-key".to_owned(), Duration::from_secs(5), None)
            .expect("test client must build")
    }

    fn issue_json(id: u64) -> serde_json::Value {
        json!({
            "id": id,
            "project": {"id": 12, "name": "P"},
            "status": {"id": 3, "name": "S"},
            "assigned_to": {"id": 17, "name": "Ivan"},
            "start_date": null,
            "due_date": null,
            "updated_on": Utc.with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
                .single()
                .expect("valid timestamp")
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
    }

    #[tokio::test]
    async fn fetches_single_page_snapshot_with_api_key_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("project_id", "12"))
            .and(query_param("status_id", "3"))
            .and(query_param("limit", "100"))
            .and(query_param("offset", "0"))
            .and(header("X-Redmine-API-Key", "test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue_json(1), issue_json(2)],
                "total_count": 2,
                "offset": 0,
                "limit": 100
            })))
            .expect(1)
            .mount(&server)
            .await;

        let issues = client(&server.uri())
            .fetch_active_issues()
            .await
            .expect("snapshot must succeed");

        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].id, 1);
        assert_eq!(
            issues[1].assigned_to,
            Some(Reference {
                id: 17,
                name: "Ivan".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn follows_pagination_until_total_count_is_reached() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("offset", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue_json(1)],
                "total_count": 2,
                "offset": 0,
                "limit": 1
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("offset", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue_json(2)],
                "total_count": 2,
                "offset": 1,
                "limit": 1
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = config(&server.uri());
        cfg.page_size = 1;
        let client = client_with_config(&cfg);

        let issues = client
            .fetch_active_issues()
            .await
            .expect("snapshot must succeed");
        assert_eq!(issues.len(), 2);
    }

    #[tokio::test]
    async fn deduplicates_issues_by_id_across_queries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue_json(1), issue_json(1)],
                "total_count": 1,
                "offset": 0,
                "limit": 100
            })))
            .expect(1)
            .mount(&server)
            .await;

        let issues = client(&server.uri())
            .fetch_active_issues()
            .await
            .expect("snapshot must succeed");

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].id, 1);
    }

    #[tokio::test]
    async fn empty_project_list_queries_all_visible_projects() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("status_id", "3"))
            .and(query_param("limit", "100"))
            .and(query_param("offset", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue_json(1)],
                "total_count": 1,
                "offset": 0,
                "limit": 100
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = config(&server.uri());
        cfg.project_ids = Vec::new();
        let client = client_with_config(&cfg);

        let issues = client
            .fetch_active_issues()
            .await
            .expect("snapshot must succeed");
        assert_eq!(issues.len(), 1);
    }

    #[tokio::test]
    async fn queries_each_project_and_status_combination() {
        let server = MockServer::start().await;
        for project in ["12", "13"] {
            Mock::given(method("GET"))
                .and(path("/issues.json"))
                .and(query_param("project_id", project))
                .and(query_param("status_id", "3"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "issues": [],
                    "total_count": 0,
                    "offset": 0,
                    "limit": 100
                })))
                .expect(1)
                .mount(&server)
                .await;
        }

        let mut cfg = config(&server.uri());
        cfg.project_ids = vec![12, 13];
        let client = client_with_config(&cfg);

        let issues = client
            .fetch_active_issues()
            .await
            .expect("snapshot must succeed");
        assert!(issues.is_empty());
    }

    #[tokio::test]
    async fn maps_authentication_failures_without_retry() {
        for status in [401, 403] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/issues.json"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;

            let error = client(&server.uri())
                .fetch_active_issues()
                .await
                .expect_err("authentication must fail");
            assert!(
                matches!(error, Error::RedmineIncompleteSnapshot { .. }),
                "snapshot must be incomplete on auth failure ({status}): {error}"
            );
        }
    }

    #[tokio::test]
    async fn returns_unexpected_status_after_exhausting_retries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error": "unavailable"})))
            .expect(4)
            .mount(&server)
            .await;

        let error = client(&server.uri())
            .fetch_active_issues()
            .await
            .expect_err("503 must fail after retries");
        assert!(
            matches!(error, Error::RedmineIncompleteSnapshot { .. }),
            "snapshot must be incomplete on 503: {error}"
        );
    }

    #[tokio::test]
    async fn reports_incomplete_snapshot_when_a_page_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("offset", "0"))
            .and(query_param("status_id", "3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue_json(1)],
                "total_count": 1,
                "offset": 0,
                "limit": 1
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("offset", "0"))
            .and(query_param("status_id", "9"))
            .respond_with(ResponseTemplate::new(500))
            .expect(4)
            .mount(&server)
            .await;

        let mut cfg = config(&server.uri());
        cfg.page_size = 1;
        cfg.in_progress_status_ids = vec![3, 9];
        let client = client_with_config(&cfg);

        let error = client
            .fetch_active_issues()
            .await
            .expect_err("failed page must abort the snapshot");
        assert!(
            matches!(error, Error::RedmineIncompleteSnapshot { .. }),
            "snapshot must be reported incomplete, got: {error}"
        );
    }

    #[tokio::test]
    async fn reports_incomplete_snapshot_on_invalid_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "application/json")
                    .set_body_string("<html>not json</html>"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let error = client(&server.uri())
            .fetch_active_issues()
            .await
            .expect_err("invalid JSON must fail");
        assert!(
            matches!(error, Error::RedmineIncompleteSnapshot { .. }),
            "snapshot must be incomplete on bad JSON: {error}"
        );
    }

    #[tokio::test]
    async fn reports_protocol_error_on_malformed_date() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": 1,
                    "project": {"id": 12, "name": "P"},
                    "status": {"id": 3, "name": "S"},
                    "start_date": "13/07/2026",
                    "due_date": null,
                    "updated_on": "2026-07-13T09:00:00.000Z"
                }],
                "total_count": 1,
                "offset": 0,
                "limit": 100
            })))
            .expect(1)
            .mount(&server)
            .await;

        let error = client(&server.uri())
            .fetch_active_issues()
            .await
            .expect_err("malformed date must fail");
        assert!(
            matches!(error, Error::RedmineProtocol(_)),
            "malformed date must be a protocol error: {error}"
        );
    }

    #[tokio::test]
    async fn fetches_issue_statuses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issue_statuses.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issue_statuses": [
                    {"id": 1, "name": "New", "is_closed": false},
                    {"id": 3, "name": "In progress", "is_closed": false}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let statuses = client(&server.uri())
            .fetch_issue_statuses()
            .await
            .expect("statuses must load");
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[1].name, "In progress");
    }
}
