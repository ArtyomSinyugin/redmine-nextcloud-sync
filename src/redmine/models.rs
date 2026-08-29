use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::domain::Issue;

/// Wire model of `GET /issues.json` pagination envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct IssuesResponse {
    pub issues: Vec<IssueDto>,
    #[serde(default)]
    pub total_count: u64,
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub limit: u64,
}

/// Minimal wire model of a Redmine issue.
///
/// Only fields inside the privacy boundary are declared; anything else
/// (subject, description, journals, attachments, …) is ignored by serde.
#[derive(Debug, Clone, Deserialize)]
pub struct IssueDto {
    pub id: u64,
    pub project: ReferenceDto,
    pub status: ReferenceDto,
    #[serde(default)]
    pub assigned_to: Option<ReferenceDto>,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub due_date: Option<String>,
    pub updated_on: DateTime<Utc>,
}

/// Wire model of a Redmine object reference (`{"id": 1, "name": "…"}`).
#[derive(Debug, Clone, Deserialize)]
pub struct ReferenceDto {
    pub id: u64,
    #[serde(default)]
    pub name: String,
}

/// Wire model of `GET /issue_statuses.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct IssueStatusesResponse {
    pub issue_statuses: Vec<IssueStatusDto>,
}

/// A single Redmine issue status.
#[derive(Debug, Clone, Deserialize)]
pub struct IssueStatusDto {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_closed: bool,
}

/// Error produced when a Redmine date field is present but not `YYYY-MM-DD`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("field {field} has value {value:?}, expected YYYY-MM-DD")]
pub struct InvalidDate {
    pub field: &'static str,
    pub value: String,
}

impl IssueDto {
    /// Converts the wire model into the domain model.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidDate`] when `start_date` or `due_date` is not a valid
    /// `YYYY-MM-DD` date.
    pub fn into_domain(self) -> Result<Issue, InvalidDate> {
        let start_date = parse_optional_date("start_date", self.start_date.as_deref())?;
        let due_date = parse_optional_date("due_date", self.due_date.as_deref())?;
        Ok(Issue {
            id: self.id,
            project: ReferenceDto::into_domain(self.project),
            status: ReferenceDto::into_domain(self.status),
            assigned_to: self.assigned_to.map(ReferenceDto::into_domain),
            start_date,
            due_date,
            updated_on: self.updated_on,
        })
    }
}

impl ReferenceDto {
    fn into_domain(self) -> crate::domain::Reference {
        crate::domain::Reference {
            id: self.id,
            name: self.name,
        }
    }
}

fn parse_optional_date(
    field: &'static str,
    raw: Option<&str>,
) -> Result<Option<chrono::NaiveDate>, InvalidDate> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map(Some)
        .map_err(|_| InvalidDate {
            field,
            value: raw.to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn response(value: serde_json::Value) -> IssuesResponse {
        serde_json::from_value(value).expect("test payload must deserialize")
    }

    #[test]
    fn deserializes_minimal_issue_payload() {
        let value = json!({
            "issues": [{
                "id": 381,
                "project": {"id": 12, "name": "Orchestra"},
                "status": {"id": 3, "name": "In progress"},
                "assigned_to": {"id": 17, "name": "Ivan Ivanov"},
                "start_date": "2026-07-13",
                "due_date": "2026-07-24",
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1,
            "offset": 0,
            "limit": 100
        });
        let parsed = response(value);
        assert_eq!(parsed.total_count, 1);
        let issue = parsed.issues[0]
            .clone()
            .into_domain()
            .expect("dates are valid");
        assert_eq!(issue.id, 381);
        assert_eq!(issue.project.name, "Orchestra");
        assert_eq!(
            issue.due_date,
            Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 24).expect("valid date"))
        );
    }

    #[test]
    fn ignores_subject_description_and_unknown_fields() {
        let value = json!({
            "issues": [{
                "id": 1,
                "project": {"id": 1, "name": "P"},
                "status": {"id": 3, "name": "S"},
                "assigned_to": null,
                "subject": "secret title",
                "description": "secret body",
                "journals": [{"id": 9}],
                "attachments": [{"id": 9}],
                "custom_fields": {"password": "nope"},
                "start_date": null,
                "due_date": null,
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1
        });
        let parsed = response(value);
        assert_eq!(parsed.issues.len(), 1);
        let issue = parsed.issues[0].clone().into_domain().expect("no dates");
        assert_eq!(issue.start_date, None);
        assert_eq!(issue.due_date, None);
        assert_eq!(issue.assigned_to, None);
    }

    #[test]
    fn treats_empty_date_strings_as_missing() {
        let value = json!({
            "issues": [{
                "id": 2,
                "project": {"id": 1, "name": "P"},
                "status": {"id": 3, "name": "S"},
                "start_date": "",
                "due_date": "",
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1
        });
        let parsed = response(value);
        let issue = parsed.issues[0]
            .clone()
            .into_domain()
            .expect("empty dates are missing");
        assert_eq!(issue.start_date, None);
        assert_eq!(issue.due_date, None);
    }

    #[test]
    fn rejects_malformed_dates() {
        let value = json!({
            "issues": [{
                "id": 3,
                "project": {"id": 1, "name": "P"},
                "status": {"id": 3, "name": "S"},
                "start_date": "13/07/2026",
                "due_date": null,
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1
        });
        let parsed = response(value);
        let error = parsed.issues[0]
            .clone()
            .into_domain()
            .expect_err("bad date");
        assert_eq!(error.field, "start_date");
        assert_eq!(error.value, "13/07/2026");
    }

    #[test]
    fn deserializes_issue_statuses() {
        let value = json!({
            "issue_statuses": [
                {"id": 1, "name": "New", "is_closed": false},
                {"id": 3, "name": "In progress", "is_closed": false},
                {"id": 5, "name": "Closed", "is_closed": true}
            ]
        });
        let parsed: IssueStatusesResponse = serde_json::from_value(value).expect("valid payload");
        assert_eq!(parsed.issue_statuses.len(), 3);
        assert!(parsed.issue_statuses[2].is_closed);
    }

    #[test]
    fn defaults_missing_pagination_fields() {
        let value = json!({
            "issues": [],
            "total_count": 0
        });
        let parsed = response(value);
        assert_eq!(parsed.offset, 0);
        assert_eq!(parsed.limit, 0);
    }
}
