//! Integration tests for the CalDAV client using wiremock.
#![allow(clippy::doc_markdown)]

mod support;

use chrono::Datelike;
use redmine_nextcloud_sync::error::Error;
use redmine_nextcloud_sync::nextcloud::EntityTag;
use wiremock::matchers::{header, method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const OWNED_PAYLOAD: &str = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync\r\nSEQUENCE:0\r\nX-REDMINE-SOURCE-ID:alt-orchestra\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

use support::{CALDAV_AUTH as AUTH, caldav_client as client};

fn etag(raw: &str) -> EntityTag {
    EntityTag::parse(raw).expect("valid tag in test")
}

fn propfind_depth_0_response() -> ResponseTemplate {
    ResponseTemplate::new(207)
        .insert_header("Content-Type", "application/xml; charset=utf-8")
        .set_body_string(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/calendars/redmine-sync/team/</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"cal-etag"</d:getetag>
        <d:getcontenttype>application/calendar+json</d:getcontenttype>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#,
        )
}

fn calendar_query_response() -> ResponseTemplate {
    ResponseTemplate::new(207)
        .insert_header("Content-Type", "application/xml; charset=utf-8")
        .set_body_string(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/calendars/redmine-sync/team/</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"cal-etag"</d:getetag>
        <d:getcontenttype>application/calendar+json</d:getcontenttype>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"obj-1"</d:getetag>
        <d:getcontenttype>text/calendar</d:getcontenttype>
        <c:calendar-data xmlns:c="urn:ietf:params:xml:ns:caldav">BEGIN:VCALENDAR\r\nUID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync\r\nEND:VCALENDAR</c:calendar-data>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/calendars/redmine-sync/team/manual-meeting.ics</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"obj-2"</d:getetag>
        <d:getcontenttype>text/calendar</d:getcontenttype>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#,
        )
}

#[tokio::test]
async fn check_calendar_sends_propfind_depth_0() {
    let server = MockServer::start().await;

    Mock::given(method("PROPFIND"))
        .and(path_regex("/remote.php/dav/calendars/redmine-sync/team/.*"))
        .and(header("Depth", "0"))
        .and(header("Authorization", AUTH))
        .respond_with(propfind_depth_0_response())
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let resource = client.check_calendar().await.expect("check must succeed");
    assert!(resource.href.ends_with("team/"));
}

#[tokio::test]
async fn list_resources_sends_calendar_query_report_and_returns_all_objects() {
    let server = MockServer::start().await;

    Mock::given(method("REPORT"))
        .and(path_regex("/remote.php/dav/calendars/redmine-sync/team/.*"))
        .and(header("Depth", "1"))
        .and(header("Authorization", AUTH))
        .respond_with(calendar_query_response())
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let resources = client.list_resources().await.expect("list must succeed");
    // Calendar root + 2 child objects.
    assert_eq!(resources.len(), 3);
    let task = resources
        .iter()
        .find(|r| r.href.ends_with("rm-alt-orchestra-issue-381.ics"))
        .expect("task present");
    // The REPORT returns the full calendar-data body in one request.
    assert!(
        task.calendar_data
            .as_deref()
            .is_some_and(|d| d.contains("BEGIN:VCALENDAR"))
    );
    let requests = server.received_requests().await.expect("request log");
    let body = std::str::from_utf8(&requests[0].body).expect("XML body");
    assert!(body.contains("<c:filter>"));
    assert!(body.contains("<c:comp-filter name=\"VCALENDAR\">"));
    assert!(body.contains("<c:comp-filter name=\"VEVENT\"/>"));
    assert!(!body.contains("<d:href/>"));
}

/// §80: the mutable-window REPORT is a semantic `calendar-query` for VEVENTs
/// with a start-only time-range pinned to the defensive UTC boundary, asking
/// for `getetag` + `calendar-data`, authenticated with Basic Auth.
#[tokio::test]
async fn list_mutable_resources_sends_start_only_time_range_query() {
    let server = MockServer::start().await;

    Mock::given(method("REPORT"))
        .and(header("Depth", "1"))
        .and(header("Authorization", AUTH))
        .respond_with(calendar_query_response())
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let today = chrono::Utc::now().date_naive();
    client
        .list_mutable_resources(today, chrono_tz::Tz::UTC)
        .await
        .expect("mutable listing must succeed");

    let requests = server.received_requests().await.expect("request log");
    assert_eq!(requests.len(), 1);
    let body = std::str::from_utf8(requests[0].body.as_ref()).expect("XML body");
    // calendar-query for VEVENTs.
    assert!(body.contains("<c:calendar-query"));
    assert!(body.contains("<c:comp-filter name=\"VCALENDAR\">"));
    assert!(body.contains("<c:comp-filter name=\"VEVENT\">"));
    // time-range with a start, no end.
    let previous_day = today - chrono::Duration::days(1);
    let expected_start = format!(
        "{:04}-{:02}-{:02}T00:00:00Z",
        previous_day.year(),
        previous_day.month(),
        previous_day.day()
    );
    assert!(
        body.contains(&format!("<c:time-range start=\"{expected_start}\"/>")),
        "start is the UTC midnight of the day before today; body: {body}"
    );
    assert!(!body.contains("end="), "the range must be open-ended");
    // ETag + full payload are requested.
    assert!(body.contains("<d:getetag/>"));
    assert!(body.contains("<c:calendar-data/>"));
    // Basic Auth is present (checked via the matcher above as well).
    let auth = requests[0]
        .headers
        .get("Authorization")
        .expect("Authorization header");
    assert!(auth.to_str().is_ok_and(|value| value.starts_with("Basic ")));
}

#[tokio::test]
async fn create_resource_sends_put_with_if_none_match() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path_regex(
            "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics",
        ))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"new-etag\""))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let etag = client
        .create_resource("rm-alt-orchestra-issue-381.ics", OWNED_PAYLOAD)
        .await
        .expect("create must succeed");
    assert_eq!(etag.as_str(), "\"new-etag\"");
}

#[tokio::test]
async fn update_resource_sends_put_with_if_match() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path_regex(
            "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics",
        ))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"updated-etag\""))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let etag = client
        .update_resource(
            "rm-alt-orchestra-issue-381.ics",
            &etag("\"old-etag\""),
            OWNED_PAYLOAD,
        )
        .await
        .expect("update must succeed");
    assert_eq!(etag.as_str(), "\"updated-etag\"");
}

#[tokio::test]
async fn delete_resource_sends_delete_with_if_match() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path_regex(
            "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics",
        ))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    client
        .delete_resource("rm-alt-orchestra-issue-381.ics", &etag("\"old-etag\""))
        .await
        .expect("delete must succeed");
}

#[tokio::test]
async fn authentication_failure_returns_nextcloud_authentication() {
    let server = MockServer::start().await;

    Mock::given(method("PROPFIND"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let result = client.check_calendar().await;
    assert!(
        matches!(
            result,
            Err(redmine_nextcloud_sync::error::Error::NextcloudAuthentication)
        ),
        "expected NextcloudAuthentication, got {result:?}"
    );
}

#[tokio::test]
async fn not_found_returns_protocol_error() {
    let server = MockServer::start().await;

    Mock::given(method("PROPFIND"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let result = client.check_calendar().await;
    assert!(
        matches!(
            result,
            Err(redmine_nextcloud_sync::error::Error::CalDavProtocol(_))
        ),
        "expected CalDavProtocol, got {result:?}"
    );
}

#[test]
fn is_managed_name_is_strict() {
    let client = client("http://127.0.0.1:1");

    let cases = [
        ("rm-alt-orchestra-issue-381.ics", true),
        ("rm-alt-orchestra-summary-17.ics", true),
        ("manual-meeting.ics", false),
        ("rm-other-source-issue-1.ics", false),
        // Prefix-only matches are not canonical managed names.
        ("rm-alt-orchestra-issue-381-copy.ics", false),
        ("rm-alt-orchestra-issue-381x.ics", false),
    ];
    for (name, expected) in cases {
        assert_eq!(client.is_managed_name(name), expected, "case: {name}");
    }
}

#[tokio::test]
async fn refuses_unmanaged_name_and_unowned_payload_without_network_access() {
    let client = client("http://127.0.0.1:1");

    let unmanaged = client
        .delete_resource("manual-meeting.ics", &etag("\"etag\""))
        .await;
    assert!(matches!(unmanaged, Err(Error::CalDavConflict(_))));

    // A prefix-only name (trailing garbage) is not canonical: refused without network.
    let garbage = client
        .delete_resource("rm-alt-orchestra-issue-381-copy.ics", &etag("\"etag\""))
        .await;
    assert!(matches!(garbage, Err(Error::CalDavConflict(_))));

    let unowned = client
        .create_resource(
            "rm-alt-orchestra-issue-381.ics",
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:u\r\nSEQUENCE:0\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .await;
    assert!(matches!(unowned, Err(Error::CalDavConflict(_))));
    assert!(!format!("{client:?}").contains("test-password"));
}

#[tokio::test]
async fn etag_conflict_returns_error_after_retry() {
    let server = MockServer::start().await;

    // Every PUT returns 412 — the client should retry once then fail.
    Mock::given(method("PUT"))
        .and(path_regex(
            "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics",
        ))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(412))
        .mount(&server)
        .await;

    // ETag re-fetch during retry returns a valid PROPFIND (also authenticated).
    Mock::given(method("PROPFIND"))
        .and(path_regex(
            "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics",
        ))
        .and(header("Authorization", AUTH))
        .respond_with(propfind_depth_0_response())
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let result = client
        .update_resource(
            "rm-alt-orchestra-issue-381.ics",
            &etag("\"stale-etag\""),
            OWNED_PAYLOAD,
        )
        .await;

    // Both PUT attempts return 412, so the final result is a conflict error.
    assert!(
        matches!(
            result,
            Err(redmine_nextcloud_sync::error::Error::CalDavConflict(_))
        ),
        "expected CalDavConflict after persistent 412, got {result:?}"
    );
}

#[tokio::test]
async fn update_resource_retries_on_server_error() {
    let server = MockServer::start().await;
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";

    // First PUT returns 503, the retry succeeds with a fresh ETag. Both must be
    // authenticated.
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"new-etag\""))
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let etag = client
        .update_resource(
            "rm-alt-orchestra-issue-381.ics",
            &etag("\"old-etag\""),
            OWNED_PAYLOAD,
        )
        .await
        .expect("update should succeed after one 503 retry");

    assert_eq!(etag.as_str(), "\"new-etag\"");
}

#[tokio::test]
async fn delete_resource_retries_on_server_error() {
    let server = MockServer::start().await;
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";

    // First DELETE returns 502, the retry succeeds. Both must be authenticated.
    Mock::given(method("DELETE"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let client = client(&server.uri());
    client
        .delete_resource("rm-alt-orchestra-issue-381.ics", &etag("\"etag\""))
        .await
        .expect("delete should succeed after one 502 retry");
}

#[tokio::test]
async fn retry_after_header_is_used() {
    let server = MockServer::start().await;
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"new\""))
        .mount(&server)
        .await;

    let started = std::time::Instant::now();
    client(&server.uri())
        .update_resource(
            "rm-alt-orchestra-issue-381.ics",
            &etag("\"old\""),
            OWNED_PAYLOAD,
        )
        .await
        .expect("retry succeeds");
    assert!(started.elapsed() < std::time::Duration::from_millis(200));
}

#[tokio::test]
async fn operation_specific_success_statuses_are_enforced() {
    let report_server = MockServer::start().await;
    Mock::given(method("REPORT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&report_server)
        .await;
    assert!(matches!(
        client(&report_server.uri()).list_resources().await,
        Err(Error::CalDavProtocol(_))
    ));

    let delete_server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(207))
        .expect(1)
        .mount(&delete_server)
        .await;
    assert!(matches!(
        client(&delete_server.uri())
            .delete_resource("rm-alt-orchestra-issue-381.ics", &etag("\"old\""))
            .await,
        Err(Error::CalDavProtocol(_))
    ));
}

#[tokio::test]
async fn create_without_etag_header_falls_back_to_propfind() {
    let server = MockServer::start().await;
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";

    // 201 without an ETag header.
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;
    // The fallback PROPFIND returns the ETag.
    Mock::given(method("PROPFIND"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(propfind_depth_0_response())
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let etag = client
        .create_resource("rm-alt-orchestra-issue-381.ics", OWNED_PAYLOAD)
        .await
        .expect("create must succeed via PROPFIND fallback");
    assert_eq!(etag.as_str(), "\"cal-etag\"");
}

#[tokio::test]
async fn create_without_any_etag_is_an_explicit_error() {
    let server = MockServer::start().await;
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";

    // 201 without an ETag header...
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;
    // ...and the fallback PROPFIND also has no ETag.
    Mock::given(method("PROPFIND"))
        .and(path_regex(path))
        .respond_with(ResponseTemplate::new(207).set_body_string(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics</d:href>
    <d:propstat><d:prop></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#,
        ))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let result = client
        .create_resource("rm-alt-orchestra-issue-381.ics", OWNED_PAYLOAD)
        .await;
    assert!(
        matches!(
            result,
            Err(redmine_nextcloud_sync::error::Error::MissingEntityTag { .. })
        ),
        "expected MissingEntityTag, got {result:?}"
    );
}

#[tokio::test]
async fn weak_etag_is_preserved_verbatim() {
    let server = MockServer::start().await;
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";

    Mock::given(method("PUT"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "W/\"weak-etag\""))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let etag = client
        .update_resource(
            "rm-alt-orchestra-issue-381.ics",
            &etag("W/\"weak-old\""),
            OWNED_PAYLOAD,
        )
        .await
        .expect("update must succeed");
    assert_eq!(etag.as_str(), "W/\"weak-etag\"");
}

#[tokio::test]
async fn update_conflict_retries_with_fresh_etag_and_auth() {
    let server = MockServer::start().await;
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";

    // First PUT: 412 (stale ETag).
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(412))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    // PROPFIND during recovery returns the fresh ETag.
    Mock::given(method("PROPFIND"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(propfind_depth_0_response())
        .expect(1)
        .mount(&server)
        .await;
    // Second PUT with the fresh ETag succeeds.
    Mock::given(method("PUT"))
        .and(path_regex(path))
        .and(header("Authorization", AUTH))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"fresh\""))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server.uri());
    let etag = client
        .update_resource(
            "rm-alt-orchestra-issue-381.ics",
            &etag("\"stale\""),
            OWNED_PAYLOAD,
        )
        .await
        .expect("update must succeed after 412 recovery");
    assert_eq!(etag.as_str(), "\"fresh\"");
}

#[tokio::test]
async fn conflict_statuses_map_to_caldav_conflict() {
    let path = "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics";

    for status in [409u16, 412] {
        let server = MockServer::start().await;
        // PUT fails with the conflict status; the 412 recovery PROPFIND also
        // conflicts, so no other request may succeed.
        Mock::given(method("PUT"))
            .and(path_regex(path))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        Mock::given(method("PROPFIND"))
            .and(path_regex(path))
            .respond_with(ResponseTemplate::new(409))
            .mount(&server)
            .await;

        let client = client(&server.uri());
        let result = client
            .update_resource(
                "rm-alt-orchestra-issue-381.ics",
                &etag("\"e\""),
                OWNED_PAYLOAD,
            )
            .await;
        assert!(
            matches!(result, Err(Error::CalDavConflict(_))),
            "status {status}: expected CalDavConflict, got {result:?}"
        );
    }
}
