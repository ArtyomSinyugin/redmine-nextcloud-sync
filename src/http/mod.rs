//! Loopback HTTP endpoint: liveness, readiness and Prometheus metrics.

use std::sync::Arc;

use axum::{Router, http::StatusCode, routing::get};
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
    last_error: Option<String>,
}

impl ReadinessState {
    /// Records a successful sync cycle.
    ///
    /// # Panics
    ///
    /// Panics when the internal mutex is poisoned by a previous panic.
    pub fn success(&self, at_unix: i64) {
        let mut inner = self.inner.lock().expect("readiness lock is not poisoned");
        inner.last_success_at_unix = Some(at_unix);
        inner.last_error = None;
    }

    /// Records a failed sync cycle with a bounded, secret-free reason.
    ///
    /// # Panics
    ///
    /// Panics when the internal mutex is poisoned by a previous panic.
    pub fn failure(&self, reason: String) {
        let mut inner = self.inner.lock().expect("readiness lock is not poisoned");
        inner.last_error = Some(reason);
    }

    /// Returns readiness as of `now_unix`: ready when a successful sync happened
    /// within the last `max_age_seconds`.
    ///
    /// # Panics
    ///
    /// Panics when the internal mutex is poisoned by a previous panic.
    pub fn check(
        &self,
        now_unix: i64,
        max_age_seconds: i64,
    ) -> (bool, Option<i64>, Option<String>) {
        let inner = self.inner.lock().expect("readiness lock is not poisoned");
        let last = inner.last_success_at_unix;
        let ready = last.is_some_and(|at| now_unix.saturating_sub(at) <= max_age_seconds);
        (ready, last, inner.last_error.clone())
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
            get(move || ready_handler(readiness.clone(), max_age_seconds)),
        )
        .route("/metrics", get(metrics_handler))
}

async fn shutdown_on_cancel(mut cancel: tokio::sync::watch::Receiver<bool>) {
    let _ = cancel.changed().await;
}

async fn live_handler() -> (StatusCode, String) {
    (StatusCode::OK, r#"{"status":"ok"}"#.to_owned())
}

async fn ready_handler(
    readiness: Arc<ReadinessState>,
    max_age_seconds: i64,
) -> (StatusCode, String) {
    use std::fmt::Write;
    () = tokio::task::yield_now().await;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let (ready, last, reason) = readiness.check(now, max_age_seconds);
    if ready {
        return (StatusCode::OK, r#"{"status":"ok"}"#.to_owned());
    }

    let mut body = String::from("{\"status\":\"not_ready\"");
    if let Some(last) = last {
        let _ = write!(body, ",\"last_successful_sync_unix\":{last}");
    }
    if let Some(reason) = &reason {
        let escaped = reason.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = write!(body, ",\"reason\":\"{escaped}\"");
    }
    body.push('}');
    (StatusCode::SERVICE_UNAVAILABLE, body)
}

async fn metrics_handler() -> Result<(StatusCode, String), StatusCode> {
    encode_metrics()
        .map(|body| (StatusCode::OK, body))
        .map_err(|_| {
            tracing::error!("failed to encode prometheus metrics");
            StatusCode::INTERNAL_SERVER_ERROR
        })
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
        crate::error::Error::CalDavProtocol(format!("cannot bind {listen_address}: {source}"))
    })?;
    tracing::info!(address = %listen_address, "http endpoint listening");

    let app = router(readiness, max_age_seconds);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_on_cancel(cancel))
        .await
        .map_err(|source| {
            crate::error::Error::CalDavProtocol(format!("http server stopped: {source}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_requires_recent_success() {
        let state = ReadinessState::default();
        assert_eq!(state.check(1000, 600), (false, None, None));

        state.success(900);
        assert!(state.check(1000, 600).0);
        assert!(!state.check(2000, 600).0);

        state.failure("nextcloud authentication failed".to_owned());
        let (ready, _, reason) = state.check(1000, 600);
        // A recent success still keeps the service ready; the error is reported.
        assert!(ready);
        assert_eq!(reason.as_deref(), Some("nextcloud authentication failed"));
    }

    #[test]
    fn readiness_not_ready_body_is_valid_json() {
        let state = Arc::new(ReadinessState::default());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let (status, body) = runtime.block_on(ready_handler(state, 600));
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["status"], "not_ready");
    }
}
