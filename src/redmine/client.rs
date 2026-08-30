use std::{collections::HashMap, sync::Arc, time::Duration};

use tokio::sync::Semaphore;

use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::Client as HttpClient;
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::{
    config::RedmineConfig,
    domain::Issue,
    error::{Error, truncate_error_body},
    net::{is_retryable_status, load_ca_certs, sleep_before_retry},
};

use super::models::{IssueDto, IssueStatusesResponse, IssuesResponse};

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
    api_key: SecretString,
    request_permits: Semaphore,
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
        max_parallel_requests: usize,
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

        let mut config = config.clone();
        config.base_url = super::normalize_base_url(&config.base_url);
        Ok(Self {
            inner: Arc::new(Inner {
                http,
                config,
                api_key: api_key.into(),
                request_permits: Semaphore::new(max_parallel_requests),
            }),
        })
    }

    /// Fetches the complete snapshot of issues matching all configured projects
    /// and tracked statuses (workload plus display-only).
    ///
    /// Every page of every query must succeed; a single failed page aborts the
    /// whole snapshot so the caller never deletes calendar state on partial data.
    ///
    /// # Errors
    ///
    /// Returns [`Error::RedmineAuthentication`], [`Error::RedmineRequest`],
    /// [`Error::RedmineUnexpectedStatus`], [`Error::RedmineIncompleteSnapshot`]
    /// or [`Error::RedmineProtocol`].
    ///
    /// # Panics
    ///
    /// Only if the internal semaphore is closed, which cannot happen: it lives
    /// for the duration of this call and is never explicitly closed.
    pub async fn fetch_tracked_issues(&self) -> Result<Vec<Issue>, Error> {
        // When `project_ids` is empty the spec allows all visible projects; a
        // single query without `project_id` covers that case.
        let projects: Vec<u64> = if self.inner.config.project_ids.is_empty() {
            vec![0]
        } else {
            self.inner.config.project_ids.clone()
        };
        let queries: Vec<(u64, u64)> = projects
            .iter()
            .flat_map(|project_id| {
                self.inner
                    .config
                    .tracked_status_ids()
                    .map(move |status_id| (*project_id, status_id))
            })
            .collect();
        let concurrency = queries.len().max(1);
        let query_results = stream::iter(queries)
            .map(|(project_id, status_id)| self.fetch_query(project_id, status_id))
            .buffer_unordered(concurrency)
            .try_collect::<Vec<_>>()
            .await
            .inspect_err(
                |error| tracing::warn!(%error, "redmine query failed; snapshot aborted"),
            )?;

        let mut collected: HashMap<u64, IssueDto> = HashMap::new();
        for page_set in query_results {
            for issue in page_set {
                match collected.get_mut(&issue.id) {
                    Some(current) if current.updated_on <= issue.updated_on => *current = issue,
                    Some(_) => {}
                    None => {
                        collected.insert(issue.id, issue);
                    }
                }
            }
        }

        let mut issues = collected
            .into_values()
            .map(IssueDto::into_domain)
            .collect::<Vec<_>>();
        issues.sort_unstable_by_key(|issue| issue.id);
        Ok(issues)
    }

    /// Fetches issue statuses (`GET /issue_statuses.json`).
    ///
    /// # Errors
    ///
    /// Returns the same transport errors as [`Self::fetch_tracked_issues`].
    pub async fn fetch_issue_statuses(&self) -> Result<Vec<super::models::IssueStatusDto>, Error> {
        let url = self.inner.config.base_url.join("issue_statuses.json")?;
        let response: IssueStatusesResponse = self.send_json(&url).await?;
        Ok(response.issue_statuses)
    }

    /// Fetches a single page of issues for one project/status combination.
    ///
    /// `project_id == 0` means "all visible projects" (no `project_id` filter).
    ///
    /// # Errors
    ///
    /// Returns the same transport errors as [`Self::fetch_tracked_issues`].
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
            query.append_pair("sort", "id:asc");
            query.append_pair("limit", &self.inner.config.page_size.to_string());
            query.append_pair("offset", &offset.to_string());
        }

        self.send_json(&url).await
    }

    /// Fetch every page for one project/status pair and validate its envelope.
    ///
    /// The first page is fetched alone to fix `total_count` (Redmine does not
    /// expose it before the response); the remaining offsets are then fetched
    /// in a single bounded-concurrency pass so they overlap in wall time. Every
    /// page is validated independently against the fixed `total_count`: correct
    /// offset, unchanged `total_count`, and progress on every non-final page.
    /// A failure on any page aborts the whole snapshot.
    ///
    /// All in-flight pages of this query hold one shared permit (acquired by
    /// the caller for the query), so a multi-page query cannot saturate the
    /// global parallelism limit and starve sibling queries.
    async fn fetch_query(&self, project_id: u64, status_id: u64) -> Result<Vec<IssueDto>, Error> {
        let first = self.fetch_issues_page(project_id, status_id, 0).await?;
        if first.offset != 0 {
            return Err(Error::RedmineIncompleteSnapshot {
                reason: "server returned an unexpected page offset",
                received: first.issues.len(),
            });
        }
        let total = first.total_count;
        let effective_limit = validate_page(&first, 0, total, None)?;

        let mut issues = first.issues;
        tracing::debug!(
            project_id,
            status_id,
            offset = 0u64,
            total_count = total,
            "redmine issues page fetched"
        );

        // Remaining page offsets, bounded by the global parallelism limit.
        let mut offsets = Vec::new();
        let mut offset = effective_limit;
        while offset < total {
            offsets.push(offset);
            offset = offset.saturating_add(effective_limit);
        }
        if !offsets.is_empty() {
            let mut page_results = self.fetch_pages(project_id, status_id, offsets).await?;
            page_results.sort_unstable_by_key(|(expected_offset, _)| *expected_offset);
            for (expected_offset, page) in page_results {
                validate_page(&page, expected_offset, total, Some(effective_limit))?;
                tracing::debug!(
                    project_id,
                    status_id,
                    offset = page.offset,
                    total_count = total,
                    "redmine issues page fetched"
                );
                issues.extend(page.issues);
            }
        }

        if u64::try_from(issues.len()).ok() != Some(total) {
            return Err(Error::RedmineIncompleteSnapshot {
                reason: "pagination did not cover total_count",
                received: issues.len(),
            });
        }

        Ok(issues)
    }

    /// Fetches several page offsets concurrently; each HTTP request uses the
    /// client's single global semaphore.
    async fn fetch_pages(
        &self,
        project_id: u64,
        status_id: u64,
        offsets: Vec<u64>,
    ) -> Result<Vec<(u64, IssuesResponse)>, Error> {
        let concurrency = offsets.len().max(1);
        stream::iter(offsets)
            .map(|offset| {
                let client = self.clone();
                async move {
                    client
                        .fetch_issues_page(project_id, status_id, offset)
                        .await
                        .map(|page| (offset, page))
                }
            })
            .buffer_unordered(concurrency)
            .try_collect()
            .await
    }

    async fn send_json<T: serde::de::DeserializeOwned>(&self, url: &Url) -> Result<T, Error> {
        let _permit = self
            .inner
            .request_permits
            .acquire()
            .await
            .map_err(|_| Error::Service("redmine request semaphore closed".to_owned()))?;
        request_with_retries(&self.inner.http, url, self.inner.api_key.expose_secret()).await
    }
}

fn validate_page(
    page: &IssuesResponse,
    expected_offset: u64,
    total: u64,
    expected_limit: Option<u64>,
) -> Result<u64, Error> {
    if page.offset != expected_offset || page.total_count != total {
        return Err(Error::RedmineIncompleteSnapshot {
            reason: "pagination envelope changed",
            received: page.issues.len(),
        });
    }
    if page.limit == 0 || expected_limit.is_some_and(|limit| page.limit != limit) {
        return Err(Error::RedmineIncompleteSnapshot {
            reason: "server returned an invalid page limit",
            received: page.issues.len(),
        });
    }
    let expected_count = total.saturating_sub(expected_offset).min(page.limit);
    if u64::try_from(page.issues.len()).ok() != Some(expected_count) {
        return Err(Error::RedmineIncompleteSnapshot {
            reason: "page size does not cover its reported range",
            received: page.issues.len(),
        });
    }
    Ok(page.limit)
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
        crate::telemetry::record_redmine(
            result
                .as_ref()
                .is_ok_and(|response| response.status().is_success()),
        );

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
                if is_retryable_status(status) && attempt < MAX_ATTEMPTS {
                    tracing::warn!(%url, %status, attempt, "redmine returned a retryable status");
                    sleep_before_retry(attempt, response.headers()).await;
                    attempt += 1;
                    continue;
                }
                let body = response
                    .text()
                    .await
                    .map_err(|source| Error::RedmineRequest {
                        url: url.to_string(),
                        source,
                    })?;
                return Err(Error::RedmineUnexpectedStatus {
                    url: url.to_string(),
                    status: status.as_u16(),
                    body: truncate_error_body(&body),
                });
            }
            Err(source) => {
                if (source.is_connect() || source.is_timeout()) && attempt < MAX_ATTEMPTS {
                    tracing::warn!(%url, %source, attempt, "redmine request failed, retrying");
                    sleep_before_retry(attempt, &reqwest::header::HeaderMap::new()).await;
                    attempt += 1;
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
            additional_calendar_status_ids: Vec::new(),
            page_size: 100,
        }
    }

    fn config_multi(base_url: &str) -> RedmineConfig {
        RedmineConfig {
            base_url: Url::parse(base_url).expect("valid url"),
            api_key_env: "REDMINE_API_KEY".to_owned(),
            project_ids: vec![12, 13],
            in_progress_status_ids: vec![3, 5],
            additional_calendar_status_ids: Vec::new(),
            page_size: 100,
        }
    }

    fn client(base_url: &str) -> Client {
        let rt_config = config(base_url);
        Client::new(
            &rt_config,
            "test-key".to_owned(),
            Duration::from_secs(5),
            4,
            None,
        )
        .expect("test client must build")
    }

    fn client_with_config(cfg: &RedmineConfig) -> Client {
        Client::new(cfg, "test-key".to_owned(), Duration::from_secs(5), 4, None)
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
            "created_on": Utc.with_ymd_and_hms(2026, 7, 10, 9, 0, 0)
                .single()
                .expect("valid timestamp")
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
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
            .and(query_param("sort", "id:asc"))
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
            .fetch_tracked_issues()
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
    async fn preserves_redmine_deployment_subpath() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/redmine/issues.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [], "total_count": 0, "offset": 0, "limit": 100
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&format!("{}/redmine", server.uri()));
        assert!(
            client
                .fetch_tracked_issues()
                .await
                .expect("snapshot")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn follows_pagination_until_total_count_is_reached() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("sort", "id:asc"))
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
            .and(query_param("sort", "id:asc"))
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

        let client = client(&server.uri());

        let issues = client
            .fetch_tracked_issues()
            .await
            .expect("snapshot must succeed");
        assert_eq!(issues.len(), 2);
    }

    #[tokio::test]
    async fn rejects_page_that_makes_no_pagination_progress() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [],
                "total_count": 2,
                "offset": 0,
                "limit": 100
            })))
            .expect(1)
            .mount(&server)
            .await;

        let error = client(&server.uri())
            .fetch_tracked_issues()
            .await
            .expect_err("empty intermediate page must abort");
        assert!(matches!(error, Error::RedmineIncompleteSnapshot { .. }));
    }

    #[tokio::test]
    async fn deduplicates_issues_by_id_across_queries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue_json(1)],
                "total_count": 1,
                "offset": 0,
                "limit": 100
            })))
            .expect(2)
            .mount(&server)
            .await;

        let mut config = config(&server.uri());
        config.in_progress_status_ids = vec![3, 5];
        let issues = client_with_config(&config)
            .fetch_tracked_issues()
            .await
            .expect("snapshot must succeed");

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].id, 1);
    }

    #[tokio::test]
    async fn bounded_concurrency_across_queries() {
        // Two projects x two statuses = 4 independent queries; the client must
        // run them with a concurrency limit and merge the results.
        let server = MockServer::start().await;
        for (project_id, status_id, issue_id) in [
            (12u64, 3u64, 101u64),
            (12, 5, 102),
            (13, 3, 103),
            (13, 5, 104),
        ] {
            Mock::given(method("GET"))
                .and(path("/issues.json"))
                .and(query_param("project_id", project_id.to_string()))
                .and(query_param("status_id", status_id.to_string()))
                .and(query_param("sort", "id:asc"))
                .and(query_param("limit", "100"))
                .and(query_param("offset", "0"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "issues": [issue_json(issue_id)],
                    "total_count": 1,
                    "offset": 0,
                    "limit": 100
                })))
                .expect(1)
                .mount(&server)
                .await;
        }

        let cfg = config_multi(&server.uri());
        let client = Client::new(&cfg, "test-key".to_owned(), Duration::from_secs(5), 2, None)
            .expect("client");
        let issues = client
            .fetch_tracked_issues()
            .await
            .expect("snapshot must succeed");
        assert_eq!(issues.len(), 4);
    }

    #[tokio::test]
    async fn empty_project_list_queries_all_visible_projects() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("status_id", "3"))
            .and(query_param("limit", "100"))
            .and(query_param("sort", "id:asc"))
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
            .fetch_tracked_issues()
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
            .fetch_tracked_issues()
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
                .fetch_tracked_issues()
                .await
                .expect_err("authentication must fail");
            assert!(matches!(error, Error::RedmineAuthentication));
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
            .fetch_tracked_issues()
            .await
            .expect_err("503 must fail after retries");
        assert!(matches!(
            error,
            Error::RedmineUnexpectedStatus { status: 503, .. }
        ));
    }

    #[tokio::test]
    async fn reports_incomplete_snapshot_when_a_page_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/issues.json"))
            .and(query_param("sort", "id:asc"))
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
            .and(query_param("sort", "id:asc"))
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
            .fetch_tracked_issues()
            .await
            .expect_err("failed page must abort the snapshot");
        assert!(matches!(
            error,
            Error::RedmineUnexpectedStatus { status: 500, .. }
        ));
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
            .fetch_tracked_issues()
            .await
            .expect_err("invalid JSON must fail");
        assert!(matches!(error, Error::RedmineProtocol(_)));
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
                    "created_on": "2026-07-10T09:00:00.000Z",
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
            .fetch_tracked_issues()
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
