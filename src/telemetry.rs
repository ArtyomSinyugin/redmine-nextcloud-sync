//! Prometheus-compatible metrics for the sync service.

use std::sync::OnceLock;

use prometheus::{Encoder, Histogram, IntCounterVec, IntGauge, IntGaugeVec, TextEncoder};

/// Metrics registry for one service instance.
#[derive(Debug)]
pub struct Metrics {
    pub runs_total: IntCounterVec,
    pub last_success_timestamp_seconds: IntGauge,
    pub sync_duration_seconds: Histogram,
    pub active_issues: IntGauge,
    pub overdue_issues: IntGauge,
    pub team_members: IntGauge,
    pub issues_without_dates: IntGauge,
    pub issues_invalid_date_range: IntGauge,
    pub issues_unassigned: IntGauge,
    pub issues_outside_team: IntGauge,
    pub caldav_operations_total: IntCounterVec,
    pub redmine_requests_total: IntCounterVec,
    pub member_active_issues: IntGaugeVec,
    pub member_overdue_issues: IntGaugeVec,
}

impl Default for Metrics {
    fn default() -> Self {
        let runs_total = prometheus::register_int_counter_vec!(
            "redmine_nextcloud_sync_runs_total",
            "Sync cycles finished, by result",
            &["result"],
        )
        .expect("metric name is unique");

        let last_success_timestamp_seconds = prometheus::register_int_gauge!(
            "redmine_nextcloud_last_success_timestamp_seconds",
            "Unix timestamp of the last successful sync cycle"
        )
        .expect("metric name is unique");

        let sync_duration_seconds = prometheus::register_histogram!(
            "redmine_nextcloud_sync_duration_seconds",
            "Duration of a sync cycle in seconds",
            vec![0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 60.0, 120.0, 300.0,]
        )
        .expect("metric name is unique");

        let active_issues = prometheus::register_int_gauge!(
            "redmine_nextcloud_active_issues",
            "Active issues in the last complete snapshot"
        )
        .expect("metric name is unique");

        let overdue_issues = prometheus::register_int_gauge!(
            "redmine_nextcloud_overdue_issues",
            "Overdue issues among active team issues"
        )
        .expect("metric name is unique");

        let team_members = prometheus::register_int_gauge!(
            "redmine_nextcloud_team_members",
            "Enabled team members in the configuration"
        )
        .expect("metric name is unique");

        let issues_without_dates = prometheus::register_int_gauge!(
            "redmine_nextcloud_issues_without_dates",
            "Active issues without any date"
        )
        .expect("metric name is unique");

        let issues_invalid_date_range = prometheus::register_int_gauge!(
            "redmine_nextcloud_issues_invalid_date_range",
            "Active issues whose start date is after the due date"
        )
        .expect("metric name is unique");

        let issues_unassigned = prometheus::register_int_gauge!(
            "redmine_nextcloud_issues_unassigned",
            "Active issues without an assignee"
        )
        .expect("metric name is unique");

        let issues_outside_team = prometheus::register_int_gauge!(
            "redmine_nextcloud_issues_outside_team",
            "Active issues assigned to users outside the configured team"
        )
        .expect("metric name is unique");

        let caldav_operations_total = prometheus::register_int_counter_vec!(
            "redmine_nextcloud_caldav_operations_total",
            "CalDAV write operations, by operation and result",
            &["operation", "result"],
        )
        .expect("metric name is unique");

        let redmine_requests_total = prometheus::register_int_counter_vec!(
            "redmine_nextcloud_redmine_requests_total",
            "Redmine HTTP requests, by result",
            &["result"],
        )
        .expect("metric name is unique");

        let member_active_issues = prometheus::register_int_gauge_vec!(
            "redmine_nextcloud_member_active_issues",
            "Active issues per team member (numeric Redmine user id)",
            &["member_id"],
        )
        .expect("metric name is unique");

        let member_overdue_issues = prometheus::register_int_gauge_vec!(
            "redmine_nextcloud_member_overdue_issues",
            "Overdue issues per team member (numeric Redmine user id)",
            &["member_id"],
        )
        .expect("metric name is unique");

        Self {
            runs_total,
            last_success_timestamp_seconds,
            sync_duration_seconds,
            active_issues,
            overdue_issues,
            team_members,
            issues_without_dates,
            issues_invalid_date_range,
            issues_unassigned,
            issues_outside_team,
            caldav_operations_total,
            redmine_requests_total,
            member_active_issues,
            member_overdue_issues,
        }
    }
}

/// Returns the process-wide metrics registry, initializing it on first use.
#[must_use]
pub fn global_metrics() -> &'static Metrics {
    static METRICS: OnceLock<Metrics> = OnceLock::new();
    METRICS.get_or_init(Metrics::default)
}

pub fn record_caldav(operation: &str, succeeded: bool) {
    global_metrics()
        .caldav_operations_total
        .with_label_values(&[operation, if succeeded { "success" } else { "failure" }])
        .inc();
}

pub fn record_redmine(succeeded: bool) {
    global_metrics()
        .redmine_requests_total
        .with_label_values(&[if succeeded { "success" } else { "failure" }])
        .inc();
}

/// Renders all registered collectors in the Prometheus text exposition format.
///
/// # Errors
///
/// Returns an error when encoding fails (practically impossible for the text
/// encoder, but kept typed for future formats).
pub fn encode_metrics() -> Result<String, prometheus::Error> {
    let encoder = TextEncoder::new();
    let metric_families = prometheus::gather();
    let mut buffer = Vec::new();
    encoder.encode(&metric_families, &mut buffer)?;
    String::from_utf8(buffer).map_err(|_| {
        // The text encoder always emits valid UTF-8; keep the error typed.
        prometheus::Error::Msg("encoded metrics are not valid UTF-8".to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_registered_metrics() {
        global_metrics().active_issues.set(7);
        let output = encode_metrics().expect("encode");
        assert!(output.contains("redmine_nextcloud_active_issues 7"));
    }
}
