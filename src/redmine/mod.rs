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
}
