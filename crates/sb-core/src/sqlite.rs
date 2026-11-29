//! SQLite runtime floor and connection setup.
//!
//! Every database open must call [`check_sqlite_floor`] (directly or through [`open_wal`]): SQLite
//! releases 3.7.0 through 3.51.2 carry a WAL-reset corruption bug, so the bundled library must be
//! 3.51.3 or newer.

use std::path::Path;

use rusqlite::Connection;

/// `sqlite3_libversion_number()` of SQLite 3.51.3, the oldest release past the WAL-reset bug.
pub const MIN_SQLITE_VERSION_NUMBER: i32 = 3_051_003;

/// Human-readable form of [`MIN_SQLITE_VERSION_NUMBER`].
pub const MIN_SQLITE_VERSION: &str = "3.51.3";

/// Errors raised while opening a checked database.
#[derive(Debug, thiserror::Error)]
pub enum SqliteError {
    /// The linked SQLite library is older than the required floor.
    #[error(
        "SQLite {found} ({number}) is older than the required {MIN_SQLITE_VERSION} \
         ({MIN_SQLITE_VERSION_NUMBER}); rebuild with the bundled SQLite"
    )]
    TooOld { found: String, number: i32 },
    /// `PRAGMA journal_mode = WAL` did not take effect (for example on an in-memory database).
    #[error("journal_mode is {0:?}, not \"wal\"")]
    NotWal(String),
    /// Any other SQLite failure.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// `PRAGMA synchronous` level for a database file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synchronous {
    /// Durable on every commit (`state.sqlite`).
    Full,
    /// Durable at checkpoints (rebuildable `search.sqlite`, `vectors.sqlite`, `metrics.sqlite`).
    Normal,
}

impl Synchronous {
    fn pragma(self) -> &'static str {
        match self {
            Self::Full => "FULL",
            Self::Normal => "NORMAL",
        }
    }
}

/// The linked SQLite version as `(sqlite3_libversion_number(), sqlite3_libversion())`.
pub fn sqlite_version() -> (i32, &'static str) {
    (rusqlite::version_number(), rusqlite::version())
}

/// Refuses a linked SQLite older than [`MIN_SQLITE_VERSION_NUMBER`].
pub fn check_sqlite_floor() -> Result<(), SqliteError> {
    check_version(rusqlite::version_number(), rusqlite::version())
}

fn check_version(number: i32, found: &str) -> Result<(), SqliteError> {
    if number >= MIN_SQLITE_VERSION_NUMBER {
        Ok(())
    } else {
        Err(SqliteError::TooOld {
            found: found.to_owned(),
            number,
        })
    }
}

/// Opens `path` after checking the SQLite floor, switches it to WAL and sets `synchronous`.
pub fn open_wal(path: &Path, synchronous: Synchronous) -> Result<Connection, SqliteError> {
    check_sqlite_floor()?;
    let conn = Connection::open(path)?;
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(SqliteError::NotWal(mode));
    }
    conn.pragma_update(None, "synchronous", synchronous.pragma())?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rusqlite::backup::Backup;

    use super::*;

    #[test]
    fn bundled_sqlite_is_past_the_wal_reset_bug() {
        let (number, text) = sqlite_version();
        assert!(
            rusqlite::version_number() >= 3_051_003,
            "bundled SQLite {text} ({number}) is older than 3.51.3"
        );
        assert!(number >= MIN_SQLITE_VERSION_NUMBER);
        check_sqlite_floor().expect("floor holds");
        println!("bundled SQLite {text} ({number})");
    }

    #[test]
    fn floor_refuses_older_versions() {
        let err = check_version(3_051_002, "3.51.2").unwrap_err();
        assert!(matches!(
            err,
            SqliteError::TooOld {
                number: 3_051_002,
                ..
            }
        ));
        assert!(err.to_string().contains("3.51.3"));
        assert!(check_version(3_051_003, "3.51.3").is_ok());
    }

    #[test]
    fn open_wal_sets_wal_and_synchronous() {
        let dir = tempfile::tempdir().unwrap();
        let state = open_wal(&dir.path().join("state.sqlite"), Synchronous::Full).unwrap();
        let mode: String = state
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let sync: i64 = state
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2, "FULL");
        let search = open_wal(&dir.path().join("search.sqlite"), Synchronous::Normal).unwrap();
        let sync: i64 = search
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 1, "NORMAL");
    }

    #[test]
    fn open_wal_refuses_in_memory_database() {
        let err = open_wal(Path::new(":memory:"), Synchronous::Normal).unwrap_err();
        assert!(matches!(err, SqliteError::NotWal(ref m) if m == "memory"));
    }

    #[test]
    fn fts5_and_json_are_compiled_in() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE t USING fts5(body, tokenize = 'porter unicode61 remove_diacritics 2');
             INSERT INTO t(body) VALUES ('configuration of embeddings');",
        )
        .unwrap();
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM t WHERE t MATCH 'config* OR embed*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);
        let valid: i64 = conn
            .query_row("SELECT json_valid('{\"a\":1}')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(valid, 1);
    }

    #[test]
    fn online_backup_snapshots_a_live_wal_database() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("state.sqlite");
        let src = open_wal(&src_path, Synchronous::Full).unwrap();
        src.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE ledger (id INTEGER PRIMARY KEY, request_id TEXT NOT NULL UNIQUE);",
        )
        .unwrap();
        for i in 0..500 {
            src.execute(
                "INSERT INTO ledger (request_id) VALUES (?1)",
                [format!("req-{i}")],
            )
            .unwrap();
        }
        // Frames are still in the WAL, not checkpointed into the main file.
        let wal = dir.path().join("state.sqlite-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        // A second writer keeps the database live while the backup copies pages step by step.
        let writer = open_wal(&src_path, Synchronous::Full).unwrap();
        let dst_path = dir.path().join("snapshot.sqlite");
        let mut dst = Connection::open(&dst_path).unwrap();
        {
            let backup = Backup::new(&src, &mut dst).unwrap();
            backup
                .run_to_completion(4, Duration::from_millis(0), None)
                .unwrap();
        }
        writer
            .execute(
                "INSERT INTO ledger (request_id) VALUES ('after-snapshot')",
                [],
            )
            .unwrap();

        let rows: i64 = dst
            .query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 500,
            "snapshot holds exactly the rows committed before it"
        );
        let check: String = dst
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        let live: i64 = src
            .query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
            .unwrap();
        assert_eq!(live, 501);
    }
}
