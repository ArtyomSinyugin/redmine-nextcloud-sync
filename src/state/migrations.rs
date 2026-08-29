//! Embedded schema migrations for the SQLite state database.

use rusqlite::{Connection, Result};

/// Applies all pending migrations in order and records them in `schema_migrations`.
///
/// Migrations are idempotent: each is guarded by a `PRAGMA user_version` check so a
/// re-run against an already-migrated database is a no-op.
pub fn migrate(connection: &Connection) -> Result<()> {
    let current =
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;

    if current < 1 {
        apply_v1(connection)?;
        connection.pragma_update(None, "user_version", 1i64)?;
    }

    Ok(())
}

fn apply_v1(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "
CREATE TABLE IF NOT EXISTS managed_objects (
    source_id      TEXT NOT NULL,
    object_kind    TEXT NOT NULL,
    object_id      TEXT NOT NULL,
    href           TEXT NOT NULL,
    uid            TEXT NOT NULL,
    etag           TEXT,
    payload_hash   TEXT NOT NULL,
    sequence       INTEGER NOT NULL DEFAULT 0,
    last_seen_run  TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    PRIMARY KEY (source_id, object_kind, object_id)
);

CREATE TABLE IF NOT EXISTS sync_runs (
    run_id           TEXT PRIMARY KEY,
    started_at       TEXT NOT NULL,
    finished_at      TEXT,
    status           TEXT NOT NULL,
    fetched_issues   INTEGER,
    created_objects  INTEGER,
    updated_objects  INTEGER,
    deleted_objects  INTEGER,
    error_message    TEXT
);

CREATE INDEX IF NOT EXISTS idx_managed_objects_source
    ON managed_objects (source_id);
",
    )
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    #[test]
    fn migration_creates_expected_tables() {
        let connection = Connection::open_in_memory().expect("in-memory db");
        migrate(&connection).expect("migration must succeed");

        let tables: Vec<String> = connection
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .expect("query")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query map")
            .collect::<Result<Vec<_>>>()
            .expect("rows");

        assert!(tables.contains(&"managed_objects".to_owned()));
        assert!(tables.contains(&"sync_runs".to_owned()));
    }

    #[test]
    fn migration_is_idempotent() {
        let connection = Connection::open_in_memory().expect("in-memory db");
        migrate(&connection).expect("first run");
        migrate(&connection).expect("second run must be a no-op");
    }
}
