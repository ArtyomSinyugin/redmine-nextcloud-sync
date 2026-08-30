//! Strict parsing of managed CalDAV resource names.
//!
//! A managed name has the exact shape `rm-{source_id}-{kind}-{id}.ics` where
//! `{id}` is a non-empty decimal integer. Anything else — trailing garbage,
//! another source id, a missing extension — is *not* a managed object and must
//! never be converted into an issue/member id (review §2.4).

use chrono::NaiveDate;

use crate::error::Error;

/// The kinds of objects the service manages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedKind {
    /// A legacy task event (`rm-{source_id}-issue-{id}.ics`).
    Task,
    /// A legacy moving member summary (`rm-{source_id}-summary-{id}.ics`).
    MemberSummary,
    /// A daily per-member row (`rm-{source_id}-member-day-{id}-{YYYYMMDD}.ics`).
    MemberDay,
}

impl ManagedKind {
    /// The stable string form of the kind (`task`, `member_summary` or
    /// `member_day`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ManagedKind::Task => "task",
            ManagedKind::MemberSummary => "member_summary",
            ManagedKind::MemberDay => "member_day",
        }
    }

    /// The kind for its stable string form, if any.
    #[must_use]
    pub fn parse_kind(value: &str) -> Option<Self> {
        match value {
            "task" => Some(ManagedKind::Task),
            "member_summary" => Some(ManagedKind::MemberSummary),
            "member_day" => Some(ManagedKind::MemberDay),
            _ => None,
        }
    }
}

/// A strictly parsed managed resource name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedResourceName {
    source_id: String,
    kind: ManagedKind,
    object_id: String,
}

impl ManagedResourceName {
    /// Parses a full resource name against the configured `source_id`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CalDavConflict`] when the name does not have the exact
    /// managed shape for this source id.
    pub fn parse(source_id: &str, raw: &str) -> Result<Self, Error> {
        let prefix = format!("rm-{source_id}-");
        let rest = raw.strip_prefix(&prefix).ok_or_else(|| {
            Error::CalDavConflict(format!("name {raw} is not managed by source {source_id}"))
        })?;
        let file = rest.strip_suffix(".ics").ok_or_else(|| {
            Error::CalDavConflict(format!("managed name {raw} must end with .ics"))
        })?;

        let (kind, object_id): (ManagedKind, Result<String, Error>) =
            if let Some(id) = file.strip_prefix("issue-") {
                (ManagedKind::Task, decimal_id(raw, id))
            } else if let Some(id) = file.strip_prefix("summary-") {
                (ManagedKind::MemberSummary, decimal_id(raw, id))
            } else if let Some(rest) = file.strip_prefix("member-day-") {
                (ManagedKind::MemberDay, parse_member_day_id(raw, rest))
            } else {
                return Err(Error::CalDavConflict(format!(
                    "managed name {raw} has no known kind"
                )));
            };

        Ok(Self {
            source_id: source_id.to_owned(),
            kind,
            object_id: object_id?,
        })
    }

    /// The canonical name for a managed object of the given kind and id.
    #[must_use]
    pub fn render(source_id: &str, kind: ManagedKind, object_id: &str) -> String {
        let kind = match kind {
            ManagedKind::Task => "issue",
            ManagedKind::MemberSummary => "summary",
            ManagedKind::MemberDay => "member-day",
        };
        // Member-day ids are stored as `{user_id}:{YYYYMMDD}`; the wire form
        // uses a dash. Legacy kinds store plain decimal ids.
        let id = object_id.replace(':', "-");
        format!("rm-{source_id}-{kind}-{id}.ics")
    }

    /// The object kind.
    #[must_use]
    pub fn kind(&self) -> ManagedKind {
        self.kind
    }

    /// The decimal object id (issue id or member id).
    #[must_use]
    pub fn object_id(&self) -> &str {
        &self.object_id
    }

    /// The canonical file name (`rm-{source_id}-{kind}-{id}.ics`).
    #[must_use]
    pub fn file_name(&self) -> String {
        Self::render(&self.source_id, self.kind, &self.object_id)
    }

    /// The expected iCalendar `UID` for this object.
    ///
    /// Must stay in sync with the UIDs written by [`crate::calendar::builder`].
    #[must_use]
    pub fn uid(&self) -> String {
        let kind = match self.kind {
            ManagedKind::Task => "issue",
            ManagedKind::MemberSummary => "summary",
            ManagedKind::MemberDay => "member-day",
        };
        // Member-day ids are stored as `{user_id}:{YYYYMMDD}`; the wire form
        // uses a dash. Legacy kinds store plain decimal ids.
        let id = self.object_id.replace(':', "-");
        format!("rm-{}-{kind}-{id}@redmine-nextcloud-sync", self.source_id)
    }
}

/// A legacy object id: a non-empty decimal integer with no trailing garbage.
fn decimal_id(raw: &str, id_part: &str) -> Result<String, Error> {
    if id_part.is_empty() || !id_part.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::CalDavConflict(format!(
            "managed name {raw} has an invalid object id"
        )));
    }
    Ok(id_part.to_owned())
}

/// Parses `member-day-{user_id}-{YYYYMMDD}`: numeric user id plus exactly eight
/// digits forming an existing calendar date, with no trailing garbage.
fn parse_member_day_id(raw: &str, rest: &str) -> Result<String, Error> {
    let (id_part, date_part) = rest
        .rsplit_once('-')
        .ok_or_else(|| Error::CalDavConflict(format!("member-day name {raw} is missing a date")))?;
    if id_part.is_empty()
        || !id_part.bytes().all(|byte| byte.is_ascii_digit())
        || date_part.len() != 8
        || !date_part.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(Error::CalDavConflict(format!(
            "member-day name {rest} has an invalid id or date"
        )));
    }
    let year: i32 = date_part[..4].parse().expect("8 digits parse as i32");
    let month: u32 = date_part[4..6].parse().expect("two digits parse as u32");
    let day: u32 = date_part[6..8].parse().expect("two digits parse as u32");
    NaiveDate::from_ymd_opt(year, month, day).ok_or_else(|| {
        Error::CalDavConflict(format!("member-day name {raw} has no real calendar date"))
    })?;
    Ok(format!("{id_part}:{date_part}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "alt-orchestra";

    #[test]
    fn parses_task_and_summary_names() {
        let task = ManagedResourceName::parse(SOURCE, "rm-alt-orchestra-issue-381.ics")
            .expect("valid task name");
        assert_eq!(task.kind(), ManagedKind::Task);
        assert_eq!(task.object_id(), "381");

        let summary = ManagedResourceName::parse(SOURCE, "rm-alt-orchestra-summary-17.ics")
            .expect("valid summary name");
        assert_eq!(summary.kind(), ManagedKind::MemberSummary);
        assert_eq!(summary.object_id(), "17");
    }

    #[test]
    fn rejects_trailing_garbage() {
        for name in [
            "rm-alt-orchestra-issue-381-copy.ics",
            "rm-alt-orchestra-issue-381-foreign.ics",
            "rm-alt-orchestra-issue-381x.ics",
            "rm-alt-orchestra-summary-17.bak.ics",
        ] {
            assert!(
                ManagedResourceName::parse(SOURCE, name).is_err(),
                "{name} must be rejected"
            );
        }
    }

    #[test]
    fn rejects_other_source_ids() {
        assert!(ManagedResourceName::parse(SOURCE, "rm-other-source-issue-1.ics").is_err());
    }

    #[test]
    fn rejects_missing_extension_and_empty_id() {
        assert!(ManagedResourceName::parse(SOURCE, "rm-alt-orchestra-issue-381").is_err());
        assert!(ManagedResourceName::parse(SOURCE, "rm-alt-orchestra-issue-.ics").is_err());
    }

    #[test]
    fn render_round_trips() {
        let name = ManagedResourceName::render(SOURCE, ManagedKind::Task, "381");
        assert_eq!(name, "rm-alt-orchestra-issue-381.ics");
        let parsed = ManagedResourceName::parse(SOURCE, &name).expect("round trip");
        assert_eq!(parsed.file_name(), name);
    }

    #[test]
    fn parses_member_day_names() {
        let name =
            ManagedResourceName::parse(SOURCE, "rm-alt-orchestra-member-day-17-20260830.ics")
                .expect("valid member-day name");
        assert_eq!(name.kind(), ManagedKind::MemberDay);
        assert_eq!(name.object_id(), "17:20260830");
        assert_eq!(
            name.uid(),
            "rm-alt-orchestra-member-day-17-20260830@redmine-nextcloud-sync"
        );

        let rendered = ManagedResourceName::render(SOURCE, ManagedKind::MemberDay, "17:20260830");
        assert_eq!(rendered, "rm-alt-orchestra-member-day-17-20260830.ics");
    }

    #[test]
    fn rejects_invalid_member_day_names() {
        for name in [
            // invalid calendar date (month 13)
            "rm-alt-orchestra-member-day-17-20261340.ics",
            // trailing garbage after the date
            "rm-alt-orchestra-member-day-17-20260830-copy.ics",
            // non-numeric user id
            "rm-alt-orchestra-member-day-x-20260830.ics",
            // missing date digits
            "rm-alt-orchestra-member-day-17-.ics",
            // too few date digits
            "rm-alt-orchestra-member-day-17-2026083.ics",
        ] {
            assert!(
                ManagedResourceName::parse(SOURCE, name).is_err(),
                "{name} must be rejected"
            );
        }
    }

    #[test]
    fn uid_matches_builder_format() {
        let task = ManagedResourceName::parse(SOURCE, "rm-alt-orchestra-issue-381.ics")
            .expect("valid task name");
        assert_eq!(
            task.uid(),
            "rm-alt-orchestra-issue-381@redmine-nextcloud-sync"
        );

        let summary = ManagedResourceName::parse(SOURCE, "rm-alt-orchestra-summary-17.ics")
            .expect("valid summary name");
        assert_eq!(
            summary.uid(),
            "rm-alt-orchestra-summary-17@redmine-nextcloud-sync"
        );
    }
}
