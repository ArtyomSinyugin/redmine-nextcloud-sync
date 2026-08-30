use thiserror::Error;
use url::ParseError;

use crate::{config::ConfigError, state::StateError};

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
    #[error("server did not return an entity tag for {resource}: a missing ETag cannot be stored")]
    MissingEntityTag { resource: String },
    #[error(
        "caldav conflict: remote object {name} is owned by another source or integration; refusing to modify it"
    )]
    OwnershipConflict { name: String },
    #[error("caldav conflict: {0}")]
    CalDavConflict(String),
    #[error("generated calendar payload is invalid: {0}")]
    CalendarPayload(String),
    #[error("service error: {0}")]
    Service(String),
    #[error(
        "local calendar date changed from {expected} to {actual}; skipping writes for this cycle"
    )]
    CalendarDateRolledOver { expected: String, actual: String },
    #[error(transparent)]
    StateDatabase(#[from] StateError),
    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] ParseError),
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
    fn incomplete_snapshot_message_reports_reason_and_counts() {
        let error = Error::RedmineIncompleteSnapshot {
            reason: "page fetch failed",
            received: 100,
        };
        let message = error.to_string();
        assert!(message.contains("page fetch failed"));
        assert!(message.contains("100"));
    }
}
