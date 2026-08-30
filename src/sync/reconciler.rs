// "CalDAV"/"SQLite" are proper nouns that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Compares desired calendar objects against the current state to derive a plan.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};

use crate::{
    calendar::{event_dates, parse_identity},
    error::Error,
    nextcloud::multistatus::Resource,
    state::ManagedObject,
    sync::managed_name::ManagedResourceName,
};

use super::planner::{
    DesiredEvent, PlannedDelete, PlannedLegacyDelete, PlannedLegacyTruncate, PlannedUpdate,
    RenderedEvent, StateObjectKey, SyncPlan,
};

/// A remote (live) object merged with its SQLite metadata. Owned by the single
/// mutable map that reconciliation consumes in one pass.
struct RemoteObject {
    /// CalDAV resource file name (the ownership key).
    name: String,
    kind: String,
    object_id: String,
    uid: String,
    owned: bool,
    /// The stored payload hash (SQLite), if a state row exists.
    state_hash: Option<String>,
    /// The stored ETag (SQLite), if a state row exists.
    state_etag: Option<crate::nextcloud::EntityTag>,
    sequence: Option<u32>,
    live_etag: crate::nextcloud::EntityTag,
    /// Raw `calendar-data` for legacy cutover classification.
    calendar_data: Option<String>,
}

/// Reconciles the desired events against what is currently present.
///
/// All objects are keyed by their CalDAV resource **name** (the file name), which
/// is the ownership key the service controls (`rm-{source_id}-*`). This avoids any
/// dependence on the absolute DAV href, which varies per deployment.
///
/// * `current` — objects observed in the calendar (`calendar-query REPORT`); only names
///   that parse as this source's canonical managed names are considered.
/// * `state` — reliable rows from SQLite.
///
/// An object is left untouched (NoOp) only when its stored payload hash matches
/// the desired one **and** the live ETag still matches the stored ETag; any
/// manual change on the Nextcloud side (live ETag drift) therefore forces an
/// update back to the desired state.
///
/// A SQLite row whose resource is absent from the live calendar is recorded in
/// [`SyncPlan::orphaned_state`]: the row is stale metadata, never a deletion
/// request. The live listing is the source of truth for existence; if a
/// managed object was removed by hand it will simply be re-created because its
/// name is missing from `current`.
///
/// # Errors
///
/// Returns [`Error::OwnershipConflict`] when a canonical managed object in the
/// calendar does not carry the expected UID and ownership markers, and
/// [`Error::CalendarPayload`] when an event has no `SEQUENCE` to bump.
pub fn reconcile(
    source_id: &str,
    desired: Vec<DesiredEvent>,
    current: &[Resource],
    state: &[ManagedObject],
    today: NaiveDate,
    timezone: chrono_tz::Tz,
    dtstamp: DateTime<Utc>,
) -> Result<SyncPlan, Error> {
    let mut plan = SyncPlan::default();

    // Single mutable remote map: live objects merged with SQLite metadata.
    let mut remote: HashMap<String, RemoteObject> = HashMap::with_capacity(current.len());
    for resource in current {
        let name = resource_name_from_href(&resource.href);
        // Strict full-name parse: trailing garbage or another source id is never
        // treated as a managed object.
        let Ok(managed) = ManagedResourceName::parse(source_id, name) else {
            continue;
        };
        let calendar_data = resource.calendar_data.clone();
        let identity = parse_identity(calendar_data.as_deref().unwrap_or_default())
            .map_err(Error::CalendarPayload)?;
        let expected_uid = managed.uid();
        let owned = identity.uid == expected_uid
            && identity.owner.as_deref() == Some("redmine-nextcloud-sync")
            && identity.source_id.as_deref() == Some(source_id);
        // Frozen past member days are immutable forever: they stay in the
        // calendar and in SQLite but never enter mutable reconciliation.
        if managed.kind() == crate::sync::ManagedKind::MemberDay {
            let object_date = member_day_object_date(managed.object_id());
            if object_date.is_some_and(|date| date < today) {
                plan.frozen_past_ignored += 1;
                continue;
            }
        }
        let live_etag = resource
            .etag
            .clone()
            .ok_or_else(|| Error::MissingEntityTag {
                resource: name.to_owned(),
            })?;
        if remote
            .insert(
                name.to_owned(),
                RemoteObject {
                    name: name.to_owned(),
                    kind: managed.kind().as_str().to_owned(),
                    object_id: managed.object_id().to_owned(),
                    uid: expected_uid,
                    owned,
                    state_hash: None,
                    state_etag: None,
                    sequence: Some(identity.sequence),
                    live_etag,
                    calendar_data,
                },
            )
            .is_some()
        {
            return Err(Error::CalDavProtocol(format!(
                "duplicate resource in calendar-query response: {name}"
            )));
        }
    }

    // Merge SQLite rows into the same map (one pass over state). Rows whose
    // resource is absent from the live calendar are stale metadata, never a
    // deletion request: they are recorded for cleanup only.
    merge_state_rows(&mut remote, state, source_id, &mut plan);

    // One pass over the desired set: each object is consumed from the map.
    reconcile_desired(desired, &mut remote, dtstamp, &mut plan)?;

    // Whatever remains in the map is stale member-day rows (deleted) or legacy
    // task/summary objects (classified for the one-time cutover).
    classify_stale(remote, today, timezone, dtstamp, &mut plan)?;

    Ok(plan)
}

fn merge_state_rows(
    remote: &mut HashMap<String, RemoteObject>,
    state: &[ManagedObject],
    source_id: &str,
    plan: &mut SyncPlan,
) {
    for row in state.iter().filter(|row| row.source_id == source_id) {
        let name = resource_name_from_href(&row.href);
        if let Some(entry) = remote.get_mut(name) {
            entry.state_hash = Some(row.payload_hash.clone());
            entry.state_etag.clone_from(&row.etag);
        } else {
            plan.orphaned_state.push(StateObjectKey {
                kind: row.object_kind.clone(),
                object_id: row.object_id.clone(),
            });
        }
    }
}

fn reconcile_desired(
    desired: Vec<DesiredEvent>,
    remote: &mut HashMap<String, RemoteObject>,
    dtstamp: DateTime<Utc>,
    plan: &mut SyncPlan,
) -> Result<(), Error> {
    for event in desired {
        match remote.remove(event.name()) {
            None => {
                plan.creates.push(render_desired(event, 0, dtstamp)?);
            }
            Some(remote_object) => {
                // Ownership must be provable from the live object: canonical
                // name + expected UID + both ownership markers.
                if !remote_object.owned || remote_object.uid != event.uid() {
                    return Err(Error::OwnershipConflict {
                        name: event.name().to_owned(),
                    });
                }
                let hash_matches = remote_object
                    .state_hash
                    .as_deref()
                    .is_some_and(|stored| *stored == event.payload_hash);
                // No reliable state row: the object is re-adopted (update).
                let etag_matches = remote_object
                    .state_etag
                    .as_ref()
                    .is_some_and(|stored| *stored == remote_object.live_etag);
                if !(hash_matches && etag_matches) {
                    let sequence = remote_object.sequence.ok_or_else(|| {
                        Error::CalendarPayload(format!("{} has no SEQUENCE", event.name()))
                    })?;
                    plan.updates.push(PlannedUpdate {
                        event: render_desired(event, sequence.saturating_add(1), dtstamp)?,
                        etag: remote_object.live_etag,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Classifies leftover (no longer desired) live objects: member-day rows are
/// deleted; legacy task/summary objects go through the one-time cutover rules.
fn classify_stale(
    remote: HashMap<String, RemoteObject>,
    today: NaiveDate,
    timezone: chrono_tz::Tz,
    dtstamp: DateTime<Utc>,
    plan: &mut SyncPlan,
) -> Result<(), Error> {
    for (name, object) in remote {
        if !object.owned {
            return Err(Error::OwnershipConflict { name });
        }
        match crate::sync::ManagedKind::parse_kind(&object.kind) {
            Some(crate::sync::ManagedKind::MemberDay) => {
                plan.deletes.push(PlannedDelete {
                    kind: object.kind,
                    object_id: object.object_id,
                    name,
                    uid: object.uid,
                    etag: object.live_etag,
                });
            }
            Some(_) => classify_legacy(object, today, timezone, dtstamp, plan)?,
            None => {
                return Err(Error::CalDavProtocol(format!(
                    "unknown managed kind {kind:?} for resource {name}",
                    kind = object.kind
                )));
            }
        }
    }
    Ok(())
}

/// One-time legacy cutover: a legacy object ending before today is frozen past
/// history (kept, its metadata dropped); one starting at/after today is
/// replaced by member-day rows and deleted; one straddling today is truncated
/// to `DTEND = today` with a single update.
fn classify_legacy(
    object: RemoteObject,
    today: NaiveDate,
    timezone: chrono_tz::Tz,
    dtstamp: DateTime<Utc>,
    plan: &mut SyncPlan,
) -> Result<(), Error> {
    let dates = object
        .calendar_data
        .as_deref()
        .and_then(|data| event_dates(data, timezone))
        .ok_or_else(|| {
            Error::CalDavProtocol(format!(
                "legacy object {} has no parseable DTSTART; refusing to migrate it",
                object.uid
            ))
        })?;
    let name = object.name.clone();
    if dates.end_exclusive.is_some_and(|end| end <= today) {
        // Past-only legacy object: frozen forever, keep the calendar row.
        plan.orphaned_state.push(StateObjectKey {
            kind: object.kind,
            object_id: object.object_id,
        });
        return Ok(());
    }
    if dates.start >= today {
        // Future-only legacy object: member-day rows cover it from today on.
        plan.legacy_deletes.push(PlannedLegacyDelete {
            kind: object.kind,
            object_id: object.object_id,
            name,
            uid: object.uid,
            etag: object.live_etag,
        });
        return Ok(());
    }
    plan.legacy_truncations
        .push(truncate_legacy(object, name, dates.start, today, dtstamp)?);
    Ok(())
}

/// Re-renders a straddling legacy payload with `DTEND = today` (inclusive)
/// and the bumped `SEQUENCE`, preserving all other properties.
fn truncate_legacy(
    object: RemoteObject,
    name: String,
    original_start: NaiveDate,
    today: NaiveDate,
    dtstamp: DateTime<Utc>,
) -> Result<PlannedLegacyTruncate, Error> {
    let calendar_data = object.calendar_data.clone().ok_or_else(|| {
        Error::CalDavProtocol(format!("legacy object {name} has no calendar-data"))
    })?;
    let next_day = today
        .checked_add_days(chrono::Days::new(1))
        .ok_or_else(|| Error::CalendarPayload("today overflows the date range".to_owned()))?;
    let sequence = object
        .sequence
        .ok_or_else(|| Error::CalendarPayload(format!("legacy object {name} has no SEQUENCE")))?;
    let ics = crate::calendar::truncate_event_dates(
        &calendar_data,
        original_start,
        next_day,
        dtstamp,
        sequence.saturating_add(1),
    )
    .map_err(Error::CalendarPayload)?;
    Ok(PlannedLegacyTruncate {
        kind: object.kind,
        object_id: object.object_id,
        name,
        uid: object.uid,
        etag: object.live_etag,
        ics,
    })
}

/// Renders a desired event's ICS in place (lazy serialization: only objects
/// that actually change are rendered).
fn render_desired(
    event: DesiredEvent,
    sequence: u32,
    dtstamp: chrono::DateTime<chrono::Utc>,
) -> Result<RenderedEvent, Error> {
    let ics = event
        .spec
        .render(dtstamp, sequence)
        .map_err(|error| Error::CalendarPayload(format!("{}: {error}", event.name())))?
        .ics;
    Ok(RenderedEvent {
        desired: event,
        sequence,
        ics,
    })
}

/// Extracts the trailing file name from a DAV href.
fn resource_name_from_href(href: &str) -> &str {
    href.rsplit('/').next().unwrap_or(href)
}

/// The calendar date encoded in a member-day storage id (`"{user_id}:{YYYYMMDD}"`).
fn member_day_object_date(object_id: &str) -> Option<chrono::NaiveDate> {
    let date_part = object_id.split_once(':')?.1;
    chrono::NaiveDate::parse_from_str(date_part, "%Y%m%d").ok()
}

#[cfg(test)]
mod tests {
    use crate::{
        calendar::ColorPalette,
        domain::{Issue, Reference, TeamMember},
        domain::{MemberDayProjection, build_member_day_projection, projection_window},
        nextcloud::multistatus::Resource,
        state::ManagedObject,
        sync::planner::{PlanInput, plan_member_day_events},
    };

    use super::*;
    use crate::nextcloud::EntityTag;
    use chrono::{NaiveDate, TimeZone, Utc};

    const SOURCE: &str = "alt-orchestra";

    fn test_etag(raw: &str) -> Option<EntityTag> {
        EntityTag::parse(&format!("\"{raw}\""))
            .map(Some)
            .expect("valid tag")
    }

    fn test_today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, 25).expect("date")
    }

    fn test_dtstamp() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
            .single()
            .expect("ts")
    }

    fn colors() -> ColorPalette {
        ColorPalette {
            free: "#607D8B".into(),
            low: "#43A047".into(),
            normal: "#F9A825".into(),
            high: "#E53935".into(),
            overdue: "#000000".into(),
        }
    }

    fn member(id: u64) -> TeamMember {
        TeamMember {
            redmine_user_id: id,
            display_name: format!("M{id}"),
            enabled: true,
        }
    }

    fn issue(id: u64, due_day: u32) -> Issue {
        Issue {
            id,
            project: Reference {
                id: 12,
                name: "P".into(),
            },
            status: Reference {
                id: 3,
                name: "В работе".into(),
            },
            assigned_to: Some(Reference {
                id: 17,
                name: "A".into(),
            }),
            start_date: None,
            due_date: Some(NaiveDate::from_ymd_opt(2026, 7, due_day).expect("date")),
            created_on: Utc
                .with_ymd_and_hms(2026, 7, 15, 10, 0, 0)
                .single()
                .expect("ts"),
            updated_on: Utc
                .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
                .single()
                .expect("ts"),
        }
    }

    static TEST_BASE_URL: std::sync::OnceLock<url::Url> = std::sync::OnceLock::new();

    fn desired_for(issue_id: u64) -> Vec<DesiredEvent> {
        let input = PlanInput {
            source_id: SOURCE,
            redmine_base_url: TEST_BASE_URL
                .get_or_init(|| url::Url::parse("https://r.test/").expect("valid URL")),
            issues: &[issue(issue_id, 24)],
            team: &[member(17)],
            in_progress_status_ids: &[3],
            additional_calendar_status_ids: &[],
            today: NaiveDate::from_ymd_opt(2026, 7, 25).expect("date"),
            calendar_days_ahead: 4,
            timezone: chrono_tz::Tz::UTC,
            colors: &colors(),
            dtstamp: Utc
                .with_ymd_and_hms(2026, 7, 13, 9, 0, 0)
                .single()
                .expect("ts"),
        };
        let window = projection_window(input.today, input.calendar_days_ahead).expect("window");
        let projection: MemberDayProjection = build_member_day_projection(
            input.issues,
            input.team,
            input.in_progress_status_ids,
            input.additional_calendar_status_ids,
            window,
            input.timezone,
        );
        plan_member_day_events(&input, &projection).expect("valid plan")
    }

    fn state_row(name: &str, kind: &str, hash: &str) -> ManagedObject {
        let managed = ManagedResourceName::parse(SOURCE, name).expect("canonical test name");
        ManagedObject {
            source_id: SOURCE.into(),
            object_kind: kind.into(),
            object_id: managed.object_id().to_owned(),
            href: format!("/remote.php/dav/calendars/x/team/{name}"),
            uid: format!("rm-{SOURCE}-{name}"),
            etag: test_etag("e"),
            payload_hash: hash.into(),
            sequence: 1,
        }
    }

    /// Renders the desired event's own iCalendar body and extracts its UID.
    fn uid_of(event: &DesiredEvent) -> String {
        crate::sync::ManagedResourceName::parse(SOURCE, event.name())
            .expect("canonical name")
            .uid()
    }

    #[test]
    fn empty_calendar_yields_creates_only() {
        let desired = desired_for(381);
        let desired_len = desired.len();
        let plan = reconcile(
            SOURCE,
            desired,
            &[],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert_eq!(plan.creates.len(), desired_len);
        assert!(plan.updates.is_empty());
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn sqlite_row_does_not_hide_missing_calendar_resource() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(event.name(), event.kind().as_str(), &event.payload_hash))
            .collect();
        let desired_len = desired.len();
        let plan = reconcile(
            SOURCE,
            desired,
            &[],
            &state,
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert_eq!(plan.creates.len(), desired_len);
        assert_eq!(plan.orphaned_state.len(), desired_len);
    }

    #[test]
    fn identical_state_yields_no_operations() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(event.name(), event.kind().as_str(), &event.payload_hash))
            .collect();
        let current: Vec<Resource> = desired
            .iter()
            .map(|event| Resource {
                href: event.name().to_owned(),
                etag: test_etag("e"),
                content_type: None,
                calendar_data: Some(owned_payload(&uid_of(event))),
            })
            .collect();
        let plan = reconcile(
            SOURCE,
            desired,
            &current,
            &state,
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.creates.is_empty());
        assert!(plan.updates.is_empty());
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn changed_hash_yields_update() {
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(event.name(), event.kind().as_str(), "stale-hash"))
            .collect();
        let desired_len = desired.len();
        let current: Vec<Resource> = desired
            .iter()
            .map(|event| Resource {
                href: event.name().to_owned(),
                etag: test_etag("live"),
                content_type: None,
                calendar_data: Some(owned_payload(&uid_of(event))),
            })
            .collect();
        let plan = reconcile(
            SOURCE,
            desired,
            &current,
            &state,
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert_eq!(plan.updates.len(), desired_len);
        assert!(plan.creates.is_empty());
        assert!(plan.updates.iter().all(|update| {
            update.event.sequence == 2 && update.event.ics.contains("SEQUENCE:2\r\n")
        }));
    }

    #[test]
    fn stale_state_object_is_deleted() {
        let desired: Vec<DesiredEvent> = vec![];
        let state = vec![state_row("rm-alt-orchestra-issue-381.ics", "task", "hash")];
        let plan = reconcile(
            SOURCE,
            desired,
            &[],
            &state,
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.deletes.is_empty());
        assert_eq!(plan.orphaned_state[0].object_id, "381");
    }

    #[test]
    fn calendar_only_object_without_hash_is_updated_not_created() {
        // A managed object exists in the calendar but not in SQLite (state lost):
        // it must be re-written (update), never deleted blindly.
        let desired = desired_for(381);
        let current = vec![Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-member-day-17-20260725.ics"
                .into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(owned_payload(&format!(
                "rm-{SOURCE}-member-day-17-20260725@redmine-nextcloud-sync"
            ))),
        }];
        let plan = reconcile(
            SOURCE,
            desired,
            &current,
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        // The member day is present in the calendar -> update, not create.
        assert!(
            plan.updates
                .iter()
                .any(|u| u.event.desired.object_id() == "17:20260725")
        );
        assert!(
            !plan
                .creates
                .iter()
                .any(|c| c.desired.object_id() == "17:20260725")
        );
    }

    #[test]
    fn foreign_resource_is_never_deleted() {
        let desired = desired_for(381);
        let foreign = Resource {
            href: "/remote.php/dav/calendars/x/team/manual-meeting.ics".into(),
            etag: test_etag("f"),
            content_type: None,
            calendar_data: None,
        };
        let plan = reconcile(
            SOURCE,
            desired,
            &[foreign],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn other_source_object_is_never_deleted() {
        let desired = desired_for(381);
        let other = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-other-source-issue-1.ics".into(),
            etag: test_etag("o"),
            content_type: None,
            calendar_data: None,
        };
        let plan = reconcile(
            SOURCE,
            desired,
            &[other],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn live_etag_drift_forces_update() {
        // Stored hash still matches the desired payload, but the object was
        // manually edited in Nextcloud (live ETag != stored ETag): the service
        // must rewrite it, never treat it as unchanged.
        let desired = desired_for(381);
        let state: Vec<ManagedObject> = desired
            .iter()
            .map(|event| state_row(event.name(), event.kind().as_str(), &event.payload_hash))
            .collect();
        let current: Vec<Resource> = desired
            .iter()
            .map(|event| Resource {
                href: event.name().to_owned(),
                etag: test_etag("manually-changed"),
                content_type: None,
                calendar_data: Some(owned_payload(&uid_of(event))),
            })
            .collect();
        let plan = reconcile(
            SOURCE,
            desired,
            &current,
            &state,
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.creates.is_empty());
        assert_eq!(plan.updates.len(), state.len());
    }

    /// A payload carrying the service's UID and both ownership markers.
    fn owned_payload(uid: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nSEQUENCE:1\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:{SOURCE}\r\nEND:VEVENT\r\nEND:VCALENDAR"
        )
    }

    #[test]
    fn unowned_object_with_canonical_name_is_a_conflict() {
        // The name is canonical for this source, but the live payload lost its
        // ownership markers (e.g. manually stripped): never rewrite it.
        let desired = desired_for(381);
        let current = vec![Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-381.ics".into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync\r\nSEQUENCE:0\r\nEND:VEVENT\r\nEND:VCALENDAR".into()),
        }];
        let result = reconcile(
            SOURCE,
            desired,
            &current,
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        );
        assert!(
            matches!(result, Err(Error::OwnershipConflict { .. })),
            "expected OwnershipConflict, got {result:?}"
        );
    }

    #[test]
    fn uid_mismatch_with_canonical_name_is_a_conflict() {
        // Canonical name, ownership markers present, but the UID belongs to a
        // different object: this is someone else's event wearing our file name.
        let desired = desired_for(381);
        let current = vec![Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-381.ics".into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(owned_payload(&format!(
                "rm-{SOURCE}-issue-999@redmine-nextcloud-sync"
            ))),
        }];
        let result = reconcile(
            SOURCE,
            desired,
            &current,
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        );
        assert!(
            matches!(result, Err(Error::OwnershipConflict { .. })),
            "expected OwnershipConflict, got {result:?}"
        );
    }

    #[test]
    fn stale_object_with_wrong_uid_is_not_deleted() {
        let current = vec![Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-381.ics".into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(owned_payload(&format!(
                "rm-{SOURCE}-issue-999@redmine-nextcloud-sync"
            ))),
        }];
        let result = reconcile(
            SOURCE,
            vec![],
            &current,
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        );
        assert!(matches!(result, Err(Error::OwnershipConflict { .. })));
    }

    #[test]
    fn trailing_garbage_name_is_never_touched() {
        // `rm-alt-orchestra-member-day-17-20260725-copy.ics` is not a canonical
        // managed name: it must be ignored entirely (no update, no delete). The
        // real member day is desired and absent from the calendar, so it is
        // created; the garbage object itself is never touched.
        let desired = desired_for(381);
        let garbage = Resource {
            href:
                "/remote.php/dav/calendars/x/team/rm-alt-orchestra-member-day-17-20260725-copy.ics"
                    .into(),
            etag: test_etag("g"),
            content_type: None,
            calendar_data: None,
        };
        let plan = reconcile(
            SOURCE,
            desired,
            &[garbage],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.deletes.is_empty());
        assert!(plan.updates.is_empty());
        assert!(
            plan.creates
                .iter()
                .any(|c| c.desired.object_id() == "17:20260725")
        );
    }

    #[test]
    fn past_member_day_is_frozen_and_untouched() {
        // A past member day (date < today) is immutable forever: it is never
        // updated, deleted or re-created, even without a state row.
        let desired = desired_for(381);
        let past = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-member-day-17-20260724.ics"
                .into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(owned_payload(&format!(
                "rm-{SOURCE}-member-day-17-20260724@redmine-nextcloud-sync"
            ))),
        };
        let plan = reconcile(
            SOURCE,
            desired.clone(),
            &[past],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.deletes.is_empty());
        assert!(plan.updates.is_empty());
        assert!(
            !plan
                .creates
                .iter()
                .any(|c| c.desired.object_id() == "17:20260724")
        );

        // A past member day state row is stale metadata, not a deletion request.
        let state = vec![state_row(
            "rm-alt-orchestra-member-day-17-20260724.ics",
            "member_day",
            "hash",
        )];
        let plan = reconcile(
            SOURCE,
            desired,
            &[],
            &state,
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.deletes.is_empty());
        assert_eq!(plan.orphaned_state.len(), 1);
    }

    /// A legacy task event whose range ends before today is frozen past
    /// history: never updated, deleted or re-created.
    #[test]
    fn legacy_past_only_object_is_frozen() {
        let desired = desired_for(381);
        let past_task = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-381.ics".into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:rm-alt-orchestra-issue-381@redmine-nextcloud-sync\r\nDTSTART;VALUE=DATE:20260701\r\nDTEND;VALUE=DATE:20260725\r\nSEQUENCE:3\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:alt-orchestra\r\nEND:VEVENT\r\nEND:VCALENDAR".into(),
            ),
        };
        let plan = reconcile(
            SOURCE,
            desired,
            &[past_task],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert!(plan.deletes.is_empty());
        assert!(plan.updates.is_empty());
        assert!(plan.legacy_truncations.is_empty());
        assert!(plan.legacy_deletes.is_empty());
    }

    /// A legacy task event fully in the future is deleted on cutover: member-day
    /// rows replace it from today onward.
    #[test]
    fn legacy_future_only_object_is_deleted() {
        let desired = desired_for(381);
        let future_task = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-400.ics".into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:rm-alt-orchestra-issue-400@redmine-nextcloud-sync\r\nDTSTART;VALUE=DATE:20260725\r\nDTEND;VALUE=DATE:20260815\r\nSEQUENCE:3\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:alt-orchestra\r\nEND:VEVENT\r\nEND:VCALENDAR".into(),
            ),
        };
        let plan = reconcile(
            SOURCE,
            desired,
            &[future_task],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert_eq!(plan.legacy_deletes.len(), 1);
        assert_eq!(plan.legacy_deletes[0].object_id, "400");
        assert!(plan.deletes.is_empty());
    }

    /// A legacy task event straddling today is truncated once: `DTEND` becomes
    /// today (inclusive), the sequence bumps, identity and ownership survive.
    #[test]
    fn legacy_crossing_object_is_truncated_to_today() {
        let desired = desired_for(381);
        let crossing_task = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-402.ics".into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(
                "BEGIN:VCALENDAR\r\nPRODID:-//x//y//EN\r\nBEGIN:VEVENT\r\nUID:rm-alt-orchestra-issue-402@redmine-nextcloud-sync\r\nDTSTART;VALUE=DATE:20260720\r\nDTEND;VALUE=DATE:20260815\r\nSUMMARY:[Ivan] RM#402 high load (3)\r\nSEQUENCE:3\r\nLAST-MODIFIED:20260720T090000Z\r\nX-SYNC-OWNER:redmine-nextcloud-sync\r\nX-REDMINE-SOURCE-ID:alt-orchestra\r\nEND:VEVENT\r\nEND:VCALENDAR".into(),
            ),
        };
        let plan = reconcile(
            SOURCE,
            desired,
            &[crossing_task],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        )
        .expect("plan");
        assert_eq!(plan.legacy_truncations.len(), 1);
        let truncation = &plan.legacy_truncations[0];
        assert_eq!(truncation.object_id, "402");
        // The PUT body carries the truncated end date (today, inclusive) and
        // the bumped sequence.
        assert!(truncation.ics.contains("DTSTART;VALUE=DATE:20260720"));
        // today (2026-07-25) inclusive -> DTEND is the exclusive next day.
        assert!(truncation.ics.contains("DTEND;VALUE=DATE:20260726"));
        assert!(truncation.ics.contains("SEQUENCE:4\r\n"));
        assert!(
            truncation
                .ics
                .contains("UID:rm-alt-orchestra-issue-402@redmine-nextcloud-sync")
        );
        assert!(
            truncation
                .ics
                .contains("X-SYNC-OWNER:redmine-nextcloud-sync")
        );
        assert!(truncation.ics.contains("X-REDMINE-SOURCE-ID:alt-orchestra"));
        assert!(
            truncation
                .ics
                .contains("SUMMARY:[Ivan] RM#402 high load (3)")
        );
        // Nothing else is deleted or updated.
        assert!(plan.deletes.is_empty());
        assert!(plan.updates.is_empty());
    }

    /// A legacy object whose ownership markers were stripped is a conflict, not
    /// a deletion: the service never touches objects it cannot prove its own.
    #[test]
    fn legacy_unowned_object_is_a_conflict() {
        let desired = desired_for(381);
        let unowned_task = Resource {
            href: "/remote.php/dav/calendars/x/team/rm-alt-orchestra-issue-404.ics".into(),
            etag: test_etag("live"),
            content_type: None,
            calendar_data: Some(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:rm-alt-orchestra-issue-404@redmine-nextcloud-sync\r\nDTSTART;VALUE=DATE:20260725\r\nDTEND;VALUE=DATE:20260815\r\nSEQUENCE:3\r\nEND:VEVENT\r\nEND:VCALENDAR".into(),
            ),
        };
        let result = reconcile(
            SOURCE,
            desired,
            &[unowned_task],
            &[],
            test_today(),
            chrono_tz::Tz::UTC,
            test_dtstamp(),
        );
        assert!(matches!(result, Err(Error::OwnershipConflict { .. })));
    }
}
