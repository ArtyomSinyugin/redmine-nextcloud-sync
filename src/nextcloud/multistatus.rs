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
    Ok(document
        .responses
        .into_iter()
        .map(|response| {
            let properties = response
                .propstats
                .into_iter()
                .find(|propstat| is_success_status(&propstat.status))
                .map(|propstat| propstat.prop)
                .unwrap_or_default();
            let etag = properties
                .getetag
                .as_deref()
                .map(EntityTag::parse)
                .transpose()
                .ok() // Empty tags are invalid; treat as absent.
                .flatten();
            Resource {
                href: response.href,
                etag,
                content_type: properties.getcontenttype,
                calendar_data: properties.calendar_data,
            }
        })
        .collect())
}

fn is_success_status(status: &str) -> bool {
    status.is_empty() || status.split_ascii_whitespace().nth(1) == Some("200")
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
}
