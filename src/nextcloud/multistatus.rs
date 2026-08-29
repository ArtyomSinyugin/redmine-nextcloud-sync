//! Typed parser for CalDAV `207 Multi-Status` XML responses.

use serde::Deserialize;

use super::entity_tag::EntityTag;

/// A single successful resource entry from a Multi-Status response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    /// Decoded `DAV:href` value.
    pub href: String,
    /// Raw ETag including surrounding quotes, if present.
    pub etag: Option<EntityTag>,
    /// `DAV:getcontenttype` value, if present.
    pub content_type: Option<String>,
    /// `calendar-data` body when the property was requested (calendar-query REPORT).
    pub calendar_data: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MultiStatus {
    #[serde(rename = "response", default)]
    responses: Vec<DavResponse>,
}

#[derive(Debug, Deserialize)]
struct DavResponse {
    href: String,
    #[serde(rename = "propstat", default)]
    propstats: Vec<PropStat>,
}

#[derive(Debug, Deserialize)]
struct PropStat {
    prop: DavProperties,
    #[serde(default)]
    status: String,
}

#[derive(Debug, Default, Deserialize)]
struct DavProperties {
    #[serde(default)]
    getetag: Option<String>,
    #[serde(default)]
    getcontenttype: Option<String>,
    #[serde(rename = "calendar-data", default)]
    calendar_data: Option<String>,
}

/// Parse resources whose DAV property set has a successful HTTP status.
///
/// XML entities are decoded by `quick_xml`; failed `propstat` blocks are ignored.
///
/// # Errors
///
/// Returns an error for malformed XML or missing required response fields.
pub fn parse_multistatus(xml: &str) -> Result<Vec<Resource>, String> {
    let document: MultiStatus = quick_xml::de::from_str(xml).map_err(|error| error.to_string())?;
    document
        .responses
        .into_iter()
        .map(|response| {
            let mut merged = DavProperties::default();
            for propstat in response
                .propstats
                .into_iter()
                .filter(|propstat| is_explicit_200(&propstat.status))
            {
                merge(&mut merged.getetag, propstat.prop.getetag, "getetag")?;
                merge(
                    &mut merged.getcontenttype,
                    propstat.prop.getcontenttype,
                    "getcontenttype",
                )?;
                merge(
                    &mut merged.calendar_data,
                    propstat.prop.calendar_data,
                    "calendar-data",
                )?;
            }
            let etag = merged
                .getetag
                .as_deref()
                .map(EntityTag::parse)
                .transpose()
                .map_err(|error| format!("invalid ETag for {}: {error}", response.href))?;
            Ok(Resource {
                href: response.href,
                etag,
                content_type: merged.getcontenttype,
                calendar_data: merged.calendar_data,
            })
        })
        .collect()
}

fn merge<T: Eq>(target: &mut Option<T>, incoming: Option<T>, name: &str) -> Result<(), String> {
    let Some(incoming) = incoming else {
        return Ok(());
    };
    match target {
        Some(current) if *current != incoming => Err(format!("conflicting duplicate {name}")),
        Some(_) => Ok(()),
        None => {
            *target = Some(incoming);
            Ok(())
        }
    }
}

fn is_explicit_200(status: &str) -> bool {
    let mut parts = status.split_ascii_whitespace();
    parts.next().is_some_and(|http| http.starts_with("HTTP/")) && parts.next() == Some("200")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/cal/team/</d:href>
    <d:propstat><d:prop><d:getetag>"abc"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
  <d:response>
    <d:href>/cal/team/a&amp;b.ics</d:href>
    <d:propstat><d:prop><d:getetag>"ignored"</d:getetag></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>
    <d:propstat><d:prop><d:getetag>"def"</d:getetag><d:getcontenttype>text/calendar</d:getcontenttype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#;

    #[test]
    fn parses_entities_and_only_successful_properties() {
        let resources = parse_multistatus(SAMPLE).expect("valid XML");

        assert_eq!(resources.len(), 2);
        assert_eq!(
            resources[0].etag.as_ref().map(super::EntityTag::as_str),
            Some("\"abc\"")
        );
        assert_eq!(resources[1].href, "/cal/team/a&b.ics");
        assert_eq!(
            resources[1].etag.as_ref().map(super::EntityTag::as_str),
            Some("\"def\"")
        );
        assert_eq!(resources[1].content_type.as_deref(), Some("text/calendar"));
    }

    #[test]
    fn empty_document_yields_no_resources() {
        let resources =
            parse_multistatus("<multistatus xmlns=\"DAV:\"></multistatus>").expect("valid XML");
        assert!(resources.is_empty());
    }

    #[test]
    fn merges_all_explicitly_successful_propstats() {
        let xml = r#"<multistatus xmlns="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
          <response><href>/a.ics</href>
            <propstat><prop><getetag>"a"</getetag></prop><status>HTTP/1.1 200 OK</status></propstat>
            <propstat><prop><c:calendar-data>BEGIN:VCALENDAR</c:calendar-data></prop><status>HTTP/2 200</status></propstat>
            <propstat><prop><getcontenttype>ignored</getcontenttype></prop><status>HTTP/1.1 404 Not Found</status></propstat>
          </response></multistatus>"#;
        let resource = parse_multistatus(xml).expect("valid response").remove(0);
        assert_eq!(resource.etag.as_ref().map(EntityTag::as_str), Some("\"a\""));
        assert_eq!(resource.calendar_data.as_deref(), Some("BEGIN:VCALENDAR"));
        assert_eq!(resource.content_type, None);
    }

    #[test]
    fn rejects_invalid_etags_and_conflicting_properties() {
        for xml in [
            r#"<multistatus xmlns="DAV:"><response><href>/a</href><propstat><prop><getetag> </getetag></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"#,
            r#"<multistatus xmlns="DAV:"><response><href>/a</href><propstat><prop><getetag>"a"</getetag></prop><status>HTTP/1.1 200 OK</status></propstat><propstat><prop><getetag>"b"</getetag></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"#,
        ] {
            assert!(parse_multistatus(xml).is_err(), "accepted {xml}");
        }
    }

    #[test]
    fn empty_or_malformed_status_is_not_successful() {
        for status in ["", "200", "garbage"] {
            assert!(!is_explicit_200(status));
        }
    }
}
