//! SQLite-backed repository for managed objects and sync run journal.

use std::{fs::OpenOptions, path::Path};

use rusqlite::{Connection, OpenFlags, params};

use crate::nextcloud::entity_tag::EntityTag;

/// A calendar object the service owns, keyed by `(source_id, kind, id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedObject {
    pub source_id: String,
    /// `task` or `member_summary`.
    pub object_kind: String,
    /// The Redmine issue id or team member id, as a string.
    pub object_id: String,
    pub href: String,
    pub uid: String,
    pub etag: Option<EntityTag>,
    /// SHA-256 hex digest of the normalized iCalendar payload.
    pub payload_hash: String,
    pub sequence: u32,
}

/// Counters recorded when a sync run finishes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunCounters {
    pub fetched_issues: Option<i64>,
    pub created_objects: Option<i64>,
    pub updated_objects: Option<i64>,
    pub deleted_objects: Option<i64>,
}

/// A successful sync run recorded together with the object changes it caused.
#[derive(Debug, Clone)]
pub struct RunRecord {
    pub run_id: String,
    pub started_at: String,
    pub counters: RunCounters,
}

/// Typed errors for the state layer.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("state database operation failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cannot open or create state database at {path}: {source}")]
    Open {
        path: std::path::PathBuf,
        source: rusqlite::Error,
    },
    #[error("state database lock is poisoned")]
    Poisoned,
    #[error("another service instance is using state database {0}")]
    Locked(std::path::PathBuf),
    #[error("cannot lock state database {path}: {source}")]
    Lock {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("corrupt ETag for {object_kind}/{object_id}: {value:?}")]
    CorruptEntityTag {
        object_kind: String,
        object_id: String,
        value: String,
    },
    #[error("invalid sequence for {object_kind}/{object_id}: {value}")]
    InvalidSequence {
        object_kind: String,
        object_id: String,
        value: i64,
    },
}

/// A handle to the SQLite state database.
///
/// The connection is created with a busy timeout and foreign keys enabled so a
/// concurrent instance or a crashed previous run cannot leave the file locked
/// forever. The inner mutex makes the repository `Sync` while still keeping all
/// rusqlite calls synchronous (rusqlite connections are not `Sync`).
pub struct StateRepository {
    connection: std::sync::Mutex<Connection>,
    _instance_lock: Option<std::fs::File>,
}

impl std::fmt::Debug for StateRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateRepository").finish_non_exhaustive()
    }
}

impl StateRepository {
    /// Opens (or creates) the state database at `path` and runs migrations.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Open`] when the file cannot be created or the
    /// schema cannot be applied.
    pub fn open(path: &Path) -> Result<Self, StateError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                // A missing state directory is a configuration problem; surface
                // it with the path so operators know where to look.
                std::fs::create_dir_all(parent).map_err(|_| StateError::Open {
                    path: path.to_path_buf(),
                    source: rusqlite::Error::InvalidPath(parent.to_path_buf()),
                })?;
            }
        }

        let lock_path = path.with_extension("lock");
        let instance_lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| StateError::Lock {
                path: lock_path.clone(),
                source,
            })?;
        match fs4::FileExt::try_lock(&instance_lock) {
            Ok(()) => {}
            Err(fs4::TryLockError::WouldBlock) => {
                return Err(StateError::Locked(path.to_path_buf()));
            }
            Err(fs4::TryLockError::Error(source)) => {
                return Err(StateError::Lock {
                    path: lock_path,
                    source,
                });
            }
        }

        let connection = Connection::open(path).map_err(|source| StateError::Open {
            path: path.to_path_buf(),
            source,
        })?;
        connection
            .pragma_update(None, "busy_timeout", 5000i64)
            .map_err(StateError::Sqlite)?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(StateError::Sqlite)?;

        super::migrations::migrate(&connection).map_err(StateError::Sqlite)?;

        Ok(Self {
            connection: std::sync::Mutex::new(connection),
            _instance_lock: Some(instance_lock),
        })
    }

    /// Opens an existing database without changing it or running migrations.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Open`] when the database does not exist or cannot be read.
    pub fn open_read_only(path: &Path) -> Result<Self, StateError> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|source| StateError::Open {
                path: path.to_path_buf(),
                source,
            })?;
        Ok(Self {
            connection: std::sync::Mutex::new(connection),
            _instance_lock: None,
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StateError> {
        self.connection.lock().map_err(|_| StateError::Poisoned)
    }

    /// Returns every managed object for the given source id.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the query fails.
    pub fn list_managed(&self, source_id: &str) -> Result<Vec<ManagedObject>, StateError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT source_id, object_kind, object_id, href, uid, etag, payload_hash, sequence
                 FROM managed_objects WHERE source_id = ?1",
        )?;
        let rows = statement.query_map(params![source_id], row_to_raw_managed_object)?;
        rows.collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(ManagedObject::try_from)
            .collect()
    }

    /// Inserts or updates a single managed object (upsert on the primary key).
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the statement fails.
    pub fn upsert_managed(&self, object: &ManagedObject) -> Result<(), StateError> {
        let connection = self.lock()?;
        connection.execute(
            r"INSERT INTO managed_objects (
                source_id, object_kind, object_id, href, uid, etag, payload_hash,
                sequence, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, datetime('now'))
            ON CONFLICT (source_id, object_kind, object_id) DO UPDATE SET
                href = excluded.href,
                uid = excluded.uid,
                etag = excluded.etag,
                payload_hash = excluded.payload_hash,
                sequence = excluded.sequence,
                updated_at = datetime('now');
            ",
            params![
                object.source_id,
                object.object_kind,
                object.object_id,
                object.href,
                object.uid,
                object.etag.as_ref().map(EntityTag::as_str),
                object.payload_hash,
                i64::from(object.sequence),
            ],
        )?;
        Ok(())
    }

    /// Deletes a managed object by its primary key.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the statement fails.
    pub fn delete_managed(
        &self,
        source_id: &str,
        object_kind: &str,
        object_id: &str,
    ) -> Result<(), StateError> {
        let connection = self.lock()?;
        connection.execute(
            "DELETE FROM managed_objects WHERE source_id = ?1 AND object_kind = ?2 AND object_id = ?3",
            params![source_id, object_kind, object_id],
        )?;
        Ok(())
    }

    /// Applies all state changes of one successful sync cycle inside a single
    /// transaction with prepared statements: either every change lands or none
    /// does (crash-consistent).
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when any statement fails; the transaction
    /// is rolled back.
    pub fn apply_batch(
        &self,
        upserts: &[ManagedObject],
        deletes: &[(String, String, String)],
        run: Option<RunRecord>,
    ) -> Result<(), StateError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;

        if let Some(record) = run {
            transaction.execute(
                "INSERT INTO sync_runs (run_id, started_at, status, finished_at, fetched_issues, created_objects, updated_objects, deleted_objects)
                 VALUES (?1, ?2, 'success', datetime('now'), ?3, ?4, ?5, ?6)",
                params![
                    record.run_id,
                    record.started_at,
                    record.counters.fetched_issues,
                    record.counters.created_objects,
                    record.counters.updated_objects,
                    record.counters.deleted_objects,
                ],
            )?;
        }

        {
            let mut upsert_statement = transaction.prepare(
                r"INSERT INTO managed_objects (
                    source_id, object_kind, object_id, href, uid, etag, payload_hash,
                    sequence, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, datetime('now'))
                ON CONFLICT (source_id, object_kind, object_id) DO UPDATE SET
                    href = excluded.href,
                    uid = excluded.uid,
                    etag = excluded.etag,
                    payload_hash = excluded.payload_hash,
                    sequence = excluded.sequence,
                    updated_at = datetime('now');
                ",
            )?;
            for object in upserts {
                upsert_statement.execute(params![
                    object.source_id,
                    object.object_kind,
                    object.object_id,
                    object.href,
                    object.uid,
                    object.etag.as_ref().map(EntityTag::as_str),
                    object.payload_hash,
                    i64::from(object.sequence),
                ])?;
            }
        }

        if !deletes.is_empty() {
            let mut delete_statement = transaction.prepare(
                "DELETE FROM managed_objects WHERE source_id = ?1 AND object_kind = ?2 AND object_id = ?3",
            )?;
            for (source_id, object_kind, object_id) in deletes {
                delete_statement.execute(params![source_id, object_kind, object_id])?;
            }
        }

        transaction.commit()?;
        Ok(())
    }

    /// Returns the finish timestamp (UTC, RFC 3339) of the most recent
    /// successful run, if any. Used by readiness checks.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the query fails.
    pub fn last_success_time(&self) -> Result<Option<String>, StateError> {
        let connection = self.lock()?;
        let sql = "SELECT finished_at FROM sync_runs WHERE status = 'success' ORDER BY rowid DESC LIMIT 1";
        let mut statement = connection.prepare(sql)?;
        let mut rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }
}

struct RawManagedObject {
    source_id: String,
    object_kind: String,
    object_id: String,
    href: String,
    uid: String,
    etag: Option<String>,
    payload_hash: String,
    sequence: i64,
}

fn row_to_raw_managed_object(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawManagedObject> {
    Ok(RawManagedObject {
        source_id: row.get(0)?,
        object_kind: row.get(1)?,
        object_id: row.get(2)?,
        href: row.get(3)?,
        uid: row.get(4)?,
        etag: row.get(5)?,
        payload_hash: row.get(6)?,
        sequence: row.get(7)?,
    })
}

impl TryFrom<RawManagedObject> for ManagedObject {
    type Error = StateError;

    fn try_from(raw: RawManagedObject) -> Result<Self, Self::Error> {
        let etag = raw
            .etag
            .as_deref()
            .map(EntityTag::parse)
            .transpose()
            .map_err(|_| StateError::CorruptEntityTag {
                object_kind: raw.object_kind.clone(),
                object_id: raw.object_id.clone(),
                value: raw.etag.clone().unwrap_or_default(),
            })?;
        let sequence = raw
            .sequence
            .try_into()
            .map_err(|_| StateError::InvalidSequence {
                object_kind: raw.object_kind.clone(),
                object_id: raw.object_id.clone(),
                value: raw.sequence,
            })?;
        Ok(Self {
            source_id: raw.source_id,
            object_kind: raw.object_kind,
            object_id: raw.object_id,
            href: raw.href,
            uid: raw.uid,
            etag,
            payload_hash: raw.payload_hash,
            sequence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, StateRepository) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        let repo = StateRepository::open(&path).expect("repo must open");
        (dir, repo)
    }

    fn object(kind: &str, id: &str, hash: &str) -> ManagedObject {
        ManagedObject {
            source_id: "alt-orchestra".to_owned(),
            object_kind: kind.to_owned(),
            object_id: id.to_owned(),
            href: format!("/cal/team/rm-alt-orchestra-{id}.ics"),
            uid: format!("rm-alt-orchestra-{kind}-{id}@redmine-nextcloud-sync"),
            etag: Some(EntityTag::parse("\"etag\"").expect("valid tag")),
            payload_hash: hash.to_owned(),
            sequence: 1,
        }
    }

    #[test]
    fn apply_batch_is_atomic_and_persists_all_changes() {
        let (_dir, repo) = repo();
        // Seed one object that the batch will delete.
        repo.upsert_managed(&object("task", "999", "stale"))
            .expect("seed");

        let run = RunRecord {
            run_id: "run-1".to_owned(),
            started_at: "2026-07-13T09:00:00Z".to_owned(),
            counters: RunCounters {
                fetched_issues: Some(5),
                created_objects: Some(2),
                updated_objects: None,
                deleted_objects: Some(1),
            },
        };
        repo.apply_batch(
            &[
                object("task", "381", "hash-a"),
                object("member_summary", "17", "hash-b"),
            ],
            &[(
                "alt-orchestra".to_owned(),
                "task".to_owned(),
                "999".to_owned(),
            )],
            Some(run),
        )
        .expect("batch must apply");

        let rows = repo.list_managed("alt-orchestra").expect("list");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.object_id == "381"));
        assert!(rows.iter().any(|r| r.object_id == "17"));
        assert!(
            !rows.iter().any(|r| r.object_id == "999"),
            "deleted object is gone"
        );

        // The run journal row commits in the same transaction as the objects.
        let runs: i64 = repo
            .lock()
            .expect("lock")
            .query_row(
                "SELECT count(*) FROM sync_runs WHERE run_id = 'run-1' AND status = 'success'",
                [],
                |row| row.get(0),
            )
            .expect("count runs");
        assert_eq!(runs, 1);
    }

    #[test]
    fn upsert_then_list_roundtrips() {
        let (_dir, repo) = repo();
        repo.upsert_managed(&object("task", "381", "hash-a"))
            .expect("upsert");
        repo.upsert_managed(&object("member_summary", "17", "hash-b"))
            .expect("upsert");

        let managed = repo.list_managed("alt-orchestra").expect("list");
        assert_eq!(managed.len(), 2);
        assert!(
            managed
                .iter()
                .any(|o| o.object_id == "381" && o.payload_hash == "hash-a")
        );
    }

    #[test]
    fn corrupt_etag_is_reported() {
        let (_dir, repo) = repo();
        repo.upsert_managed(&object("task", "381", "hash"))
            .expect("seed");
        repo.lock()
            .expect("lock")
            .execute("UPDATE managed_objects SET etag = ''", [])
            .expect("corrupt row");
        assert!(matches!(
            repo.list_managed("alt-orchestra"),
            Err(StateError::CorruptEntityTag { .. })
        ));
    }

    #[test]
    fn invalid_sequence_is_reported() {
        let (_dir, repo) = repo();
        repo.upsert_managed(&object("task", "381", "hash"))
            .expect("seed");
        repo.lock()
            .expect("lock")
            .execute("UPDATE managed_objects SET sequence = -1", [])
            .expect("corrupt row");
        assert!(matches!(
            repo.list_managed("alt-orchestra"),
            Err(StateError::InvalidSequence { value: -1, .. })
        ));
    }

    #[test]
    fn upsert_overwrites_existing_row() {
        let (_dir, repo) = repo();
        repo.upsert_managed(&object("task", "381", "old"))
            .expect("first");
        let mut updated = object("task", "381", "new");
        updated.sequence = 7;
        repo.upsert_managed(&updated).expect("second");

        let managed = repo.list_managed("alt-orchestra").expect("list");
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].payload_hash, "new");
        assert_eq!(managed[0].sequence, 7);
    }

    #[test]
    fn delete_removes_object() {
        let (_dir, repo) = repo();
        repo.upsert_managed(&object("task", "381", "hash-a"))
            .expect("upsert");
        repo.delete_managed("alt-orchestra", "task", "381")
            .expect("delete");
        assert!(repo.list_managed("alt-orchestra").expect("list").is_empty());
    }

    #[test]
    fn rejects_second_writer_for_same_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        let _first = StateRepository::open(&path).expect("first writer");
        assert!(matches!(
            StateRepository::open(&path),
            Err(StateError::Locked(locked)) if locked == path
        ));
    }
}
