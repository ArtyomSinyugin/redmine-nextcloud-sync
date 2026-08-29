//! Minimal RFC 5545 content-line parser for managed-object identity.

/// Identity fields used to prove that a calendar object belongs to this service.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CalendarIdentity {
    pub uid: Option<String>,
    pub owner: Option<String>,
    pub source_id: Option<String>,
    pub sequence: Option<u32>,
}

/// Parses identity properties after unfolding continued iCalendar lines.
///
/// # Errors
///
/// Returns an error when `SEQUENCE` is not an unsigned integer.
pub fn parse_identity(payload: &str) -> Result<CalendarIdentity, String> {
    let mut identity = CalendarIdentity::default();
    let mut logical_line = String::new();

    for physical_line in payload.lines() {
        let physical_line = physical_line.trim_end_matches('\r');
        if physical_line.starts_with([' ', '\t']) {
            logical_line.push_str(&physical_line[1..]);
        } else {
            parse_line(&logical_line, &mut identity)?;
            logical_line.clear();
            logical_line.push_str(physical_line);
        }
    }
    parse_line(&logical_line, &mut identity)?;
    Ok(identity)
}

fn parse_line(line: &str, identity: &mut CalendarIdentity) -> Result<(), String> {
    let Some((name, value)) = line.split_once(':') else {
        return Ok(());
    };
    let name = name.split(';').next().unwrap_or(name);
    if name.eq_ignore_ascii_case("UID") {
        identity.uid = Some(value.to_owned());
    } else if name.eq_ignore_ascii_case("X-SYNC-OWNER") {
        identity.owner = Some(value.to_owned());
    } else if name.eq_ignore_ascii_case("X-REDMINE-SOURCE-ID") {
        identity.source_id = Some(value.to_owned());
    } else if name.eq_ignore_ascii_case("SEQUENCE") {
        identity.sequence = Some(
            value
                .parse()
                .map_err(|_| format!("invalid iCalendar SEQUENCE {value:?}"))?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfolds_and_parses_identity_fields() {
        let identity = parse_identity(
            "UID:rm-source-issue-381@redmine-nextcloud-\r\n sync\r\nSEQUENCE:4\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:sour\r\n ce\r\n",
        )
        .expect("identity");
        assert_eq!(
            identity.uid.as_deref(),
            Some("rm-source-issue-381@redmine-nextcloud-sync")
        );
        assert_eq!(identity.source_id.as_deref(), Some("source"));
        assert_eq!(identity.sequence, Some(4));
    }

    #[test]
    fn rejects_invalid_sequence() {
        assert!(parse_identity("SEQUENCE:not-a-number\r\n").is_err());
    }
}
