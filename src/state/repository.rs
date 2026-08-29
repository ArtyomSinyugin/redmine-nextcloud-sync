//! SQLite-backed repository for managed objects and sync run journal.

use std::path::Path;

use rusqlite::{Connection, params};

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
    pub etag: Option<String>,
    /// SHA-256 hex digest of the normalized iCalendar payload.
    pub payload_hash: String,
    pub sequence: u32,
    pub last_seen_run: String,
}

/// Counters recorded when a sync run finishes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunCounters {
    pub fetched_issues: Option<i64>,
    pub created_objects: Option<i64>,
    pub updated_objects: Option<i64>,
    pub deleted_objects: Option<i64>,
}

/// A row in the sync run journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRun {
    pub run_id: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub status: String,
    pub fetched_issues: Option<i64>,
    pub created_objects: Option<i64>,
    pub updated_objects: Option<i64>,
    pub deleted_objects: Option<i64>,
    pub error_message: Option<String>,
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
}

/// A handle to the SQLite state database.
///
/// The connection is created with a busy timeout and foreign keys enabled so a
/// concurrent instance or a crashed previous run cannot leave the file locked
/// forever.
pub struct StateRepository {
    connection: Connection,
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

        Ok(Self { connection })
    }

    /// Returns every managed object for the given source id.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the query fails.
    pub fn list_managed(&self, source_id: &str) -> Result<Vec<ManagedObject>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT source_id, object_kind, object_id, href, uid, etag, payload_hash, sequence,
                        last_seen_run
                 FROM managed_objects WHERE source_id = ?1",
        )?;
        let rows = statement.query_map(params![source_id], row_to_managed_object)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Inserts or updates a single managed object (upsert on the primary key).
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the statement fails.
    pub fn upsert_managed(&self, object: &ManagedObject) -> Result<(), StateError> {
        self.connection.execute(
            r"INSERT INTO managed_objects (
                source_id, object_kind, object_id, href, uid, etag, payload_hash,
                sequence, last_seen_run, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, datetime('now'))
            ON CONFLICT (source_id, object_kind, object_id) DO UPDATE SET
                href = excluded.href,
                uid = excluded.uid,
                etag = excluded.etag,
                payload_hash = excluded.payload_hash,
                sequence = excluded.sequence,
                last_seen_run = excluded.last_seen_run,
                updated_at = datetime('now');
            ",
            params![
                object.source_id,
                object.object_kind,
                object.object_id,
                object.href,
                object.uid,
                object.etag,
                object.payload_hash,
                i64::from(object.sequence),
                object.last_seen_run,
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
        self.connection.execute(
            "DELETE FROM managed_objects WHERE source_id = ?1 AND object_kind = ?2 AND object_id = ?3",
            params![source_id, object_kind, object_id],
        )?;
        Ok(())
    }

    /// Inserts a new sync run row in the `running` state.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the statement fails.
    pub fn start_run(&self, run_id: &str, started_at: &str) -> Result<(), StateError> {
        self.connection.execute(
            "INSERT INTO sync_runs (run_id, started_at, status) VALUES (?1, ?2, 'running')",
            params![run_id, started_at],
        )?;
        Ok(())
    }

    /// Marks a run as finished with the given counters and optional error.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the statement fails.
    pub fn finish_run(
        &self,
        run_id: &str,
        status: &str,
        counters: RunCounters,
        error_message: Option<&str>,
    ) -> Result<(), StateError> {
        self.connection.execute(
            r"UPDATE sync_runs SET finished_at = datetime('now'), status = ?2, fetched_issues = ?3, created_objects = ?4, updated_objects = ?5, deleted_objects = ?6, error_message = ?7 WHERE run_id = ?1;",
            params![
                run_id,
                status,
                counters.fetched_issues,
                counters.created_objects,
                counters.updated_objects,
                counters.deleted_objects,
                error_message,
            ],
        )?;
        Ok(())
    }

    /// Returns the most recent successful run, if any. Used by readiness checks.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Sqlite`] when the query fails.
    pub fn last_successful_run(&self) -> Result<Option<SyncRun>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT run_id, started_at, finished_at, status, fetched_issues, created_objects,
                    updated_objects, deleted_objects, error_message
             FROM sync_runs WHERE status = 'success' ORDER BY started_at DESC LIMIT 1",
        )?;
        let mut rows = statement.query_map([], row_to_sync_run)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }
}

fn row_to_managed_object(row: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedObject> {
    Ok(ManagedObject {
        source_id: row.get(0)?,
        object_kind: row.get(1)?,
        object_id: row.get(2)?,
        href: row.get(3)?,
        uid: row.get(4)?,
        etag: row.get(5)?,
        payload_hash: row.get(6)?,
        sequence: row.get::<_, i64>(7)?.try_into().unwrap_or(0),
        last_seen_run: row.get(8)?,
    })
}

fn row_to_sync_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncRun> {
    Ok(SyncRun {
        run_id: row.get(0)?,
        started_at: row.get(1)?,
        finished_at: row.get(2)?,
        status: row.get(3)?,
        fetched_issues: row.get(4)?,
        created_objects: row.get(5)?,
        updated_objects: row.get(6)?,
        deleted_objects: row.get(7)?,
        error_message: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> StateRepository {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        // Keep the tempdir alive for the lifetime of the test process by leaking it;
        // SQLite in WAL mode tolerates the directory outliving the handle here.
        std::mem::forget(dir);
        StateRepository::open(&path).expect("repo must open")
    }

    fn object(kind: &str, id: &str, hash: &str) -> ManagedObject {
        ManagedObject {
            source_id: "alt-orchestra".to_owned(),
            object_kind: kind.to_owned(),
            object_id: id.to_owned(),
            href: format!("/cal/team/rm-alt-orchestra-{id}.ics"),
            uid: format!("rm-alt-orchestra-{kind}-{id}@redmine-nextcloud-sync"),
            etag: Some("\"etag\"".to_owned()),
            payload_hash: hash.to_owned(),
            sequence: 1,
            last_seen_run: "run-1".to_owned(),
        }
    }

    #[test]
    fn upsert_then_list_roundtrips() {
        let repo = repo();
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
    fn upsert_overwrites_existing_row() {
        let repo = repo();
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
        let repo = repo();
        repo.upsert_managed(&object("task", "381", "hash-a"))
            .expect("upsert");
        repo.delete_managed("alt-orchestra", "task", "381")
            .expect("delete");
        assert!(repo.list_managed("alt-orchestra").expect("list").is_empty());
    }

    #[test]
    fn run_journal_records_success() {
        let repo = repo();
        repo.start_run("run-1", "2026-07-25T10:00:00Z")
            .expect("start");
        repo.finish_run(
            "run-1",
            "success",
            RunCounters {
                fetched_issues: Some(18),
                created_objects: Some(2),
                updated_objects: Some(3),
                deleted_objects: Some(1),
            },
            None,
        )
        .expect("finish");

        let last = repo.last_successful_run().expect("query").expect("a run");
        assert_eq!(last.run_id, "run-1");
        assert_eq!(last.fetched_issues, Some(18));
        assert_eq!(last.deleted_objects, Some(1));
    }

    #[test]
    fn last_successful_run_is_none_without_success() {
        let repo = repo();
        repo.start_run("run-1", "2026-07-25T10:00:00Z")
            .expect("start");
        repo.finish_run("run-1", "failure", RunCounters::default(), Some("boom"))
            .expect("finish");
        assert!(repo.last_successful_run().expect("query").is_none());
    }
}
