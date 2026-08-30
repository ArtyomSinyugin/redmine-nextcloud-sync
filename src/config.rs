use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use chrono_tz::Tz;
use serde::Deserialize;
use thiserror::Error;
use url::Url;

const MAX_PAGE_SIZE: u16 = 100;
const DEFAULT_CALENDAR_DAYS_AHEAD: u16 = 30;
const MAX_CALENDAR_DAYS_AHEAD: u16 = 366;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub service: ServiceConfig,
    pub redmine: RedmineConfig,
    pub nextcloud: NextcloudConfig,
    #[serde(default)]
    pub colors: ColorsConfig,
    pub team: TeamConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub source_id: String,
    pub timezone: Tz,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_seconds: u64,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_seconds: u64,
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout_seconds: u64,
    #[serde(default = "default_max_parallel_requests")]
    pub max_parallel_requests: usize,
    #[serde(default = "default_state_path")]
    pub state_path: PathBuf,
    #[serde(default = "default_listen_address")]
    pub listen_address: String,
    /// Number of future days (beyond today) rendered as mutable member-day rows.
    #[serde(default = "default_calendar_days_ahead")]
    pub calendar_days_ahead: u16,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub development_allow_http: bool,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedmineConfig {
    pub base_url: Url,
    pub api_key_env: String,
    #[serde(default)]
    pub project_ids: Vec<u64>,
    pub in_progress_status_ids: Vec<u64>,
    /// Displayed in the calendar but excluded from WIP, load and overdue.
    #[serde(default)]
    pub additional_calendar_status_ids: Vec<u64>,
    #[serde(default = "default_page_size")]
    pub page_size: u16,
}

impl RedmineConfig {
    /// The union of workload and display-only status ids, in configuration order.
    pub fn tracked_status_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.in_progress_status_ids
            .iter()
            .chain(&self.additional_calendar_status_ids)
            .copied()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NextcloudConfig {
    pub calendar_url: Url,
    pub username: String,
    pub app_password_env: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamConfig {
    pub members: Vec<TeamMemberConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamMemberConfig {
    pub redmine_user_id: u64,
    pub display_name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ColorsConfig {
    pub free: String,
    pub low: String,
    pub normal: String,
    pub high: String,
    pub overdue: String,
}

impl Default for ColorsConfig {
    fn default() -> Self {
        Self {
            free: "#607D8B".to_owned(),
            low: "#43A047".to_owned(),
            normal: "#F9A825".to_owned(),
            high: "#E53935".to_owned(),
            overdue: "#000000".to_owned(),
        }
    }
}

pub trait Environment {
    fn value(&self, name: &str) -> Option<OsString>;
}

#[derive(Debug, Clone, Copy)]
pub struct ProcessEnvironment;

impl Environment for ProcessEnvironment {
    fn value(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }
}

impl Config {
    /// Load TOML and validate all checks that do not depend on the host runtime.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read, TOML cannot be parsed, or a
    /// static configuration invariant is violated.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let contents = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config: Self = toml::from_str(&contents)?;
        config.validate()?;
        Ok(config)
    }

    /// Enabled and disabled team members in the domain representation.
    #[must_use]
    pub fn team_members(&self) -> Vec<crate::domain::TeamMember> {
        self.team
            .members
            .iter()
            .map(|member| crate::domain::TeamMember {
                redmine_user_id: member.redmine_user_id,
                display_name: member.display_name.clone(),
                enabled: member.enabled,
            })
            .collect()
    }

    /// Configured calendar color palette.
    #[must_use]
    pub fn color_palette(&self) -> crate::calendar::ColorPalette {
        crate::calendar::ColorPalette {
            free: self.colors.free.clone(),
            low: self.colors.low.clone(),
            normal: self.colors.normal.clone(),
            high: self.colors.high.clone(),
            overdue: self.colors.overdue.clone(),
        }
    }

    /// Validate configuration values that do not require host access.
    ///
    /// # Errors
    ///
    /// Returns an error when a value is unsafe, malformed, duplicated, or outside
    /// the supported range.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_source_id(&self.service.source_id)?;
        validate_positive(
            "service.poll_interval_seconds",
            self.service.poll_interval_seconds,
        )?;
        validate_positive(
            "service.request_timeout_seconds",
            self.service.request_timeout_seconds,
        )?;
        validate_positive(
            "service.shutdown_timeout_seconds",
            self.service.shutdown_timeout_seconds,
        )?;
        if self.service.max_parallel_requests == 0 {
            return Err(validation(
                "service.max_parallel_requests must be greater than zero",
            ));
        }
        self.service
            .listen_address
            .parse::<std::net::SocketAddr>()
            .map_err(|error| validation(format!("invalid service.listen_address: {error}")))?;

        validate_http_url(
            "redmine.base_url",
            &self.redmine.base_url,
            self.service.development_allow_http,
        )?;
        if self.redmine.base_url.query().is_some() || self.redmine.base_url.fragment().is_some() {
            return Err(validation(
                "redmine.base_url must not contain a query or fragment",
            ));
        }
        validate_http_url(
            "nextcloud.calendar_url",
            &self.nextcloud.calendar_url,
            self.service.development_allow_http,
        )?;
        if !self.nextcloud.calendar_url.path().ends_with('/') {
            return Err(validation("nextcloud.calendar_url must end with '/'"));
        }
        validate_status_ids(
            "in_progress_status_ids",
            &self.redmine.in_progress_status_ids,
            true,
        )?;
        validate_status_ids(
            "additional_calendar_status_ids",
            &self.redmine.additional_calendar_status_ids,
            false,
        )?;
        let additional: HashSet<u64> = self
            .redmine
            .additional_calendar_status_ids
            .iter()
            .copied()
            .collect();
        for id in &self.redmine.in_progress_status_ids {
            if additional.contains(id) {
                return Err(validation(format!(
                    "redmine status id {id} is present in both in_progress_status_ids and additional_calendar_status_ids"
                )));
            }
        }
        if self.service.calendar_days_ahead > MAX_CALENDAR_DAYS_AHEAD {
            return Err(validation(format!(
                "service.calendar_days_ahead must be between 0 and {MAX_CALENDAR_DAYS_AHEAD}"
            )));
        }
        if !(1..=MAX_PAGE_SIZE).contains(&self.redmine.page_size) {
            return Err(validation(format!(
                "redmine.page_size must be between 1 and {MAX_PAGE_SIZE}",
            )));
        }
        validate_env_name("redmine.api_key_env", &self.redmine.api_key_env)?;
        validate_env_name(
            "nextcloud.app_password_env",
            &self.nextcloud.app_password_env,
        )?;
        if self.nextcloud.username.trim().is_empty() {
            return Err(validation("nextcloud.username must not be empty"));
        }

        let mut member_ids = HashSet::new();
        for member in &self.team.members {
            if !member_ids.insert(member.redmine_user_id) {
                return Err(validation(format!(
                    "duplicate team member id {}",
                    member.redmine_user_id
                )));
            }
            if member.display_name.trim().is_empty() {
                return Err(validation(format!(
                    "display name for team member {} must not be empty",
                    member.redmine_user_id
                )));
            }
        }

        for (name, value) in self.colors.values() {
            validate_color(name, value)?;
        }
        Ok(())
    }

    /// Validate secrets and filesystem paths without exposing secret values.
    ///
    /// # Errors
    ///
    /// Returns an error when a required secret is absent or a configured runtime
    /// path is inaccessible.
    pub fn validate_runtime(&self) -> Result<(), ConfigError> {
        self.validate_runtime_with(&ProcessEnvironment)
    }

    /// Validate host-dependent settings using an injected environment provider.
    ///
    /// # Errors
    ///
    /// Returns an error when a required secret is absent or a configured runtime
    /// path is inaccessible.
    pub fn validate_runtime_with(&self, environment: &impl Environment) -> Result<(), ConfigError> {
        require_secret(environment, &self.redmine.api_key_env)?;
        require_secret(environment, &self.nextcloud.app_password_env)?;

        if let Some(ca_file) = &self.service.ca_file {
            let metadata = fs::metadata(ca_file).map_err(|source| ConfigError::CaFile {
                path: ca_file.clone(),
                source,
            })?;
            if !metadata.is_file() {
                return Err(validation(format!(
                    "CA path {} is not a file",
                    ca_file.display()
                )));
            }
        }
        Ok(())
    }
}

impl ColorsConfig {
    fn values(&self) -> [(&'static str, &str); 5] {
        [
            ("colors.free", &self.free),
            ("colors.low", &self.low),
            ("colors.normal", &self.normal),
            ("colors.high", &self.high),
            ("colors.overdue", &self.overdue),
        ]
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read configuration {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid TOML configuration: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid configuration: {0}")]
    Validation(String),
    #[error("cannot access CA file {path}: {source}")]
    CaFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn validate_source_id(source_id: &str) -> Result<(), ConfigError> {
    if source_id.is_empty()
        || !source_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(validation("service.source_id must match [a-z0-9-]+"));
    }
    Ok(())
}

fn validate_status_ids(
    field: &str,
    ids: &[u64],
    must_be_nonempty: bool,
) -> Result<(), ConfigError> {
    if must_be_nonempty && ids.is_empty() {
        return Err(validation(format!("redmine.{field} must not be empty")));
    }
    let mut seen = HashSet::new();
    for id in ids {
        if *id == 0 || !seen.insert(*id) {
            return Err(validation(format!(
                "redmine.{field} must contain unique non-zero ids"
            )));
        }
    }
    Ok(())
}

fn validate_positive(name: &str, value: u64) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(validation(format!("{name} must be greater than zero")));
    }
    Ok(())
}

fn validate_http_url(name: &str, url: &Url, allow_http: bool) -> Result<(), ConfigError> {
    let valid_scheme = url.scheme() == "https" || (allow_http && url.scheme() == "http");
    if !valid_scheme {
        return Err(validation(format!(
            "{name} must use HTTPS (HTTP is allowed only in development mode)"
        )));
    }
    if url.host_str().is_none() || url.cannot_be_a_base() {
        return Err(validation(format!("{name} must be an absolute URL")));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(validation(format!("{name} must not contain credentials")));
    }
    Ok(())
}

fn validate_env_name(name: &str, value: &str) -> Result<(), ConfigError> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(validation(format!(
            "{name} must contain only A-Z, 0-9 and underscore"
        )));
    }
    Ok(())
}

fn validate_color(name: &str, color: &str) -> Result<(), ConfigError> {
    let valid = color.len() == 7
        && color.starts_with('#')
        && color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit);
    if !valid {
        return Err(validation(format!("{name} must have #RRGGBB format")));
    }
    Ok(())
}

fn require_secret(environment: &impl Environment, name: &str) -> Result<(), ConfigError> {
    let present = environment
        .value(name)
        .is_some_and(|value| !value.is_empty());
    if !present {
        return Err(validation(format!(
            "required secret environment variable {name} is missing or empty"
        )));
    }
    Ok(())
}

fn validation(message: impl Into<String>) -> ConfigError {
    ConfigError::Validation(message.into())
}

const fn default_poll_interval() -> u64 {
    120
}

const fn default_request_timeout() -> u64 {
    20
}

const fn default_shutdown_timeout() -> u64 {
    45
}

const fn default_max_parallel_requests() -> usize {
    4
}

const fn default_calendar_days_ahead() -> u16 {
    DEFAULT_CALENDAR_DAYS_AHEAD
}

fn default_state_path() -> PathBuf {
    PathBuf::from("/var/lib/redmine-nextcloud-sync/state.sqlite3")
}

fn default_listen_address() -> String {
    "127.0.0.1:9187".to_owned()
}

const fn default_page_size() -> u16 {
    100
}

const fn default_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, ffi::OsString};

    use tempfile::tempdir;

    use super::*;

    struct TestEnvironment(HashMap<String, OsString>);

    impl Environment for TestEnvironment {
        fn value(&self, name: &str) -> Option<OsString> {
            self.0.get(name).cloned()
        }
    }

    fn valid_toml(state_path: &Path) -> String {
        format!(
            r#"
[service]
source_id = "alt-orchestra"
timezone = "Europe/Moscow"
state_path = "{}"

[redmine]
base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]

[nextcloud]
calendar_url = "https://cloud.example.test/remote.php/dav/calendars/redmine-sync/team/"
username = "redmine-sync"
app_password_env = "NEXTCLOUD_APP_PASSWORD"

[[team.members]]
redmine_user_id = 17
display_name = "Иван Иванов"
"#,
            state_path.display()
        )
    }

    fn parse(state_path: &Path) -> Config {
        toml::from_str(&valid_toml(state_path)).expect("test configuration must parse")
    }

    #[test]
    fn defaults_match_the_specification() {
        let temp = tempdir().expect("temporary directory must be created");
        let config = parse(&temp.path().join("state.sqlite3"));

        assert_eq!(config.service.poll_interval_seconds, 120);
        assert_eq!(config.service.request_timeout_seconds, 20);
        assert_eq!(config.service.shutdown_timeout_seconds, 45);
        assert_eq!(config.service.max_parallel_requests, 4);
        assert_eq!(config.service.calendar_days_ahead, 30);
        assert_eq!(config.redmine.page_size, 100);
        assert_eq!(config.colors.free, "#607D8B");
        assert!(config.team.members[0].enabled);
        assert!(!config.service.development_allow_http);
    }

    #[test]
    fn calendar_days_ahead_validation() {
        let temp = tempdir().expect("temporary directory must be created");
        let base = valid_toml(&temp.path().join("state.sqlite3"));

        for (value, valid) in [(0u16, true), (30, true), (366, true), (367, false)] {
            // The field belongs to [service]; insert it under the section header.
            let source = base.replace(
                "timezone = \"Europe/Moscow\"",
                &format!("timezone = \"Europe/Moscow\"\ncalendar_days_ahead = {value}"),
            );
            let config: Config = toml::from_str(&source).expect("configuration parses");
            if valid {
                assert!(
                    config.validate().is_ok(),
                    "case {value}: expected valid configuration"
                );
            } else {
                assert!(
                    matches!(config.validate(), Err(ConfigError::Validation(_))),
                    "case {value}: expected invalid configuration"
                );
            }
        }
    }

    #[test]
    fn additional_calendar_status_ids_table_driven() {
        struct Case<'a> {
            name: &'a str,
            redmine: &'a str,
            invalid: bool,
        }

        let temp = tempdir().expect("temporary directory must be created");
        let base = valid_toml(&temp.path().join("state.sqlite3"));

        let cases = [
            // Field absent -> defaults to empty and keeps the old coverage.
            Case {
                name: "absent field",
                redmine: r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]"#,
                invalid: false,
            },
            Case {
                name: "empty list",
                redmine: r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]
additional_calendar_status_ids = []"#,
                invalid: false,
            },
            Case {
                name: "one id",
                redmine: r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]
additional_calendar_status_ids = [1]"#,
                invalid: false,
            },
            Case {
                name: "duplicate in progress",
                redmine: r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3, 3]"#,
                invalid: true,
            },
            Case {
                name: "duplicate additional",
                redmine: r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]
additional_calendar_status_ids = [1, 1]"#,
                invalid: true,
            },
            Case {
                name: "overlap between lists",
                redmine: r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]
additional_calendar_status_ids = [3]"#,
                invalid: true,
            },
            Case {
                name: "zero id",
                redmine: r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]
additional_calendar_status_ids = [0]"#,
                invalid: true,
            },
        ];

        for case in cases {
            let source = base.replace(
                r#"base_url = "https://redmine.example.test"
api_key_env = "REDMINE_API_KEY"
project_ids = [12]
in_progress_status_ids = [3]"#,
                case.redmine,
            );
            let config: Config = toml::from_str(&source).expect("configuration parses");
            if case.invalid {
                assert!(
                    matches!(config.validate(), Err(ConfigError::Validation(_))),
                    "case {}: expected invalid configuration",
                    case.name
                );
            } else {
                config
                    .validate()
                    .unwrap_or_else(|error| panic!("case {}: unexpected error {error}", case.name));
            }
        }
    }

    #[test]
    fn tracked_status_ids_is_the_union_of_both_lists() {
        let temp = tempdir().expect("temporary directory must be created");
        let source = valid_toml(&temp.path().join("state.sqlite3")).replace(
            "in_progress_status_ids = [3]",
            "in_progress_status_ids = [3]\nadditional_calendar_status_ids = [1, 4]",
        );
        let config: Config = toml::from_str(&source).expect("configuration parses");

        assert_eq!(
            config.redmine.tracked_status_ids().collect::<Vec<_>>(),
            vec![3, 1, 4]
        );
    }

    #[test]
    fn rejects_duplicate_member_ids() {
        let temp = tempdir().expect("temporary directory must be created");
        let mut source = valid_toml(&temp.path().join("state.sqlite3"));
        source.push_str(
            r#"
[[team.members]]
redmine_user_id = 17
display_name = "Duplicate"
"#,
        );
        let config: Config = toml::from_str(&source).expect("test configuration must parse");

        assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn rejects_http_without_explicit_development_mode() {
        let temp = tempdir().expect("temporary directory must be created");
        let source = valid_toml(&temp.path().join("state.sqlite3")).replace(
            "https://redmine.example.test",
            "http://redmine.example.test",
        );
        let config: Config = toml::from_str(&source).expect("test configuration must parse");

        assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn rejects_credentials_embedded_in_url() {
        let temp = tempdir().expect("temporary directory must be created");
        let source = valid_toml(&temp.path().join("state.sqlite3")).replace(
            "https://redmine.example.test",
            "https://user:secret@redmine.example.test",
        );
        let config: Config = toml::from_str(&source).expect("test configuration must parse");

        assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn rejects_redmine_query_and_fragment() {
        let temp = tempdir().expect("temporary directory must be created");
        for suffix in ["?key=value", "#fragment"] {
            let source = valid_toml(&temp.path().join("state.sqlite3")).replace(
                "https://redmine.example.test",
                &format!("https://redmine.example.test{suffix}"),
            );
            let config: Config = toml::from_str(&source).expect("configuration parses");
            assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));
        }
    }

    #[test]
    fn validates_runtime_without_reading_secrets_into_config() {
        let temp = tempdir().expect("temporary directory must be created");
        let config = parse(&temp.path().join("state.sqlite3"));
        config.validate().expect("configuration must be valid");
        let environment = TestEnvironment(HashMap::from([
            (
                "REDMINE_API_KEY".to_owned(),
                OsString::from("redmine-secret"),
            ),
            (
                "NEXTCLOUD_APP_PASSWORD".to_owned(),
                OsString::from("nextcloud-secret"),
            ),
        ]));

        config
            .validate_runtime_with(&environment)
            .expect("runtime configuration must be valid");
    }

    #[test]
    fn rejects_missing_secret() {
        let temp = tempdir().expect("temporary directory must be created");
        let config = parse(&temp.path().join("state.sqlite3"));
        let environment = TestEnvironment(HashMap::new());

        assert!(matches!(
            config.validate_runtime_with(&environment),
            Err(ConfigError::Validation(_))
        ));
    }
}
