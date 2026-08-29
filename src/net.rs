use std::{path::Path, time::Duration};

use reqwest::{Certificate, StatusCode, header::HeaderMap};

use crate::{config::ConfigError, error::Error};

const BACKOFF_STEPS: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

pub(crate) fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

pub(crate) async fn sleep_before_retry(failed_attempt: u32, headers: &HeaderMap) {
    let delay = retry_after(headers).unwrap_or_else(|| jittered_backoff(failed_attempt));
    tokio::time::sleep(delay).await;
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let deadline = httpdate::parse_http_date(value).ok()?;
    Some(
        deadline
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default(),
    )
}

fn jittered_backoff(failed_attempt: u32) -> Duration {
    let index = usize::try_from(failed_attempt.saturating_sub(1))
        .unwrap_or(usize::MAX)
        .min(BACKOFF_STEPS.len() - 1);
    let base_millis = u64::try_from(BACKOFF_STEPS[index].as_millis()).unwrap_or(u64::MAX);
    let half = base_millis / 2;
    Duration::from_millis(half + rand::random_range(0..=half))
}

pub(crate) fn load_ca_certs(ca_file: &Path) -> Result<Vec<Certificate>, Error> {
    let pem = std::fs::read(ca_file).map_err(|source| ConfigError::CaFile {
        path: ca_file.to_path_buf(),
        source,
    })?;
    Certificate::from_pem_bundle(&pem).map_err(|source| {
        ConfigError::Validation(format!(
            "CA file {} does not contain a valid PEM certificate bundle: {source}",
            ca_file.display()
        ))
        .into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_retry_after_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "12".parse().expect("header"));
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(12)));
    }

    #[test]
    fn backoff_is_capped() {
        assert!(jittered_backoff(100) <= Duration::from_secs(4));
        assert!(jittered_backoff(100) >= Duration::from_secs(2));
    }
}
