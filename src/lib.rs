#![forbid(unsafe_code)]
// "CalDAV" is an acronym that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

/// Shared client construction for CLI one-shots and the daemon.
pub mod bootstrap {
    use crate::{
        config::Config, nextcloud::caldav::CalDavClient, redmine::Client as RedmineClient,
    };
    use anyhow::{Context, Result};

    /// Reads a secret from the environment (never logs its value).
    ///
    /// # Errors
    ///
    /// Returns an error when the variable is not set.
    pub fn read_secret(env_name: &str) -> Result<String> {
        std::env::var(env_name)
            .with_context(|| format!("environment variable {env_name} is not set"))
    }

    /// Builds the Redmine API client from configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the API key variable is missing or the client
    /// cannot be constructed.
    pub fn redmine_client(config: &Config) -> Result<RedmineClient> {
        let api_key = read_secret(&config.redmine.api_key_env)?;
        Ok(RedmineClient::new(
            &config.redmine,
            api_key,
            std::time::Duration::from_secs(config.service.request_timeout_seconds),
            config.service.max_parallel_requests,
            config.service.ca_file.as_deref(),
        )?)
    }

    /// Builds the `CalDAV` client from configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the app password variable is missing or the
    /// client cannot be constructed.
    pub fn caldav_client(config: &Config) -> Result<CalDavClient> {
        let app_password = read_secret(&config.nextcloud.app_password_env)?;
        Ok(CalDavClient::new(
            &config.nextcloud,
            &config.service,
            &app_password,
            std::time::Duration::from_secs(config.service.request_timeout_seconds),
            config.service.ca_file.as_deref(),
        )?)
    }
}

pub mod calendar;
pub mod config;
pub mod daemon;
pub mod domain;
pub mod error;
pub mod http;
mod net;
pub mod nextcloud;
pub mod redmine;
pub mod state;
pub mod sync;
pub mod telemetry;
