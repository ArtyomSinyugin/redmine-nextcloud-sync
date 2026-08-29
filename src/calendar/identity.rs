//! Minimal RFC 5545 content-line parser for managed-object identity.

/// Identity fields used to prove that a calendar object belongs to this service.
#[derive(Debug, PartialEq, Eq)]
pub struct CalendarIdentity {
    pub uid: String,
    pub owner: Option<String>,
    pub source_id: Option<String>,
    pub sequence: u32,
}

/// Parses one `VEVENT` identity after unfolding continued iCalendar lines.
///
/// # Errors
///
/// Returns an error for a missing/duplicate event, missing UID or SEQUENCE,
/// invalid SEQUENCE, or conflicting duplicate identity properties.
pub fn parse_identity(payload: &str) -> Result<CalendarIdentity, String> {
    let mut uid = None;
    let mut owner = None;
    let mut source_id = None;
    let mut sequence = None;
    let mut event_count = 0;
    let mut in_event = false;

    for line in unfold(payload) {
        if line.eq_ignore_ascii_case("BEGIN:VEVENT") {
            event_count += 1;
            in_event = true;
            continue;
        }
        if line.eq_ignore_ascii_case("END:VEVENT") {
            in_event = false;
            continue;
        }
        if !in_event {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.split(';').next().unwrap_or(name);
        if name.eq_ignore_ascii_case("UID") {
            merge(&mut uid, value, "UID")?;
        } else if name.eq_ignore_ascii_case("X-SYNC-OWNER") {
            merge(&mut owner, value, "X-SYNC-OWNER")?;
        } else if name.eq_ignore_ascii_case("X-REDMINE-SOURCE-ID") {
            merge(&mut source_id, value, "X-REDMINE-SOURCE-ID")?;
        } else if name.eq_ignore_ascii_case("SEQUENCE") {
            let parsed = value
                .parse()
                .map_err(|_| format!("invalid iCalendar SEQUENCE {value:?}"))?;
            merge_value(&mut sequence, parsed, "SEQUENCE")?;
        }
    }

    if event_count != 1 {
        return Err(format!("expected exactly one VEVENT, found {event_count}"));
    }
    let uid = uid.filter(|value| !value.is_empty()).ok_or("missing UID")?;
    let sequence = sequence.ok_or("missing SEQUENCE")?;
    Ok(CalendarIdentity {
        uid,
        owner,
        source_id,
        sequence,
    })
}

fn unfold(payload: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for physical_line in payload.lines() {
        let physical_line = physical_line.trim_end_matches('\r');
        if physical_line.starts_with([' ', '\t']) {
            if let Some(previous) = lines.last_mut() {
                previous.push_str(&physical_line[1..]);
            }
        } else {
            lines.push(physical_line.to_owned());
        }
    }
    lines
}

fn merge(target: &mut Option<String>, value: &str, name: &str) -> Result<(), String> {
    merge_value(target, value.to_owned(), name)
}

fn merge_value<T: Eq>(target: &mut Option<T>, value: T, name: &str) -> Result<(), String> {
    match target {
        Some(existing) if *existing != value => Err(format!("conflicting duplicate {name}")),
        Some(_) => Ok(()),
        None => {
            *target = Some(value);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\n";
    const SUFFIX: &str = "END:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn unfolds_and_parses_identity_fields() {
        let identity = parse_identity(&format!(
            "{PREFIX}UID:rm-source-issue-381@redmine-nextcloud-\r\n sync\r\nSEQUENCE:4\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:sour\r\n ce\r\n{SUFFIX}"
        ))
        .expect("identity");
        assert_eq!(identity.uid, "rm-source-issue-381@redmine-nextcloud-sync");
        assert_eq!(identity.source_id.as_deref(), Some("source"));
        assert_eq!(identity.sequence, 4);
    }

    #[test]
    fn accepts_equal_duplicates_and_lf_input() {
        let identity = parse_identity(
            "BEGIN:VEVENT\nUID:u\nUID:u\nSEQUENCE:0\nX-SYNC-OWNER:o\nX-SYNC-OWNER:o\nEND:VEVENT\n",
        )
        .expect("identity");
        assert_eq!(identity.uid, "u");
    }

    #[test]
    fn rejects_invalid_or_ambiguous_identity() {
        for payload in [
            "BEGIN:VEVENT\r\nUID:u\r\nSEQUENCE:no\r\nEND:VEVENT\r\n",
            "BEGIN:VEVENT\r\nSEQUENCE:0\r\nEND:VEVENT\r\n",
            "BEGIN:VEVENT\r\nUID:\r\nSEQUENCE:0\r\nEND:VEVENT\r\n",
            "BEGIN:VEVENT\r\nUID:a\r\nUID:b\r\nSEQUENCE:0\r\nEND:VEVENT\r\n",
            "BEGIN:VEVENT\r\nUID:a\r\nSEQUENCE:0\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:b\r\nSEQUENCE:0\r\nEND:VEVENT\r\n",
        ] {
            assert!(parse_identity(payload).is_err(), "accepted {payload:?}");
        }
    }
}
