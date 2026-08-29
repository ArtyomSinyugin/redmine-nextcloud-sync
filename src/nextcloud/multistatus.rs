//! Parser for CalDAV `207 Multi-Status` XML responses.
//!
//! Nextcloud (and other DAV servers) answer `PROPFIND` with a
//! `<?xml ...?><multistatus xmlns="DAV:">...` document. Each `<response>`
//! element carries the resource `href` and the requested properties
//! (`getetag`, `getcontenttype`). This parser extracts those fields without
//! pulling in a full XML DOM dependency.

use quick_xml::events::Event;
use quick_xml::reader::Reader;

/// A single resource entry from a Multi-Status response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    /// The decoded `DAV:href` value (a path relative to the server root).
    pub href: String,
    /// The raw ETag string including surrounding quotes, if present.
    pub etag: Option<String>,
    /// The `DAV:getcontenttype` value, if present.
    pub content_type: Option<String>,
}

/// Which DAV property element we are currently inside collecting text for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropKind {
    Href,
    GetEtag,
    GetContentType,
}

/// Parses a `207 Multi-Status` XML document into a list of resources.
///
/// # Errors
///
/// Returns an error when the XML is malformed or contains unexpected
/// structure that prevents extracting resource entries.
pub fn parse_multistatus(xml: &str) -> Result<Vec<Resource>, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text_start = true;
    reader.config_mut().trim_text_end = true;

    let mut resources: Vec<Resource> = Vec::new();
    let mut current: Option<ResourceBuilder> = None;
    // Stack of open property elements; the top is where text accumulates.
    let mut prop_stack: Vec<PropKind> = Vec::new();
    let mut text_buf: String = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                if !is_target_element(e.local_name().as_ref()) {
                    continue;
                }
                match e.local_name().as_ref() {
                    b"response" => {
                        current = Some(ResourceBuilder::default());
                        prop_stack.clear();
                        text_buf.clear();
                    }
                    name if is_prop_element(name) => {
                        if let Some(kind) = prop_kind(name) {
                            prop_stack.push(kind);
                            text_buf.clear();
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::End(ref e)) => handle_end(
                e.local_name().as_ref(),
                &mut resources,
                &mut current,
                &mut prop_stack,
                &text_buf,
            ),
            Ok(Event::Text(ref e)) => {
                if !prop_stack.is_empty() {
                    text_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(format!("XML parse error: {err}")),
        }
    }

    Ok(resources)
}

#[derive(Debug, Default)]
struct ResourceBuilder {
    href: String,
    etag: Option<String>,
    content_type: Option<String>,
}

impl ResourceBuilder {
    fn finish(self) -> Resource {
        Resource {
            href: self.href,
            etag: self.etag,
            content_type: self.content_type,
        }
    }
}

fn is_target_element(name: &[u8]) -> bool {
    matches!(name, b"response" | b"href" | b"getetag" | b"getcontenttype")
}

fn is_prop_element(name: &[u8]) -> bool {
    matches!(name, b"href" | b"getetag" | b"getcontenttype")
}

fn prop_kind(name: &[u8]) -> Option<PropKind> {
    match name {
        b"href" => Some(PropKind::Href),
        b"getetag" => Some(PropKind::GetEtag),
        b"getcontenttype" => Some(PropKind::GetContentType),
        _ => None,
    }
}

fn handle_end(
    name: &[u8],
    resources: &mut Vec<Resource>,
    current: &mut Option<ResourceBuilder>,
    prop_stack: &mut Vec<PropKind>,
    text_buf: &str,
) {
    match name {
        b"response" => {
            if let Some(builder) = current.take() {
                resources.push(builder.finish());
            }
            prop_stack.clear();
        }
        _ if is_prop_element(name) => {
            // Pop the matching property from the stack.
            if let Some(pos) = prop_stack.iter().rposition(|k| kind_matches(*k, name)) {
                let kind = prop_stack.remove(pos);
                if pos == prop_stack.len() {
                    // Only assign when this was the innermost open property.
                    let text = text_buf.trim().to_owned();
                    if let Some(builder) = current.as_mut() {
                        match kind {
                            PropKind::Href => builder.href = text,
                            PropKind::GetEtag => builder.etag = Some(text),
                            PropKind::GetContentType => builder.content_type = Some(text),
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn kind_matches(kind: PropKind, name: &[u8]) -> bool {
    matches!(
        (kind, name),
        (PropKind::Href, b"href")
            | (PropKind::GetEtag, b"getetag")
            | (PropKind::GetContentType, b"getcontenttype")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/calendars/redmine-sync/team/</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"abc123"</d:getetag>
        <d:getcontenttype>application/calendar+json</d:getcontenttype>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"def456"</d:getetag>
        <d:getcontenttype>text/calendar</d:getcontenttype>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    #[test]
    fn parses_two_resources_with_etags() {
        let resources = parse_multistatus(SAMPLE).expect("valid XML");
        assert_eq!(resources.len(), 2);

        assert_eq!(
            resources[0].href,
            "/remote.php/dav/calendars/redmine-sync/team/"
        );
        assert_eq!(resources[0].etag.as_deref(), Some("\"abc123\""));
        assert_eq!(
            resources[0].content_type.as_deref(),
            Some("application/calendar+json")
        );

        assert_eq!(
            resources[1].href,
            "/remote.php/dav/calendars/redmine-sync/team/rm-alt-orchestra-issue-381.ics"
        );
        assert_eq!(resources[1].etag.as_deref(), Some("\"def456\""));
    }

    #[test]
    fn handles_resource_without_etag() {
        let xml = r#"<multistatus xmlns="DAV:">
  <response>
    <href>/cal/</href>
    <propstat><prop><getcontenttype>text/calendar</getcontenttype></prop></propstat>
  </response>
</multistatus>"#;
        let resources = parse_multistatus(xml).expect("valid XML");
        assert_eq!(resources.len(), 1);
        assert!(resources[0].etag.is_none());
    }

    #[test]
    fn empty_document_yields_no_resources() {
        let resources =
            parse_multistatus("<multistatus xmlns=\"DAV:\"></multistatus>").expect("valid XML");
        assert!(resources.is_empty());
    }
}
