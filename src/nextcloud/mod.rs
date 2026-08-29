//! Nextcloud CalDAV integration.
//!
//! This module exposes a thin, ownership-aware client that talks to the
//! Nextcloud DAV endpoint over HTTPS using only standard CalDAV methods
//! (`PROPFIND`, `PUT`, `DELETE`). It never touches the Nextcloud database and
//! only modifies resources whose names carry the service's `rm-{source_id}-`
//! prefix.

// "CalDAV" is a proper noun (Caldav = Collaborative Authoring via WebDAV) that
// cannot be reasonably wrapped in backticks for doc_markdown.
#![allow(clippy::doc_markdown)]

pub mod caldav;
pub mod entity_tag;
pub mod multistatus;

pub use entity_tag::EntityTag;
