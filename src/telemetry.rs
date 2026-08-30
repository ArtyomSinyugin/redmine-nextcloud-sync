//! Prometheus-compatible metrics for the sync service.

use std::sync::OnceLock;

use prometheus_client::{
    encoding::{EncodeLabelSet, text::encode},
    metrics::{counter::Counter, family::Family, gauge::Gauge, histogram::Histogram},
    registry::Registry,
};

/// Metrics for one service instance.
#[derive(Debug)]
pub struct Metrics {
    pub runs_total: Family<RunKey, Counter>,
    pub last_success_timestamp_seconds: Gauge,
    pub sync_duration_seconds: Histogram,
    pub active_issues: Gauge,
    pub overdue_issues: Gauge,
    pub team_members: Gauge,
    pub issues_without_dates: Gauge,
    pub issues_invalid_date_range: Gauge,
    pub issues_unassigned: Gauge,
    pub issues_outside_team: Gauge,
    pub caldav_operations_total: Family<CalDavKey, Counter>,
    pub redmine_requests_total: Family<ResultKey, Counter>,
    pub member_active_issues: Family<MemberKey, Gauge>,
    pub member_overdue_issues: Family<MemberKey, Gauge>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct RunKey {
    pub result: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct CalDavKey {
    pub operation: String,
    pub result: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ResultKey {
    pub result: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct MemberKey {
    pub member_id: String,
}

impl Metrics {
    fn new() -> (Self, Registry) {
        let mut registry = Registry::default();
        let metrics = Self {
            runs_total: Family::default(),
            last_success_timestamp_seconds: Gauge::default(),
            sync_duration_seconds: Histogram::new([
                0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 60.0, 120.0, 300.0,
            ]),
            active_issues: Gauge::default(),
            overdue_issues: Gauge::default(),
            team_members: Gauge::default(),
            issues_without_dates: Gauge::default(),
            issues_invalid_date_range: Gauge::default(),
            issues_unassigned: Gauge::default(),
            issues_outside_team: Gauge::default(),
            caldav_operations_total: Family::default(),
            redmine_requests_total: Family::default(),
            member_active_issues: Family::default(),
            member_overdue_issues: Family::default(),
        };
        registry.register(
            "redmine_nextcloud_sync_runs_total",
            "Sync cycles finished, by result",
            metrics.runs_total.clone(),
        );
        registry.register(
            "redmine_nextcloud_last_success_timestamp_seconds",
            "Unix timestamp of the last successful sync cycle",
            metrics.last_success_timestamp_seconds.clone(),
        );
        registry.register(
            "redmine_nextcloud_sync_duration_seconds",
            "Duration of a sync cycle in seconds",
            metrics.sync_duration_seconds.clone(),
        );
        registry.register(
            "redmine_nextcloud_active_issues",
            "Active issues in the last complete snapshot",
            metrics.active_issues.clone(),
        );
        registry.register(
            "redmine_nextcloud_overdue_issues",
            "Overdue issues among active team issues",
            metrics.overdue_issues.clone(),
        );
        registry.register(
            "redmine_nextcloud_team_members",
            "Enabled team members in the configuration",
            metrics.team_members.clone(),
        );
        registry.register(
            "redmine_nextcloud_issues_without_dates",
            "Active issues without any date",
            metrics.issues_without_dates.clone(),
        );
        registry.register(
            "redmine_nextcloud_issues_invalid_date_range",
            "Active issues whose start date is after the due date",
            metrics.issues_invalid_date_range.clone(),
        );
        registry.register(
            "redmine_nextcloud_issues_unassigned",
            "Active issues without an assignee",
            metrics.issues_unassigned.clone(),
        );
        registry.register(
            "redmine_nextcloud_issues_outside_team",
            "Active issues assigned to users outside the configured team",
            metrics.issues_outside_team.clone(),
        );
        registry.register(
            "redmine_nextcloud_caldav_operations_total",
            "CalDAV write operations, by operation and result",
            metrics.caldav_operations_total.clone(),
        );
        registry.register(
            "redmine_nextcloud_redmine_requests_total",
            "Redmine HTTP requests, by result",
            metrics.redmine_requests_total.clone(),
        );
        registry.register(
            "redmine_nextcloud_member_active_issues",
            "Active issues per team member (numeric Redmine user id)",
            metrics.member_active_issues.clone(),
        );
        registry.register(
            "redmine_nextcloud_member_overdue_issues",
            "Overdue issues per team member (numeric Redmine user id)",
            metrics.member_overdue_issues.clone(),
        );
        (metrics, registry)
    }

    pub fn set_member_workloads(&self, workloads: impl IntoIterator<Item = (u64, usize, usize)>) {
        self.member_active_issues.clear();
        self.member_overdue_issues.clear();
        for (member_id, active, overdue) in workloads {
            let member_id = member_id.to_string();
            self.member_active_issues
                .get_or_create(&MemberKey {
                    member_id: member_id.clone(),
                })
                .set(i64::try_from(active).unwrap_or(i64::MAX));
            self.member_overdue_issues
                .get_or_create(&MemberKey { member_id })
                .set(i64::try_from(overdue).unwrap_or(i64::MAX));
        }
    }
}

struct Global {
    metrics: Metrics,
    registry: Registry,
}

fn global() -> &'static Global {
    static GLOBAL: OnceLock<Global> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        let (metrics, registry) = Metrics::new();
        Global { metrics, registry }
    })
}

/// Returns the process-wide metrics state, initializing it on first use.
#[must_use]
pub fn global_metrics() -> &'static Metrics {
    &global().metrics
}

/// Renders all metrics in the Prometheus text exposition format.
#[must_use]
pub fn encode_metrics() -> String {
    let mut buffer = String::new();
    // Writing to a `String` cannot fail, so this always succeeds.
    let _ = encode(&mut buffer, &global().registry);
    buffer
}

pub fn record_caldav(operation: &str, succeeded: bool) {
    global_metrics()
        .caldav_operations_total
        .get_or_create(&CalDavKey {
            operation: operation.to_owned(),
            result: if succeeded { "success" } else { "failure" }.to_owned(),
        })
        .inc();
}

pub fn record_redmine(succeeded: bool) {
    global_metrics()
        .redmine_requests_total
        .get_or_create(&ResultKey {
            result: if succeeded { "success" } else { "failure" }.to_owned(),
        })
        .inc();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_registered_metrics() {
        global_metrics().active_issues.set(7);
        let output = encode_metrics();
        assert!(output.contains("redmine_nextcloud_active_issues 7"));
    }

    #[test]
    fn removed_members_do_not_leave_stale_series() {
        let (metrics, registry) = Metrics::new();
        metrics.set_member_workloads([(17, 3, 1), (24, 1, 0)]);
        metrics.set_member_workloads([(24, 2, 0)]);
        let mut output = String::new();
        encode(&mut output, &registry).expect("encode");
        assert!(!output.contains("member_id=\"17\""));
        assert!(output.contains("member_id=\"24\""));
    }
}
