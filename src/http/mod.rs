//! Loopback HTTP endpoint: liveness, readiness and Prometheus metrics.

use std::sync::Arc;

use axum::{Json, Router, http::StatusCode, routing::get};
use tokio::net::TcpListener;

use crate::telemetry::encode_metrics;

/// Shared readiness state updated by the sync loop.
#[derive(Debug, Default)]
pub struct ReadinessState {
    inner: std::sync::Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    last_success_at_unix: Option<i64>,
    last_error: Option<ReadinessReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessStatus {
    Ok,
    Degraded,
    NotReady,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessReason {
    NeverSynchronized,
    LastSuccessStale,
    RedmineUnavailable,
    NextcloudUnavailable,
    StateUnavailable,
    OwnershipConflict,
    ProtocolError,
}

impl ReadinessState {
    /// Records a successful sync cycle.
    ///
    pub fn success(&self, at_unix: i64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.last_success_at_unix = Some(at_unix);
        inner.last_error = None;
    }

    /// Records a failed sync cycle with a bounded, secret-free reason.
    ///
    pub fn failure(&self, error: &crate::error::Error) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.last_error = Some(ReadinessReason::from(error));
    }

    /// Returns readiness as of `now_unix`: ready when a successful sync happened
    /// within the last `max_age_seconds`.
    ///
    pub fn check(
        &self,
        now_unix: i64,
        max_age_seconds: i64,
    ) -> (ReadinessStatus, Option<i64>, Option<ReadinessReason>) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last = inner.last_success_at_unix;
        let fresh = last.is_some_and(|at| now_unix.saturating_sub(at) <= max_age_seconds);
        if fresh {
            let status = if inner.last_error.is_some() {
                ReadinessStatus::Degraded
            } else {
                ReadinessStatus::Ok
            };
            return (status, last, inner.last_error);
        }
        let reason = inner.last_error.or(if last.is_some() {
            Some(ReadinessReason::LastSuccessStale)
        } else {
            Some(ReadinessReason::NeverSynchronized)
        });
        (ReadinessStatus::NotReady, last, reason)
    }
}

impl From<&crate::error::Error> for ReadinessReason {
    fn from(error: &crate::error::Error) -> Self {
        use crate::error::Error;
        match error {
            Error::RedmineAuthentication
            | Error::RedmineRequest { .. }
            | Error::RedmineUnexpectedStatus { .. }
            | Error::RedmineIncompleteSnapshot { .. } => Self::RedmineUnavailable,
            Error::NextcloudAuthentication | Error::CalDavRequest { .. } => {
                Self::NextcloudUnavailable
            }
            Error::StateDatabase(_) => Self::StateUnavailable,
            Error::OwnershipConflict { .. } => Self::OwnershipConflict,
            Error::Configuration(_)
            | Error::RedmineProtocol(_)
            | Error::CalDavProtocol(_)
            | Error::MissingEntityTag { .. }
            | Error::CalDavConflict(_)
            | Error::CalendarPayload(_)
            | Error::Service(_)
            | Error::CalendarDateRolledOver { .. }
            | Error::InvalidUrl(_) => Self::ProtocolError,
        }
    }
}

/// The maximum age of the last successful sync for readiness, derived from
/// the configured poll interval (at least five intervals).
#[must_use]
pub fn readiness_max_age(poll_interval_seconds: u64) -> i64 {
    let interval = i64::try_from(poll_interval_seconds).unwrap_or(120);
    5 * interval.max(1)
}

/// Builds the axum router for the service endpoint.
pub fn router(readiness: Arc<ReadinessState>, max_age_seconds: i64) -> Router {
    Router::new()
        .route("/health/live", get(live_handler))
        .route(
            "/health/ready",
            get(move || {
                let readiness = readiness.clone();
                async move { ready_handler(&readiness, max_age_seconds) }
            }),
        )
        .route("/metrics", get(metrics_handler))
}

async fn shutdown_on_cancel(mut cancel: tokio::sync::watch::Receiver<bool>) {
    let _ = cancel.changed().await;
}

#[derive(serde::Serialize)]
struct HealthResponse {
    status: ReadinessStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_successful_sync_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<ReadinessReason>,
}

async fn live_handler() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: ReadinessStatus::Ok,
        last_successful_sync_unix: None,
        reason: None,
    })
}

fn ready_handler(
    readiness: &ReadinessState,
    max_age_seconds: i64,
) -> (StatusCode, Json<HealthResponse>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let (status, last, reason) = readiness.check(now, max_age_seconds);
    if status != ReadinessStatus::NotReady {
        return (
            StatusCode::OK,
            Json(HealthResponse {
                status,
                last_successful_sync_unix: last,
                reason,
            }),
        );
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(HealthResponse {
            status,
            last_successful_sync_unix: last,
            reason,
        }),
    )
}

async fn metrics_handler() -> String {
    encode_metrics()
}

/// Starts the loopback HTTP server and serves requests until `cancel` fires.
///
/// # Errors
///
/// Returns an error when the listener cannot be bound or the accept loop fails.
pub async fn serve(
    listen_address: String,
    readiness: Arc<ReadinessState>,
    max_age_seconds: i64,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<(), crate::error::Error> {
    let listener = TcpListener::bind(&listen_address).await.map_err(|source| {
        crate::error::Error::Service(format!("cannot bind {listen_address}: {source}"))
    })?;
    tracing::info!(address = %listen_address, "http endpoint listening");

    let app = router(readiness, max_age_seconds);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_on_cancel(cancel))
        .await
        .map_err(|source| crate::error::Error::Service(format!("http server stopped: {source}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_requires_recent_success() {
        let state = ReadinessState::default();
        assert_eq!(
            state.check(1000, 600),
            (
                ReadinessStatus::NotReady,
                None,
                Some(ReadinessReason::NeverSynchronized)
            )
        );

        state.success(900);
        assert_eq!(state.check(1000, 600).0, ReadinessStatus::Ok);
        assert_eq!(state.check(2000, 600).0, ReadinessStatus::NotReady);

        state.failure(&crate::error::Error::NextcloudAuthentication);
        let (status, _, reason) = state.check(1000, 600);
        assert_eq!(status, ReadinessStatus::Degraded);
        assert_eq!(reason, Some(ReadinessReason::NextcloudUnavailable));
    }

    #[test]
    fn readiness_not_ready_body_is_valid_json() {
        let state = Arc::new(ReadinessState::default());
        let (status, body) = ready_handler(&state, 600);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let parsed = serde_json::to_value(body.0).expect("json");
        assert_eq!(parsed["status"], "not_ready");
        assert_eq!(parsed["reason"], "never_synchronized");
    }
}
