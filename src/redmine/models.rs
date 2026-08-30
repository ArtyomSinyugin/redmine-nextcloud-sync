use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer};

use crate::domain::Issue;

/// Wire model of `GET /issues.json` pagination envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct IssuesResponse {
    pub issues: Vec<IssueDto>,
    pub total_count: u64,
    pub offset: u64,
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
    #[serde(default, deserialize_with = "deserialize_optional_date")]
    pub start_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "deserialize_optional_date")]
    pub due_date: Option<NaiveDate>,
    pub created_on: DateTime<Utc>,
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

impl IssueDto {
    /// Convert the validated transport model into the domain model.
    pub fn into_domain(self) -> Issue {
        Issue {
            id: self.id,
            project: ReferenceDto::into_domain(self.project),
            status: ReferenceDto::into_domain(self.status),
            assigned_to: self.assigned_to.map(ReferenceDto::into_domain),
            start_date: self.start_date,
            due_date: self.due_date,
            created_on: self.created_on,
            updated_on: self.updated_on,
        }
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

fn deserialize_optional_date<'de, D>(deserializer: D) -> Result<Option<NaiveDate>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .filter(|value| !value.is_empty())
        .map(|value| {
            NaiveDate::parse_from_str(&value, "%Y-%m-%d").map_err(serde::de::Error::custom)
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn response(mut value: serde_json::Value) -> IssuesResponse {
        let object = value.as_object_mut().expect("response object");
        object.entry("offset").or_insert_with(|| json!(0));
        object.entry("limit").or_insert_with(|| json!(100));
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
                "created_on": "2026-07-10T08:30:00.000Z",
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1,
            "offset": 0,
            "limit": 100
        });
        let parsed = response(value);
        assert_eq!(parsed.total_count, 1);
        let issue = parsed.issues[0].clone().into_domain();
        assert_eq!(issue.id, 381);
        assert_eq!(issue.project.name, "Orchestra");
        assert_eq!(
            issue.created_on,
            DateTime::parse_from_rfc3339("2026-07-10T08:30:00.000Z")
                .expect("valid timestamp")
                .with_timezone(&Utc)
        );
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
                "created_on": "2026-07-10T08:30:00.000Z",
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1
        });
        let parsed = response(value);
        assert_eq!(parsed.issues.len(), 1);
        let issue = parsed.issues[0].clone().into_domain();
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
                "created_on": "2026-07-10T08:30:00.000Z",
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1
        });
        let parsed = response(value);
        let issue = parsed.issues[0].clone().into_domain();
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
                "created_on": "2026-07-10T08:30:00.000Z",
                "updated_on": "2026-07-13T09:00:00.000Z"
            }],
            "total_count": 1
        });
        assert!(serde_json::from_value::<IssuesResponse>(value).is_err());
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
}
