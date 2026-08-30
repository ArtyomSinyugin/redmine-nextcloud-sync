//! Shared fixtures and builders for the integration test suite.
#![allow(dead_code)]

use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use redmine_nextcloud_sync::{
    calendar::ColorPalette,
    config::{NextcloudConfig, RedmineConfig, ServiceConfig},
    domain::{Issue, Reference, TeamMember},
    nextcloud::caldav::CalDavClient,
    sync::{Clock, RunParams},
};
use url::Url;

pub const SOURCE: &str = "alt-orchestra";
/// Basic Auth header for `redmine-sync:test-password` (caldav tests).
pub const CALDAV_AUTH: &str = "Basic cmVkbWluZS1zeW5jOnRlc3QtcGFzc3dvcmQ=";

pub struct OwnedRunParams {
    pub source_id: String,
    /// Normalized Redmine base URL (trailing slash).
    pub redmine_base_url: Url,
    pub issues: Vec<Issue>,
    pub team: Vec<TeamMember>,
    pub in_progress_status_ids: Vec<u64>,
    pub additional_calendar_status_ids: Vec<u64>,
    pub today: NaiveDate,
    pub calendar_days_ahead: u16,
    pub timezone: chrono_tz::Tz,
    pub colors: ColorPalette,
    pub dtstamp: chrono::DateTime<Utc>,
    /// The wall clock behind the midnight guard.
    pub clock: Box<dyn Clock + Send + Sync>,
}

impl OwnedRunParams {
    pub fn borrow(&self) -> RunParams<'_> {
        RunParams {
            source_id: &self.source_id,
            redmine_base_url: &self.redmine_base_url,
            issues: &self.issues,
            team: &self.team,
            in_progress_status_ids: &self.in_progress_status_ids,
            additional_calendar_status_ids: &self.additional_calendar_status_ids,
            today: self.today,
            calendar_days_ahead: self.calendar_days_ahead,
            timezone: self.timezone,
            colors: &self.colors,
            dtstamp: self.dtstamp,
            clock: self.clock.as_ref(),
        }
    }
}

/// A frozen test clock: always returns the same instant, so every midnight-
/// guard check of a cycle sees the same local date.
#[derive(Debug)]
pub struct FrozenClock {
    now: chrono::DateTime<Utc>,
}

impl FrozenClock {
    /// Creates a clock fixed at `now`.
    #[must_use]
    pub fn new(now: chrono::DateTime<Utc>) -> Self {
        Self { now }
    }
}

impl Clock for FrozenClock {
    fn now(&self) -> chrono::DateTime<Utc> {
        self.now
    }
}

/// A stepping test clock: starts at `now` and advances one day per read, so
/// tests can pin "plan built at T, apply after the date has rolled over".
#[derive(Debug)]
pub struct SteppingClock {
    now: std::sync::Mutex<chrono::DateTime<Utc>>,
}

impl SteppingClock {
    /// Creates a clock starting at `now` that advances one day per read.
    #[must_use]
    pub fn new(now: chrono::DateTime<Utc>) -> Self {
        Self {
            now: std::sync::Mutex::new(now),
        }
    }
}

impl Clock for SteppingClock {
    fn now(&self) -> chrono::DateTime<Utc> {
        let mut current = self.now.lock().expect("clock is not poisoned");
        *current += chrono::Duration::days(1);
        *current
    }
}

/// Reassembles RFC 5545 folded lines so content assertions survive folding.
pub fn unfold_ics(ics: &str) -> String {
    let mut logical = String::new();
    for line in ics.lines() {
        if line.starts_with([' ', '\t']) && !logical.is_empty() {
            logical.push_str(&line[1..]);
        } else {
            if !logical.is_empty() {
                logical.push('\n');
            }
            logical.push_str(line);
        }
    }
    logical
}

/// The default test clock: frozen at the real current time (the midnight guard
/// therefore passes for a `today` taken from it).
pub fn system_clock() -> Box<dyn Clock + Send + Sync> {
    Box::new(redmine_nextcloud_sync::sync::SystemClock)
}

pub fn service_config() -> ServiceConfig {
    ServiceConfig {
        source_id: SOURCE.to_owned(),
        timezone: chrono_tz::Tz::Europe__Moscow,
        poll_interval_seconds: 120,
        request_timeout_seconds: 20,
        shutdown_timeout_seconds: 45,
        max_parallel_requests: 4,
        calendar_days_ahead: 30,
        state_path: std::path::PathBuf::from("/tmp/state.sqlite3"),
        listen_address: "127.0.0.1:9187".to_owned(),
        dry_run: false,
        development_allow_http: true,
        ca_file: None,
    }
}

pub fn nextcloud_config(server_url: &str) -> NextcloudConfig {
    NextcloudConfig {
        calendar_url: Url::parse(&format!(
            "{server_url}/remote.php/dav/calendars/redmine-sync/team/"
        ))
        .expect("valid URL"),
        username: "redmine-sync".to_owned(),
        app_password_env: "NEXTCLOUD_APP_PASSWORD".to_owned(),
    }
}

pub fn redmine_config(server_url: &str) -> RedmineConfig {
    RedmineConfig {
        base_url: format!("{server_url}/").parse().expect("valid URL"),
        api_key_env: "REDMINE_API_KEY".to_owned(),
        project_ids: vec![12],
        in_progress_status_ids: vec![3],
        additional_calendar_status_ids: Vec::new(),
        page_size: 100,
    }
}

/// CalDAV client authenticated with `redmine-sync:test-password`.
pub fn caldav_client(server_url: &str) -> CalDavClient {
    CalDavClient::new(
        &nextcloud_config(server_url),
        &service_config(),
        "test-password",
        Duration::from_secs(10),
        None,
    )
    .expect("client must build")
}

/// Redmine client authenticated with `key`.
pub fn redmine_client(server_url: &str) -> redmine_nextcloud_sync::redmine::Client {
    redmine_nextcloud_sync::redmine::Client::new(
        &redmine_config(server_url),
        "key".to_owned(),
        Duration::from_secs(10),
        4,
        None,
    )
    .expect("client must build")
}

pub fn colors() -> ColorPalette {
    ColorPalette {
        free: "#607D8B".into(),
        low: "#43A047".into(),
        normal: "#F9A825".into(),
        high: "#E53935".into(),
        overdue: "#000000".into(),
    }
}

pub fn reference(id: u64, name: &str) -> Reference {
    Reference {
        id,
        name: name.to_owned(),
    }
}

/// An issue with a single due date in July 2026.
/// An issue with an explicit assignee and arbitrary dates.
pub fn dated_issue(
    id: u64,
    assignee: u64,
    status_id: u64,
    status_name: &str,
    start_date: Option<NaiveDate>,
    due_date: Option<NaiveDate>,
) -> Issue {
    Issue {
        id,
        project: reference(12, "P"),
        status: reference(status_id, status_name),
        assigned_to: Some(reference(assignee, "A")),
        start_date,
        due_date,
        created_on: Utc
            .with_ymd_and_hms(2026, 7, 15, 10, 0, 0)
            .single()
            .expect("valid timestamp"),
        updated_on: Utc
            .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
            .single()
            .expect("valid timestamp"),
    }
}

pub fn issue(id: u64, assignee: Option<u64>, due_day: Option<u32>) -> Issue {
    issue_with_status(id, assignee, 3, "В работе", due_day)
}

/// An issue with an explicit status and a single due date in July 2026.
pub fn issue_with_status(
    id: u64,
    assignee: Option<u64>,
    status_id: u64,
    status_name: &str,
    due_day: Option<u32>,
) -> Issue {
    Issue {
        id,
        project: reference(12, "P"),
        status: reference(status_id, status_name),
        assigned_to: assignee.map(|id| reference(id, "A")),
        start_date: None,
        due_date: due_day.and_then(|day| NaiveDate::from_ymd_opt(2026, 7, day)),
        created_on: Utc
            .with_ymd_and_hms(2026, 7, 15, 10, 0, 0)
            .single()
            .expect("valid timestamp"),
        updated_on: Utc
            .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
            .single()
            .expect("valid timestamp"),
    }
}

pub fn team() -> Vec<TeamMember> {
    vec![TeamMember {
        redmine_user_id: 17,
        display_name: "Иван Иванов".into(),
        enabled: true,
    }]
}

/// Minimal owned VEVENT payload for a managed resource name. The UID is the
/// full stable event UID (without the `@domain` suffix, which is appended).
pub fn owned_payload(uid: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:{uid}@redmine-nextcloud-sync\r\nSEQUENCE:1\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:{SOURCE}\r\nEND:VEVENT\r\nEND:VCALENDAR"
    )
}

/// The canonical managed event UID for a member-day resource name.
pub fn member_day_uid(name: &str) -> String {
    let base = name.trim_end_matches(".ics");
    format!(
        "rm-{SOURCE}-member-day-{}@redmine-nextcloud-sync",
        base.strip_prefix(&format!("rm-{SOURCE}-member-day-"))
            .expect("member-day prefix")
    )
}

/// XML-escape for embedding into a text element.
pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A `calendar-query` REPORT listing of exact rendered payloads. Member-day
/// rows are replayed with their own UID, DTSTART and SEQUENCE, so a second
/// identical run is observable as a no-op; other names fall back to the
/// minimal owned payload.
pub fn listing_response_with_payloads(entries: &[(String, String)]) -> wiremock::ResponseTemplate {
    use std::fmt::Write;
    let mut body =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">");
    body.push_str("<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/</d:href>");
    body.push_str(
        "<d:propstat><d:prop><d:getetag>\"cal\"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
    );
    for (name, data) in entries {
        let _ = write!(
            body,
            "<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/{name}</d:href>"
        );
        let data = xml_escape(data);
        let _ = write!(
            body,
            "<d:propstat><d:prop><d:getetag>\"e1\"</d:getetag><d:getcontenttype>text/calendar</d:getcontenttype><c:calendar-data xmlns:c=\"urn:ietf:params:xml:ns:caldav\">{data}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        );
    }
    body.push_str("</d:multistatus>");
    wiremock::ResponseTemplate::new(207)
        .insert_header("Content-Type", "application/xml; charset=utf-8")
        .set_body_string(body)
}

/// A `calendar-query` REPORT listing of the given resource names (ETag + full calendar-data).
pub fn listing_response(names: &[&str]) -> wiremock::ResponseTemplate {
    use std::fmt::Write;
    let mut body =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">");
    body.push_str("<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/</d:href>");
    body.push_str(
        "<d:propstat><d:prop><d:getetag>\"cal\"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
    );
    for name in names {
        let _ = write!(
            body,
            "<d:response><d:href>/remote.php/dav/calendars/redmine-sync/team/{name}</d:href>"
        );
        // Member-day rows need a DTSTART so the mutable-window filter can see
        // their local event date, and the canonical UID so ownership is proven.
        let data = if name.contains("member-day-") {
            // The wire name ends with `-{YYYYMMDD}.ics`; the user id digits
            // appear earlier, so take the last eight digits before `.ics`.
            let stem = name.trim_end_matches(".ics");
            let digits: String = stem
                .chars()
                .filter(char::is_ascii_digit)
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let uid = member_day_uid(name);
            format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART;VALUE=DATE:{digits}\r\nUID:{uid}\r\nSEQUENCE:1\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:{SOURCE}\r\nEND:VEVENT\r\nEND:VCALENDAR"
            )
        } else {
            owned_payload(name.trim_end_matches(".ics"))
        };
        let data = xml_escape(&data);
        let _ = write!(
            body,
            "<d:propstat><d:prop><d:getetag>\"e1\"</d:getetag><d:getcontenttype>text/calendar</d:getcontenttype><c:calendar-data xmlns:c=\"urn:ietf:params:xml:ns:caldav\">{data}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        );
    }
    body.push_str("</d:multistatus>");
    wiremock::ResponseTemplate::new(207)
        .insert_header("Content-Type", "application/xml; charset=utf-8")
        .set_body_string(body)
}
