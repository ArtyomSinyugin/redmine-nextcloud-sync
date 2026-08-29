//! A typed WebDAV entity tag (ETag).
//!
//! An ETag is kept verbatim, including the surrounding quotes and any `W/`
//! weak prefix (RFC 9110 §8.8). An empty or whitespace-only value is invalid:
//! a missing ETag must surface as an error, never silently become `""`.

/// Maximum length of an entity tag quoted in diagnostics.
const MAX_TAG_LEN: usize = 64;

/// A non-empty WebDAV entity tag, stored verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityTag(Box<str>);

impl EntityTag {
    /// Parses a raw ETag value, rejecting empty or whitespace-only tags.
    ///
    /// # Errors
    ///
    /// Returns an error when the tag is empty after trimming.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.trim().is_empty() {
            return Err("empty ETag value".to_owned());
        }
        Ok(Self(Box::from(raw)))
    }

    /// The raw tag exactly as received from the server (quotes and `W/` included).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for EntityTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tag = self.0.as_ref();
        if tag.len() > MAX_TAG_LEN {
            write!(f, "{}…", &tag[..MAX_TAG_LEN])
        } else {
            f.write_str(tag)
        }
    }
}

impl std::str::FromStr for EntityTag {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_whitespace_tags() {
        assert!(EntityTag::parse("").is_err());
        assert!(EntityTag::parse("   ").is_err());
    }

    #[test]
    fn keeps_quotes_and_weak_prefix_verbatim() {
        assert_eq!(
            EntityTag::parse("\"abc\"").expect("tag").as_str(),
            "\"abc\""
        );
        assert_eq!(
            EntityTag::parse("W/\"def\"").expect("tag").as_str(),
            "W/\"def\""
        );
    }

    #[test]
    fn display_truncates_long_tags() {
        let tag = EntityTag::parse(&"x".repeat(100)).expect("tag");
        let rendered = tag.to_string();
        assert!(rendered.ends_with('…'));
        // The visible part must never exceed the cap.
        assert!(rendered.len() - '…'.len_utf8() <= MAX_TAG_LEN);
    }
}
