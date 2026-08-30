//! CalDAV client for the Nextcloud DAV endpoint.
//!
//! Implements the operations required by the reconciliation loop:
//! - `check_calendar` — `PROPFIND` Depth 0 to verify existence, auth, and write access.
//! - `list_resources` — CalDAV `calendar-query` REPORT: href, ETag and full `calendar-data` of every object in one request.
//! - `create_resource` — `PUT` with `If-None-Match: *`.
//! - `update_resource` — `PUT` with `If-Match: "<etag>"`; one retry on 412.
//! - `delete_resource` — `DELETE` with `If-Match: "<etag>"`; one retry on 412.
//!
//! The client only ever touches resources whose file name starts with the
//! configured `rm-{source_id}-` prefix (ownership guard, see spec §18).

use std::{sync::Arc, time::Duration};

use reqwest::{Client as HttpClient, Method, RequestBuilder};
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::{
    config::{NextcloudConfig, ServiceConfig},
    error::Error,
    net::{is_retryable_status, load_ca_certs, sleep_before_retry},
};

use super::{entity_tag::EntityTag, multistatus::parse_multistatus};

/// The outcome of one classified DAV response after the shared retry policy.
enum RequestOutcome {
    /// Success (200/201/204, or 207 for PROPFIND).
    Success(reqwest::Response),
    /// A conflict status that must not be retried (409/412).
    Conflict(reqwest::StatusCode),
    /// Any other failure: the detail includes the last status and truncated body.
    ProtocolError(String),
}

#[derive(Clone, Copy, Debug)]
enum DavOperation {
    Propfind,
    CalendarQuery,
    Create,
    Update,
    Delete,
}

impl DavOperation {
    fn accepts(self, status: reqwest::StatusCode) -> bool {
        match self {
            Self::Propfind | Self::CalendarQuery => status.as_u16() == 207,
            Self::Create | Self::Update => matches!(status.as_u16(), 201 | 204),
            Self::Delete => matches!(status.as_u16(), 200 | 204),
        }
    }
}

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

/// The XML body for the CalDAV `calendar-query` REPORT: one request returns
/// href, ETag and full `calendar-data` of every object in the calendar.
/// The `calendar-query` REPORT body: VEVENTs with `getetag` + `calendar-data`,
/// optionally restricted to a `time-range` filter inside the VEVENT comp-filter.
fn calendar_query_report(time_range_filter: Option<&str>) -> String {
    match time_range_filter {
        None => r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT"/>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#
            .to_owned(),
        Some(filter) => format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT">
        {filter}
      </c:comp-filter>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#
        ),
    }
}

/// The start-only (open-ended) time-range filter for the mutable calendar
/// window. `start` is the UTC midnight of the day before today (defensive
/// overfetch for timezone edges); no `end` attribute, so stale future rows are
/// still returned when the horizon shrinks.
fn mutable_time_range_filter(start_utc: chrono::DateTime<chrono::Utc>) -> String {
    format!(
        r#"<c:time-range start="{start}"/>"#,
        start = start_utc.format("%Y-%m-%dT%H:%M:%SZ")
    )
}

/// Minimal information about the calendar root from `PROPFIND` Depth 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarInfo {
    /// Decoded `DAV:href` of the calendar collection.
    pub href: String,
}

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
    pub async fn check_calendar(&self) -> Result<CalendarInfo, Error> {
        let xml = self.propfind().await?;
        let resources = parse_multistatus(&xml).map_err(Error::CalDavProtocol)?;

        let calendar = resources.into_iter().next().ok_or_else(|| {
            Error::CalDavProtocol("empty PROPFIND response for calendar root".to_owned())
        })?;

        Ok(CalendarInfo {
            href: calendar.href,
        })
    }

    /// Lists all objects in the calendar with their full `calendar-data` bodies
    /// using a single CalDAV `calendar-query` REPORT (replaces PROPFIND + N×GET).
    ///
    /// The returned list includes the calendar root itself (href ends with `/`
    /// and no `calendar-data`) and every direct child. Callers should filter
    /// out the root.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NextcloudAuthentication`] on 401/403,
    /// [`Error::CalDavProtocol`] on unexpected responses or XML parse errors.
    ///
    /// # Panics
    ///
    /// Only on the static `REPORT` method token, which is valid by construction.
    pub async fn list_resources(&self) -> Result<Vec<super::multistatus::Resource>, Error> {
        self.list_calendar_query(calendar_query_report(None)).await
    }

    /// Lists the mutable window: today and future member-day rows, plus legacy
    /// task/summary objects that reach into the future (cutover candidates).
    ///
    /// Uses a start-only `time-range` (UTC midnight of the day before `today`,
    /// no end) so that past rows are not transferred while stale future rows
    /// survive a horizon shrink. Member-day rows are filtered to managed names
    /// whose local event date is `>= today`; legacy objects are returned
    /// unfiltered and classified by the planner.
    ///
    /// # Errors
    ///
    /// Same as [`Self::list_resources`].
    pub async fn list_mutable_resources(
        &self,
        today: chrono::NaiveDate,
        timezone: chrono_tz::Tz,
    ) -> Result<Vec<super::multistatus::Resource>, Error> {
        let previous_day = today
            .checked_sub_days(chrono::Days::new(1))
            .ok_or_else(|| Error::CalDavProtocol("today underflows the date range".to_owned()))?;
        let start_utc = chrono::DateTime::from_naive_utc_and_offset(
            previous_day
                .and_hms_opt(0, 0, 0)
                .ok_or_else(|| Error::CalDavProtocol("midnight is not a valid time".to_owned()))?,
            chrono::Utc,
        );
        let filter = calendar_query_report(Some(&mutable_time_range_filter(start_utc)));

        let all: Vec<super::multistatus::Resource> = self.list_calendar_query(filter).await?;
        Ok(all
            .into_iter()
            .filter(|resource| {
                let name = resource_name_of(&resource.href);
                let Some(managed) =
                    crate::sync::ManagedResourceName::parse(&self.inner.source_id, name).ok()
                else {
                    return false;
                };
                if managed.kind() != crate::sync::ManagedKind::MemberDay {
                    return true;
                }
                // Stale future rows (beyond the current horizon) must survive
                // so they can be deleted; past rows are excluded.
                resource
                    .calendar_data
                    .as_deref()
                    .and_then(|data| crate::calendar::event_dates(data, timezone))
                    .is_some_and(|dates| dates.start >= today)
            })
            .collect())
    }

    async fn list_calendar_query(
        &self,
        body: String,
    ) -> Result<Vec<super::multistatus::Resource>, Error> {
        let url = self.inner.calendar_url.clone();
        let outcome = self
            .send_with_retries(DavOperation::CalendarQuery, &url, || {
                self.request(
                    reqwest::Method::from_bytes(b"REPORT").expect("valid method"),
                    url.clone(),
                )
                .header("Depth", "1")
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(body.clone())
            })
            .await?;

        let xml = match outcome {
            RequestOutcome::Success(response) => response.text().await.map_err(|source| {
                Error::CalDavProtocol(format!("calendar-query read body failed: {source}"))
            })?,
            RequestOutcome::Conflict(status) => {
                return Err(Error::CalDavConflict(format!(
                    "calendar-query REPORT: status {}",
                    status.as_u16()
                )));
            }
            RequestOutcome::ProtocolError(body) => {
                return Err(Error::CalDavProtocol(format!(
                    "calendar-query REPORT: unexpected status ({body})"
                )));
            }
        };
        parse_multistatus(&xml).map_err(Error::CalDavProtocol)
    }

    /// Creates a new calendar object. Fails with 412 if the resource already exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] on 409/412,
    /// [`Error::NextcloudAuthentication`] on 401/403.
    pub async fn create_resource(&self, name: &str, payload: &str) -> Result<EntityTag, Error> {
        self.ensure_owned_payload(payload)?;
        let url = self.resource_url(name)?;
        let outcome = self
            .send_with_retries(DavOperation::Create, &url, || {
                self.request(Method::PUT, url.clone())
                    .header("Content-Type", "text/calendar; charset=utf-8")
                    .header("If-None-Match", "*")
                    .body(payload.to_owned())
            })
            .await?;

        match outcome {
            RequestOutcome::Success(response) => self.etag_from_response(name, response).await,
            RequestOutcome::Conflict(status) => Err(Error::CalDavConflict(format!(
                "create {name}: status {}",
                status.as_u16()
            ))),
            RequestOutcome::ProtocolError(body) => Err(Error::CalDavProtocol(format!(
                "create {name}: unexpected status ({body})"
            ))),
        }
    }

    /// Updates an existing calendar object using the provided ETag.
    /// On `412` (`Precondition Failed`), re-fetches the ETag and retries once;
    /// transport failures and 429/5xx follow the shared retry policy.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] on 409/412,
    /// [`Error::NextcloudAuthentication`] on 401/403,
    /// [`Error::MissingEntityTag`] when the server never returns an ETag.
    pub async fn update_resource(
        &self,
        name: &str,
        etag: &EntityTag,
        payload: &str,
    ) -> Result<EntityTag, Error> {
        self.ensure_owned_payload(payload)?;
        let url = self.resource_url(name)?;
        let mut current_etag = etag.clone();
        let mut retried = false;

        for _ in 0..2 {
            let outcome = self
                .send_with_retries(DavOperation::Update, &url, || {
                    self.request(Method::PUT, url.clone())
                        .header("Content-Type", "text/calendar; charset=utf-8")
                        .header("If-Match", current_etag.as_str())
                        .body(payload.to_owned())
                })
                .await?;

            match outcome {
                RequestOutcome::Success(response) => {
                    return self.etag_from_response(name, response).await;
                }
                RequestOutcome::Conflict(status) if status.as_u16() == 412 && !retried => {
                    tracing::info!(%url, "ETag conflict, re-fetching and retrying once");
                    retried = true;
                    current_etag = self.fetch_etag(name).await?;
                }
                RequestOutcome::Conflict(status) => {
                    return Err(Error::CalDavConflict(format!(
                        "update {name}: status {}",
                        status.as_u16()
                    )));
                }
                RequestOutcome::ProtocolError(body) => {
                    return Err(Error::CalDavProtocol(format!(
                        "update {name}: unexpected status ({body})"
                    )));
                }
            }
        }

        Err(Error::CalDavConflict(format!(
            "update {name}: ETag conflict persists after one retry"
        )))
    }

    /// Deletes a calendar object using the provided ETag.
    /// On `412` (`Precondition Failed`), re-fetches the ETag and retries once;
    /// transport failures and 429/5xx follow the shared retry policy.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] on 409/412,
    /// [`Error::NextcloudAuthentication`] on 401/403.
    pub async fn delete_resource(&self, name: &str, etag: &EntityTag) -> Result<(), Error> {
        let url = self.resource_url(name)?;
        let mut current_etag = etag.clone();
        let mut retried = false;

        for _ in 0..2 {
            let outcome = self
                .send_with_retries(DavOperation::Delete, &url, || {
                    self.request(Method::DELETE, url.clone())
                        .header("If-Match", current_etag.as_str())
                })
                .await?;

            match outcome {
                RequestOutcome::Success(_) => return Ok(()),
                RequestOutcome::Conflict(status) if status.as_u16() == 412 && !retried => {
                    tracing::info!(%url, "ETag conflict on delete, re-fetching and retrying once");
                    retried = true;
                    current_etag = self.fetch_etag(name).await?;
                }
                RequestOutcome::Conflict(status) => {
                    return Err(Error::CalDavConflict(format!(
                        "delete {name}: status {}",
                        status.as_u16()
                    )));
                }
                RequestOutcome::ProtocolError(body) => {
                    return Err(Error::CalDavProtocol(format!(
                        "delete {name}: unexpected status ({body})"
                    )));
                }
            }
        }

        Err(Error::CalDavConflict(format!(
            "delete {name}: ETag conflict persists after one retry"
        )))
    }

    /// Checks whether a resource name is the canonical managed name of this
    /// service instance (strict parse; prefix-only matches are rejected).
    #[must_use]
    pub fn is_managed_name(&self, name: &str) -> bool {
        crate::sync::ManagedResourceName::parse(&self.inner.source_id, name).is_ok()
    }

    /// Fetches the current ETag of a resource via PROPFIND Depth 0 on the object.
    async fn fetch_etag(&self, name: &str) -> Result<EntityTag, Error> {
        let url = self.resource_url(name)?;
        let outcome = self
            .send_with_retries(DavOperation::Propfind, &url, || {
                self.request(propfind_method(), url.clone())
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml; charset=utf-8")
                    .body(PROPFIND_DEPTH_0.to_owned())
            })
            .await?;

        match outcome {
            RequestOutcome::Success(response) => {
                let xml = response
                    .text()
                    .await
                    .map_err(|source| Error::CalDavRequest {
                        url: url.to_string(),
                        source,
                    })?;
                let resources = parse_multistatus(&xml).map_err(Error::CalDavProtocol)?;
                match resources.into_iter().next().and_then(|r| r.etag) {
                    Some(etag) => Ok(etag),
                    None => Err(Error::MissingEntityTag {
                        resource: name.to_owned(),
                    }),
                }
            }
            RequestOutcome::Conflict(status) => Err(Error::CalDavConflict(format!(
                "fetch_etag {name}: status {}",
                status.as_u16()
            ))),
            RequestOutcome::ProtocolError(body) => Err(Error::CalDavProtocol(format!(
                "fetch_etag {name}: unexpected status ({body})"
            ))),
        }
    }

    async fn propfind(&self) -> Result<String, Error> {
        let url = self.inner.calendar_url.clone();
        let outcome = self
            .send_with_retries(DavOperation::Propfind, &url, || {
                self.request(propfind_method(), url.clone())
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml; charset=utf-8")
                    .body(PROPFIND_DEPTH_0.to_owned())
            })
            .await?;

        match outcome {
            RequestOutcome::Success(response) => response.text().await.map_err(|source| {
                Error::CalDavProtocol(format!("PROPFIND read body failed: {source}"))
            }),
            RequestOutcome::Conflict(status) => Err(Error::CalDavConflict(format!(
                "PROPFIND depth 0: status {}",
                status.as_u16()
            ))),
            RequestOutcome::ProtocolError(body) => Err(Error::CalDavProtocol(format!(
                "PROPFIND depth 0: unexpected status ({body})"
            ))),
        }
    }

    /// Extracts the ETag from a successful write response. When the server
    /// omits the header, one extra `PROPFIND` Depth 0 fetches it; if it is still
    /// missing the operation fails with [`Error::MissingEntityTag`] instead of
    /// storing an empty value.
    async fn etag_from_response(
        &self,
        name: &str,
        response: reqwest::Response,
    ) -> Result<EntityTag, Error> {
        let raw = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);

        match raw.as_deref().map(EntityTag::parse).transpose() {
            Ok(Some(etag)) => Ok(etag),
            Ok(None) => {
                tracing::warn!(
                    name,
                    "server returned no ETag header; re-fetching via PROPFIND"
                );
                self.fetch_etag(name).await
            }
            Err(_) => Err(Error::MissingEntityTag {
                resource: name.to_owned(),
            }),
        }
    }

    /// The single constructor for every DAV request: all traffic is authenticated
    /// with Basic Auth, and no other code path may build requests from `inner.http`.
    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.inner.http.request(method, url).basic_auth(
            &self.inner.username,
            Some(self.inner.app_password.expose_secret()),
        )
    }

    /// Sends `build()` with the shared transport retry policy: connect/timeout
    /// errors and 429/5xx responses are retried (with backoff and
    /// `Retry-After`) up to [`MAX_ATTEMPTS`]; 401/403 map to
    /// [`Error::NextcloudAuthentication`]; 409/412 become
    /// [`RequestOutcome::Conflict`]; other statuses become protocol errors.
    async fn send_with_retries(
        &self,
        operation: DavOperation,
        url: &Url,
        build: impl Fn() -> RequestBuilder + Copy,
    ) -> Result<RequestOutcome, Error> {
        let mut attempt = 1u32;

        loop {
            tracing::debug!(%url, attempt, "caldav request");
            let result = build().send().await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    if operation.accepts(status) {
                        return Ok(RequestOutcome::Success(response));
                    }
                    if matches!(status.as_u16(), 401 | 403) {
                        tracing::warn!(%url, %status, "nextcloud authentication failed");
                        return Err(Error::NextcloudAuthentication);
                    }
                    if matches!(status.as_u16(), 409 | 412) {
                        return Ok(RequestOutcome::Conflict(status));
                    }
                    let headers = response.headers().clone();
                    let body = response
                        .text()
                        .await
                        .map_err(|source| Error::CalDavRequest {
                            url: url.to_string(),
                            source,
                        })?;
                    let detail = format!(
                        "status {} ({})",
                        status.as_u16(),
                        crate::error::truncate_error_body(&body)
                    );
                    if is_retryable_status(status) && attempt < MAX_ATTEMPTS {
                        tracing::warn!(%url, %status, attempt, "caldav returned a retryable status");
                        sleep_before_retry(attempt, &headers).await;
                        attempt += 1;
                        continue;
                    }
                    return Ok(RequestOutcome::ProtocolError(detail));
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
        // Only canonical managed names may ever be written or deleted; a
        // prefix-only match (e.g. `rm-{source}-issue-381-copy.ics`) is refused.
        if crate::sync::ManagedResourceName::parse(&self.inner.source_id, name).is_err() {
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
        let identity = crate::calendar::parse_identity(payload).map_err(Error::CalDavProtocol)?;
        if identity.owner.as_deref() == Some("redmine-nextcloud-sync")
            && identity.source_id.as_deref() == Some(self.inner.source_id.as_str())
        {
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

/// The trailing file name of a DAV href.
fn resource_name_of(href: &str) -> &str {
    href.rsplit('/').next().unwrap_or(href)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_success_status_per_operation() {
        use reqwest::StatusCode as S;
        assert!(DavOperation::Propfind.accepts(S::MULTI_STATUS));
        assert!(!DavOperation::Propfind.accepts(S::OK));
        assert!(DavOperation::CalendarQuery.accepts(S::MULTI_STATUS));
        assert!(!DavOperation::CalendarQuery.accepts(S::OK));
        assert!(DavOperation::Create.accepts(S::CREATED));
        assert!(DavOperation::Update.accepts(S::NO_CONTENT));
        assert!(DavOperation::Delete.accepts(S::OK));
        assert!(!DavOperation::Delete.accepts(S::MULTI_STATUS));
    }
}
