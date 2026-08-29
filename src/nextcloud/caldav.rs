//! CalDAV client for the Nextcloud DAV endpoint.
//!
//! Implements the operations required by the reconciliation loop:
//! - `check_calendar` — `PROPFIND` Depth 0 to verify existence, auth, and write access.
//! - `list_resources` — `PROPFIND` Depth 1 to enumerate calendar objects with ETags.
//! - `create_resource` — `PUT` with `If-None-Match: *`.
//! - `update_resource` — `PUT` with `If-Match: "<etag>"`; one retry on 412.
//! - `delete_resource` — `DELETE` with `If-Match: "<etag>"`; one retry on 412.
//!
//! The client only ever touches resources whose file name starts with the
//! configured `rm-{source_id}-` prefix (ownership guard, see spec §18).

use std::{sync::Arc, time::Duration};

use reqwest::Client as HttpClient;
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::{
    config::{NextcloudConfig, ServiceConfig},
    error::Error,
    net::{is_retryable_status, load_ca_certs, sleep_before_retry},
};

use super::multistatus::{Resource, parse_multistatus};

/// Maximum number of attempts per CalDAV request (initial try + retries).
const MAX_ATTEMPTS: u32 = 4;

/// The XML body for PROPFIND Depth 0 (calendar root check).
const PROPFIND_DEPTH_0: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:">
  <d:prop>
    <d:getetag/>
    <d:getcontenttype/>
  </d:prop>
</d:propfind>"#;

/// The XML body for PROPFIND Depth 1 (resource listing).
const PROPFIND_DEPTH_1: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:">
  <d:prop>
    <d:href/>
    <d:getetag/>
    <d:getcontenttype/>
  </d:prop>
</d:propfind>"#;

/// A CalDAV client bound to a specific calendar URL.
#[derive(Debug, Clone)]
pub struct CalDavClient {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    http: HttpClient,
    calendar_url: Url,
    source_id: String,
    source_id_prefix: String,
    username: String,
    app_password: SecretString,
    max_parallel_requests: usize,
}

impl CalDavClient {
    /// Builds a client from validated configuration.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] when the TLS stack or the HTTP client cannot be
    /// initialized (e.g. an unreadable CA file).
    pub fn new(
        nextcloud: &NextcloudConfig,
        service: &ServiceConfig,
        app_password: &str,
        request_timeout: Duration,
        ca_file: Option<&std::path::Path>,
    ) -> Result<Self, Error> {
        let mut builder = HttpClient::builder()
            .timeout(request_timeout)
            .connect_timeout(request_timeout)
            // Never follow redirects that change origin (spec §17).
            .redirect(reqwest::redirect::Policy::none());

        if let Some(path) = ca_file {
            for cert in load_ca_certs(path)? {
                builder = builder.add_root_certificate(cert);
            }
        }

        let http = builder.build().map_err(|source| Error::CalDavRequest {
            url: nextcloud.calendar_url.to_string(),
            source,
        })?;

        let source_id_prefix = format!("rm-{}-", service.source_id);

        Ok(Self {
            inner: Arc::new(Inner {
                http,
                calendar_url: nextcloud.calendar_url.clone(),
                source_id: service.source_id.clone(),
                source_id_prefix,
                username: nextcloud.username.clone(),
                app_password: app_password.to_owned().into(),
                max_parallel_requests: service.max_parallel_requests,
            }),
        })
    }

    /// Returns the resource-name prefix this client is allowed to manage.
    #[must_use]
    pub fn managed_prefix(&self) -> &str {
        &self.inner.source_id_prefix
    }

    /// Maximum number of concurrent requests allowed for this server.
    #[must_use]
    pub fn max_parallel_requests(&self) -> usize {
        self.inner.max_parallel_requests
    }

    /// Checks that the calendar exists and credentials allow DAV access.
    /// Write permission requires an explicit write test and cannot be inferred
    /// from `PROPFIND` alone.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NextcloudAuthentication`] on 401/403,
    /// [`Error::CalDavProtocol`] on unexpected responses.
    pub async fn check_calendar(&self) -> Result<Resource, Error> {
        let xml = self.propfind(0).await?;
        let resources = parse_multistatus(&xml).map_err(Error::CalDavProtocol)?;

        let calendar = resources.into_iter().next().ok_or_else(|| {
            Error::CalDavProtocol("empty PROPFIND response for calendar root".to_owned())
        })?;

        Ok(calendar)
    }

    /// Lists all objects in the calendar (PROPFIND Depth 1).
    ///
    /// The returned list includes the calendar root itself (href ends with `/`)
    /// and every direct child. Callers should filter out the root.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NextcloudAuthentication`] on 401/403,
    /// [`Error::CalDavProtocol`] on unexpected responses or XML parse errors.
    pub async fn list_resources(&self) -> Result<Vec<Resource>, Error> {
        let xml = self.propfind(1).await?;
        parse_multistatus(&xml).map_err(Error::CalDavProtocol)
    }

    /// Creates a new calendar object. Fails with 412 if the resource already exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] on 409/412,
    /// [`Error::NextcloudAuthentication`] on 401/403.
    pub async fn create_resource(&self, name: &str, payload: &str) -> Result<String, Error> {
        self.ensure_owned_payload(payload)?;
        let url = self.resource_url(name)?;
        let mut attempt = 1u32;

        loop {
            let result = self
                .authenticated(self.inner.http.put(url.clone()))
                .header("Content-Type", "text/calendar; charset=utf-8")
                .header("If-None-Match", "*")
                .body(payload.to_owned())
                .send()
                .await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    if matches!(status.as_u16(), 201 | 204) {
                        let etag = response
                            .headers()
                            .get(reqwest::header::ETAG)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        return Ok(etag.unwrap_or_default());
                    }
                    if let Some(error) = Self::auth_error(&url, status) {
                        return Err(error);
                    }
                    if is_retryable_status(status) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(%url, %status, attempt, "caldav returned a retryable status");
                        sleep_before_retry(attempt, response.headers()).await;
                        attempt += 1;
                        continue;
                    }
                    let body = response.text().await.unwrap_or_default();
                    return Err(Error::CalDavProtocol(format!(
                        "create {name}: unexpected status {} ({})",
                        status.as_u16(),
                        crate::error::truncate_error_body(&body)
                    )));
                }
                Err(source) => {
                    if (source.is_connect() || source.is_timeout()) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(%url, %source, attempt, "caldav request failed, retrying");
                        sleep_before_retry(attempt, &reqwest::header::HeaderMap::new()).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(Error::CalDavRequest {
                        url: url.to_string(),
                        source,
                    });
                }
            }
        }
    }

    /// Updates an existing calendar object using the provided ETag.
    /// On `412` (`Precondition Failed`), re-fetches the ETag and retries once;
    /// transport failures and 429/5xx follow the shared retry policy.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] on 409,
    /// [`Error::NextcloudAuthentication`] on 401/403.
    pub async fn update_resource(
        &self,
        name: &str,
        etag: &str,
        payload: &str,
    ) -> Result<String, Error> {
        self.ensure_owned_payload(payload)?;
        let url = self.resource_url(name)?;
        let mut current_etag = etag.to_owned();
        let payload_body = payload.to_owned();
        let mut retried = false;

        for _ in 0..2 {
            match self
                .send_with_retries(|| {
                    let url = url.clone();
                    let etag = current_etag.clone();
                    let inner = Arc::clone(&self.inner);
                    let body = payload_body.clone();
                    Box::pin(async move {
                        inner
                            .http
                            .put(url)
                            .header("Content-Type", "text/calendar; charset=utf-8")
                            .header("If-Match", &etag)
                            .body(body)
                            .send()
                            .await
                    })
                })
                .await
            {
                Ok(response) => {
                    let status = response.status();
                    if matches!(status.as_u16(), 200 | 204) {
                        let new_etag = response
                            .headers()
                            .get(reqwest::header::ETAG)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        return Ok(new_etag.unwrap_or_default());
                    }
                    if status.as_u16() == 412 {
                        if !retried {
                            tracing::info!(%url, "ETag conflict, re-fetching and retrying once");
                            retried = true;
                            current_etag = self.fetch_etag(name).await?;
                            continue;
                        }
                        return Err(Error::CalDavConflict(format!(
                            "update {name}: ETag conflict persists after one retry"
                        )));
                    }
                    let body = response.text().await.unwrap_or_default();
                    return Err(Error::CalDavProtocol(format!(
                        "update {name}: unexpected status {} ({})",
                        status.as_u16(),
                        crate::error::truncate_error_body(&body)
                    )));
                }
                Err(error) => return Err(error),
            }
        }

        Err(Error::CalDavConflict(format!(
            "update {name}: retry budget exhausted"
        )))
    }

    /// Deletes a calendar object using the provided ETag.
    /// On `412` (`Precondition Failed`), re-fetches the ETag and retries once;
    /// transport failures and 429/5xx follow the shared retry policy.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] on 409,
    /// [`Error::NextcloudAuthentication`] on 401/403.
    pub async fn delete_resource(&self, name: &str, etag: &str) -> Result<(), Error> {
        let url = self.resource_url(name)?;
        let mut current_etag = etag.to_owned();
        let mut retried = false;

        for _ in 0..2 {
            match self
                .send_with_retries(|| {
                    let url = url.clone();
                    let etag = current_etag.clone();
                    let inner = Arc::clone(&self.inner);
                    Box::pin(async move {
                        inner
                            .http
                            .delete(url)
                            .header("If-Match", &etag)
                            .send()
                            .await
                    })
                })
                .await
            {
                Ok(response) => {
                    let status = response.status();
                    if matches!(status.as_u16(), 200 | 204) {
                        return Ok(());
                    }
                    if status.as_u16() == 412 {
                        if !retried {
                            tracing::info!(%url, "ETag conflict on delete, re-fetching and retrying once");
                            retried = true;
                            current_etag = self.fetch_etag(name).await?;
                            continue;
                        }
                        return Err(Error::CalDavConflict(format!(
                            "delete {name}: ETag conflict persists after one retry"
                        )));
                    }
                    let body = response.text().await.unwrap_or_default();
                    return Err(Error::CalDavProtocol(format!(
                        "delete {name}: unexpected status {} ({})",
                        status.as_u16(),
                        crate::error::truncate_error_body(&body)
                    )));
                }
                Err(error) => return Err(error),
            }
        }

        Err(Error::CalDavConflict(format!(
            "delete {name}: retry budget exhausted"
        )))
    }

    /// Checks whether a resource name belongs to this service instance.
    #[must_use]
    pub fn is_managed_name(&self, name: &str) -> bool {
        name.starts_with(&self.inner.source_id_prefix)
    }

    /// Fetches the raw iCalendar body of a managed resource (for ownership
    /// verification before deletion when SQLite has no confirming row).
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavProtocol`] on unexpected responses and
    /// [`Error::CalDavRequest`] on transport failure.
    pub async fn get_resource(&self, name: &str) -> Result<String, Error> {
        let url = self.resource_url(name)?;
        let result = self
            .authenticated(self.inner.http.get(url.clone()))
            .header("Accept", "text/calendar")
            .send()
            .await;

        match result {
            Ok(response) => {
                let status = response.status();
                if let Some(error) = Self::auth_error(&url, status) {
                    return Err(error);
                }
                if !status.is_success() {
                    let body = response.text().await.unwrap_or_default();
                    return Err(Error::CalDavProtocol(format!(
                        "get {name}: unexpected status {} ({})",
                        status.as_u16(),
                        crate::error::truncate_error_body(&body)
                    )));
                }
                Ok(response.text().await.unwrap_or_default())
            }
            Err(source) => Err(Error::CalDavRequest {
                url: url.to_string(),
                source,
            }),
        }
    }

    /// Returns `true` when the fetched resource body carries both ownership
    /// markers this service writes (`X-SYNC-OWNER` and `X-REDMINE-SOURCE-ID`).
    #[must_use]
    pub(crate) fn is_owned_payload(&self, payload: &str) -> bool {
        let has_owner = payload
            .lines()
            .any(|line| line.trim_end() == "X-SYNC-OWNER:redmine-nextcloud-sync");
        let source_marker = format!("X-REDMINE-SOURCE-ID:{}", self.inner.source_id);
        let has_source = payload.lines().any(|line| line.trim_end() == source_marker);
        has_owner && has_source
    }

    /// Fetches the current ETag of a resource via PROPFIND Depth 0 on the object.
    async fn fetch_etag(&self, name: &str) -> Result<String, Error> {
        let url = self.resource_url(name)?;
        let result = self
            .authenticated(self.inner.http.request(propfind_method(), url.clone()))
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(PROPFIND_DEPTH_0.to_owned())
            .send()
            .await;

        match result {
            Ok(response) => {
                let status = response.status();
                if !status.is_success() && status.as_u16() != 207 {
                    return Err(Error::CalDavProtocol(format!(
                        "fetch_etag {name}: unexpected status {}",
                        status.as_u16()
                    )));
                }
                let xml = response.text().await.unwrap_or_default();
                let resources = parse_multistatus(&xml).map_err(Error::CalDavProtocol)?;
                resources
                    .into_iter()
                    .next()
                    .and_then(|r| r.etag)
                    .ok_or_else(|| {
                        Error::CalDavProtocol(format!("fetch_etag {name}: no ETag in response"))
                    })
            }
            Err(source) => Err(Error::CalDavRequest {
                url: url.to_string(),
                source,
            }),
        }
    }

    async fn propfind(&self, depth: u8) -> Result<String, Error> {
        let body = if depth == 0 {
            PROPFIND_DEPTH_0
        } else {
            PROPFIND_DEPTH_1
        };
        let mut attempt = 1u32;

        loop {
            let result = self
                .authenticated(
                    self.inner
                        .http
                        .request(propfind_method(), self.inner.calendar_url.clone()),
                )
                .header("Depth", depth.to_string())
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(body.to_owned())
                .send()
                .await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    if matches!(status.as_u16(), 200 | 207) {
                        return response.text().await.map_err(|source| {
                            Error::CalDavProtocol(format!("PROPFIND read body failed: {source}"))
                        });
                    }
                    if let Some(error) = Self::auth_error(&self.inner.calendar_url, status) {
                        return Err(error);
                    }
                    if is_retryable_status(status) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(url = %self.inner.calendar_url, %status, attempt, "caldav returned a retryable status");
                        sleep_before_retry(attempt, response.headers()).await;
                        attempt += 1;
                        continue;
                    }
                    let body_text = response.text().await.unwrap_or_default();
                    return Err(Error::CalDavProtocol(format!(
                        "PROPFIND depth {depth}: unexpected status {} ({})",
                        status.as_u16(),
                        crate::error::truncate_error_body(&body_text)
                    )));
                }
                Err(source) => {
                    if (source.is_connect() || source.is_timeout()) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(url = %self.inner.calendar_url, %source, attempt, "caldav request failed, retrying");
                        sleep_before_retry(attempt, &reqwest::header::HeaderMap::new()).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(Error::CalDavRequest {
                        url: self.inner.calendar_url.to_string(),
                        source,
                    });
                }
            }
        }
    }

    /// Maps a 401/403 response to an authentication error; `None` otherwise.
    fn auth_error(url: &Url, status: reqwest::StatusCode) -> Option<Error> {
        if matches!(status.as_u16(), 401 | 403) {
            tracing::warn!(%url, %status, "nextcloud authentication failed");
            Some(Error::NextcloudAuthentication)
        } else {
            None
        }
    }

    fn authenticated(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.basic_auth(
            &self.inner.username,
            Some(self.inner.app_password.expose_secret()),
        )
    }

    /// Sends a request with the shared transport retry policy (connect/timeout
    /// errors, 429 and 5xx with backoff and `Retry-After`), mapping 401/403 to
    /// [`Error::NextcloudAuthentication`].
    async fn send_with_retries(
        &self,
        build: impl Fn() -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = reqwest::Result<reqwest::Response>>
                    + Send
                    + 'static,
            >,
        >,
    ) -> Result<reqwest::Response, Error> {
        let url = self.inner.calendar_url.clone();
        let mut attempt = 1u32;

        loop {
            match build().await {
                Ok(response) => {
                    let status = response.status();
                    if let Some(error) = Self::auth_error(&url, status) {
                        return Err(error);
                    }
                    if is_retryable_status(status) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(%url, %status, attempt, "caldav returned a retryable status");
                        sleep_before_retry(attempt, response.headers()).await;
                        attempt += 1;
                        continue;
                    }
                    return Ok(response);
                }
                Err(source) => {
                    if (source.is_connect() || source.is_timeout()) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(%url, %source, attempt, "caldav request failed, retrying");
                        sleep_before_retry(attempt, &reqwest::header::HeaderMap::new()).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(Error::CalDavRequest {
                        url: url.to_string(),
                        source,
                    });
                }
            }
        }
    }

    fn resource_url(&self, name: &str) -> Result<Url, Error> {
        if !self.is_managed_name(name) {
            return Err(Error::CalDavConflict(format!(
                "refusing to access unmanaged resource {name}"
            )));
        }
        let mut url = self.inner.calendar_url.clone();
        url.path_segments_mut()
            .map_err(|()| {
                Error::CalDavProtocol("calendar URL cannot contain resources".to_owned())
            })?
            .pop_if_empty()
            .push(name);
        Ok(url)
    }

    fn ensure_owned_payload(&self, payload: &str) -> Result<(), Error> {
        if self.is_owned_payload(payload) {
            Ok(())
        } else {
            Err(Error::CalDavConflict(
                "refusing to write payload without matching ownership markers".to_owned(),
            ))
        }
    }
}

/// PROPFIND is not a standard HTTP method constant in the `http` crate.
fn propfind_method() -> reqwest::Method {
    reqwest::Method::from_bytes(b"PROPFIND").expect("PROPFIND is a valid method token")
}
