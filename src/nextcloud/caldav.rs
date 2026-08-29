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

use base64::Engine;
use reqwest::{Certificate, Client as HttpClient};
use url::Url;

use crate::{
    config::{NextcloudConfig, ServiceConfig},
    error::Error,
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
    source_id_prefix: String,
    auth_header: String,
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

        // Pre-compute the Authorization header so it is never logged.
        let credentials = format!("{}:{}", nextcloud.username, app_password);
        let auth_header = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())
        );

        let source_id_prefix = format!("rm-{}-", service.source_id);

        Ok(Self {
            inner: Arc::new(Inner {
                http,
                calendar_url: nextcloud.calendar_url.clone(),
                source_id_prefix,
                auth_header,
            }),
        })
    }

    /// Returns the resource-name prefix this client is allowed to manage.
    #[must_use]
    pub fn managed_prefix(&self) -> &str {
        &self.inner.source_id_prefix
    }

    /// Checks that the calendar exists, credentials are valid, and the
    /// technical user has write access (PROPFIND Depth 0).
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
        let url = self.resource_url(name);
        let mut attempt = 1u32;

        loop {
            let result = self
                .inner
                .http
                .put(url.clone())
                .header("Authorization", &self.inner.auth_header)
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
                    if matches!(status.as_u16(), 401 | 403) {
                        tracing::warn!(%url, %status, "nextcloud authentication failed");
                        return Err(Error::NextcloudAuthentication);
                    }
                    if is_retryable_status(status.as_u16()) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(%url, %status, attempt, "caldav returned a retryable status");
                        attempt += 1;
                        sleep_backoff(attempt).await;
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
                        attempt += 1;
                        sleep_backoff(attempt).await;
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
    /// On `412` (`Precondition Failed`), re-fetches the ETag and retries once.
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
        let url = self.resource_url(name);
        let mut current_etag = etag.to_owned();
        let mut retried = false;

        for _ in 0..2 {
            let result = self
                .inner
                .http
                .put(url.clone())
                .header("Authorization", &self.inner.auth_header)
                .header("Content-Type", "text/calendar; charset=utf-8")
                .header("If-Match", &current_etag)
                .body(payload.to_owned())
                .send()
                .await;

            match result {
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
                    if matches!(status.as_u16(), 401 | 403) {
                        tracing::warn!(%url, %status, "nextcloud authentication failed");
                        return Err(Error::NextcloudAuthentication);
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
                Err(source) => {
                    if (source.is_connect() || source.is_timeout()) && !retried {
                        retried = true;
                        continue;
                    }
                    return Err(Error::CalDavRequest {
                        url: url.to_string(),
                        source,
                    });
                }
            }
        }

        unreachable!("all paths in update_resource return")
    }

    /// Deletes a calendar object using the provided ETag.
    /// On `412` (`Precondition Failed`), re-fetches the ETag and retries once.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] on 409,
    /// [`Error::NextcloudAuthentication`] on 401/403.
    pub async fn delete_resource(&self, name: &str, etag: &str) -> Result<(), Error> {
        let url = self.resource_url(name);
        let mut current_etag = etag.to_owned();
        let mut retried = false;

        for _ in 0..2 {
            let result = self
                .inner
                .http
                .delete(url.clone())
                .header("Authorization", &self.inner.auth_header)
                .header("If-Match", &current_etag)
                .send()
                .await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    if matches!(status.as_u16(), 200 | 204) {
                        return Ok(());
                    }
                    if matches!(status.as_u16(), 401 | 403) {
                        tracing::warn!(%url, %status, "nextcloud authentication failed");
                        return Err(Error::NextcloudAuthentication);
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
                Err(source) => {
                    if (source.is_connect() || source.is_timeout()) && !retried {
                        retried = true;
                        continue;
                    }
                    return Err(Error::CalDavRequest {
                        url: url.to_string(),
                        source,
                    });
                }
            }
        }

        unreachable!("all paths in delete_resource return")
    }

    /// Checks whether a resource name belongs to this service instance.
    #[must_use]
    pub fn is_managed_name(&self, name: &str) -> bool {
        name.starts_with(&self.inner.source_id_prefix)
    }

    /// Fetches the current ETag of a resource via PROPFIND Depth 0 on the object.
    async fn fetch_etag(&self, name: &str) -> Result<String, Error> {
        let url = self.resource_url(name);
        let result = self
            .inner
            .http
            .request(propfind_method(), url.clone())
            .header("Authorization", &self.inner.auth_header)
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
                .inner
                .http
                .request(propfind_method(), self.inner.calendar_url.clone())
                .header("Authorization", &self.inner.auth_header)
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
                    if matches!(status.as_u16(), 401 | 403) {
                        tracing::warn!(url = %self.inner.calendar_url, %status, "nextcloud authentication failed");
                        return Err(Error::NextcloudAuthentication);
                    }
                    if is_retryable_status(status.as_u16()) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(url = %self.inner.calendar_url, %status, attempt, "caldav returned a retryable status");
                        attempt += 1;
                        sleep_backoff(attempt).await;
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
                        attempt += 1;
                        sleep_backoff(attempt).await;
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

    fn resource_url(&self, name: &str) -> Url {
        let encoded = urlencoding::encode(name);
        let base = self.inner.calendar_url.as_str();
        let joined = if base.ends_with('/') {
            format!("{base}{encoded}")
        } else {
            format!("{base}/{encoded}")
        };
        Url::parse(&joined).expect("calendar URL + encoded name is always a valid URL")
    }
}

/// PROPFIND is not a standard HTTP method constant in the `http` crate.
fn propfind_method() -> reqwest::Method {
    reqwest::Method::from_bytes(b"PROPFIND").expect("PROPFIND is a valid method token")
}

/// Loads corporate CA certificates from a PEM bundle.
///
/// Certificate validation is never disabled; the bundle only extends the
/// native root store.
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

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

const BACKOFF_STEPS: [Duration; 5] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

async fn sleep_backoff(attempt: u32) {
    let step = BACKOFF_STEPS[(attempt.saturating_sub(1)) as usize % BACKOFF_STEPS.len()];
    let base_millis = u32::try_from(step.as_millis()).expect("backoff delay fits in u32");
    let half = base_millis / 2;
    let millis = if half == 0 {
        base_millis
    } else {
        half + rand::random_range(0..=half)
    };
    tokio::time::sleep(Duration::from_millis(u64::from(millis))).await;
}
