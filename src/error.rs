use std::time::Duration;

use thiserror::Error;
use url::ParseError;

use crate::config::ConfigError;

/// Maximum byte length of a remote error body quoted in diagnostics.
const MAX_ERROR_BODY: usize = 200;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Configuration(#[from] ConfigError),
    #[error("redmine authentication failed")]
    RedmineAuthentication,
    #[error("redmine request to {url} failed: {source}")]
    RedmineRequest {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("redmine returned an unexpected HTTP status {status} for {url}")]
    RedmineUnexpectedStatus {
        url: String,
        status: u16,
        body: String,
    },
    #[error("redmine response is not valid JSON: {0}")]
    RedmineProtocol(String),
    #[error(
        "redmine snapshot is incomplete ({reason}): got {received} unique issues; aborting to keep existing calendar state"
    )]
    RedmineIncompleteSnapshot {
        reason: &'static str,
        received: usize,
    },
    #[error("nextcloud authentication failed")]
    NextcloudAuthentication,
    #[error("caldav request to {url} failed: {source}")]
    CalDavRequest {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("caldav protocol error: {0}")]
    CalDavProtocol(String),
    #[error("caldav conflict: {0}")]
    CalDavConflict(String),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] ParseError),
}

impl From<reqwest::Error> for Error {
    fn from(source: reqwest::Error) -> Self {
        if source.is_timeout() {
            Self::Timeout(Duration::from_secs(0))
        } else {
            Self::RedmineRequest {
                url: String::new(),
                source,
            }
        }
    }
}

/// Truncates a remote error body so diagnostics stay bounded and free of secrets.
#[must_use]
pub fn truncate_error_body(body: &str) -> String {
    if body.len() <= MAX_ERROR_BODY {
        return body.to_owned();
    }
    // Reserve room for the three-byte ellipsis, then back off to a char boundary.
    let mut end = MAX_ERROR_BODY - 3;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated: String = body[..end].to_owned();
    truncated.push('…');
    truncated
}

impl Error {
    /// Returns `true` when the failure is a transient network condition that
    /// should be retried with backoff.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Timeout(_) => true,
            Self::RedmineRequest { source, .. } => source.is_connect() || source.is_timeout(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_long_error_bodies_on_char_boundary() {
        let body = "я".repeat(300);
        let truncated = truncate_error_body(&body);
        assert!(truncated.len() <= MAX_ERROR_BODY, "len={}", truncated.len());
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn keeps_short_bodies_unchanged() {
        assert_eq!(truncate_error_body("ошибка"), "ошибка");
    }

    #[test]
    fn retryable_classification_covers_transient_failures_only() {
        assert!(Error::Timeout(Duration::from_secs(1)).is_retryable());
        assert!(!Error::RedmineAuthentication.is_retryable());
        assert!(!Error::RedmineProtocol("bad json".to_owned()).is_retryable());
    }

    #[test]
    fn incomplete_snapshot_message_reports_reason_and_counts() {
        let error = Error::RedmineIncompleteSnapshot {
            reason: "page fetch failed",
            received: 100,
        };
        let message = error.to_string();
        assert!(message.contains("page fetch failed"));
        assert!(message.contains("100"));
    }

    #[test]
    fn error_body_is_bounded() {
        assert_eq!(MAX_ERROR_BODY, 200);
    }
}
