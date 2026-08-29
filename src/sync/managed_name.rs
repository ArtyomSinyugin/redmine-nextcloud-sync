//! Strict parsing of managed CalDAV resource names.
//!
//! A managed name has the exact shape `rm-{source_id}-{kind}-{id}.ics` where
//! `{id}` is a non-empty decimal integer. Anything else — trailing garbage,
//! another source id, a missing extension — is *not* a managed object and must
//! never be converted into an issue/member id (review §2.4).

use crate::error::Error;

/// The two kinds of objects the service manages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedKind {
    /// A task event (`rm-{source_id}-issue-{id}.ics`).
    Task,
    /// A daily member summary (`rm-{source_id}-summary-{id}.ics`).
    MemberSummary,
}

impl ManagedKind {
    /// The stable string form of the kind (`task` or `member_summary`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ManagedKind::Task => "task",
            ManagedKind::MemberSummary => "member_summary",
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

        let (kind, id_part) = if let Some(id) = file.strip_prefix("issue-") {
            (ManagedKind::Task, id)
        } else if let Some(id) = file.strip_prefix("summary-") {
            (ManagedKind::MemberSummary, id)
        } else {
            return Err(Error::CalDavConflict(format!(
                "managed name {raw} has no known kind"
            )));
        };

        if id_part.is_empty() || !id_part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::CalDavConflict(format!(
                "managed name {raw} has an invalid object id"
            )));
        }

        Ok(Self {
            source_id: source_id.to_owned(),
            kind,
            object_id: id_part.to_owned(),
        })
    }

    /// The canonical name for a managed object of the given kind and id.
    #[must_use]
    pub fn render(source_id: &str, kind: ManagedKind, object_id: &str) -> String {
        let kind = match kind {
            ManagedKind::Task => "issue",
            ManagedKind::MemberSummary => "summary",
        };
        format!("rm-{source_id}-{kind}-{object_id}.ics")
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
        };
        format!(
            "rm-{}-{kind}-{}@redmine-nextcloud-sync",
            self.source_id, self.object_id
        )
    }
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
