mod client;
mod models;

pub use client::Client;
pub use models::{IssueDto, IssueStatusDto, IssuesResponse};

/// Returns a base URL whose path is always treated as a directory by `Url::join`.
#[must_use]
pub fn normalize_base_url(base: &url::Url) -> url::Url {
    let mut normalized = base.clone();
    if !normalized.path().ends_with('/') {
        let path = format!("{}/", normalized.path());
        normalized.set_path(&path);
    }
    normalized
}

/// Builds the canonical issue URL from a (already normalized) base URL.
///
/// # Panics
///
/// Panics if `base` is not an absolute URL; all call sites pass URLs parsed
/// and validated from configuration, so this cannot happen in practice.
#[must_use]
pub fn issue_url(base: &url::Url, issue_id: u64) -> url::Url {
    // The caller passes an already-normalized base URL (trailing slash), so
    // `join` resolves the relative reference against it without dropping a path
    // segment. Re-parsing the result would only mask a regression in that
    // contract.
    base.join(&format!("issues/{issue_id}"))
        .expect("base URL is absolute")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_root_and_deployment_subpaths() {
        for (base, expected) in [
            ("https://example.test", "https://example.test/issues.json"),
            ("https://example.test/", "https://example.test/issues.json"),
            (
                "https://example.test/redmine",
                "https://example.test/redmine/issues.json",
            ),
            (
                "https://example.test/redmine/",
                "https://example.test/redmine/issues.json",
            ),
        ] {
            let normalized = normalize_base_url(&base.parse().expect("URL"));
            assert_eq!(
                normalized.join("issues.json").expect("join").as_str(),
                expected
            );
            assert_eq!(
                normalized.join("issue_statuses.json").expect("join").path(),
                format!("{}issue_statuses.json", normalized.path())
            );
        }
    }

    #[test]
    fn builds_issue_urls_for_root_and_subpath_bases() {
        for base in [
            "https://myredmine.ru",
            "https://myredmine.ru/",
            "https://host.example/redmine",
            "https://host.example/redmine/",
        ] {
            let normalized = normalize_base_url(&base.parse().expect("URL"));
            assert_eq!(
                issue_url(&normalized, 4352),
                normalized.join("issues/4352").expect("join")
            );
        }
    }
}
