//! The four SQLite WAL databases under `state_path`.
//!
//! Every open checks the SQLite floor, keeps the directory at mode `0700` and the file at `0600`,
//! switches to WAL, turns foreign keys on, sets the file's `synchronous` level and busy timeout,
//! and (for a writable open) applies the schema inside one `BEGIN IMMEDIATE` transaction. The
//! database must hold `schema_version = '1'`, and `state`, `search` and `vectors` must name the
//! configured Vault's id, or the open is refused (`vault_mismatch`). `SQLITE_BUSY` and
//! `SQLITE_LOCKED` surface as [`StorageError::Busy`].

pub mod ddl;
pub mod vault_id;

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};

use crate::sqlite::{SqliteError, Synchronous, check_sqlite_floor};

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: &str = "1";

/// Mode of the state directory.
pub const DIR_MODE: u32 = 0o700;
/// Mode of each database file.
pub const FILE_MODE: u32 = 0o600;

/// Why a database does not open or a transaction does not run.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("SQLite {found} ({number}) is older than the required 3.51.3 (3051003)")]
    TooOld { found: String, number: i32 },
    #[error("journal_mode is {0:?}, not \"wal\"")]
    NotWal(String),
    #[error("busy: {0}")]
    Busy(String),
    #[error(
        "vault_mismatch: {path} belongs to Vault {found}, but the configured Vault is {expected}"
    )]
    VaultMismatch {
        path: PathBuf,
        expected: String,
        found: String,
    },
    #[error("{path} has schema_version {found:?}; this build reads {SCHEMA_VERSION:?}")]
    SchemaVersion {
        path: PathBuf,
        found: Option<String>,
    },
    #[error("{0} does not hold a Vault id")]
    VaultIdInvalid(PathBuf),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0}")]
    Git(String),
    #[error(transparent)]
    Sqlite(rusqlite::Error),
}

impl StorageError {
    /// Whether SQLite found the file damaged, or no database at all.
    pub fn is_damaged(&self) -> bool {
        matches!(
            self,
            StorageError::Sqlite(rusqlite::Error::SqliteFailure(f, _))
                if matches!(f.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        )
    }

    /// The stable code of the error.
    pub fn code(&self) -> &'static str {
        match self {
            StorageError::TooOld { .. } => "sqlite_too_old",
            StorageError::NotWal(_) => "not_wal",
            StorageError::Busy(_) => "busy",
            StorageError::VaultMismatch { .. } => "vault_mismatch",
            StorageError::SchemaVersion { .. } => "schema_version",
            StorageError::VaultIdInvalid(_) => "vault_id_invalid",
            StorageError::Io { .. } => "io",
            StorageError::Git(_) => "git",
            StorageError::Sqlite(_) => "sqlite",
        }
    }
}

/// Whether a SQLite error is `SQLITE_BUSY` or `SQLITE_LOCKED` (any extended code).
pub fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(f.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> StorageError {
        if is_busy(&error) {
            StorageError::Busy(error.to_string())
        } else {
            StorageError::Sqlite(error)
        }
    }
}

impl From<SqliteError> for StorageError {
    fn from(error: SqliteError) -> StorageError {
        match error {
            SqliteError::TooOld { found, number } => StorageError::TooOld { found, number },
            SqliteError::NotWal(mode) => StorageError::NotWal(mode),
            SqliteError::Sqlite(e) => e.into(),
        }
    }
}

/// One of the four databases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Db {
    State,
    Search,
    Vectors,
    Metrics,
}

impl Db {
    pub const ALL: [Db; 4] = [Db::State, Db::Search, Db::Vectors, Db::Metrics];

    pub fn file_name(self) -> &'static str {
        match self {
            Db::State => "state.sqlite",
            Db::Search => "search.sqlite",
            Db::Vectors => "vectors.sqlite",
            Db::Metrics => "metrics.sqlite",
        }
    }

    pub fn synchronous(self) -> Synchronous {
        match self {
            Db::State => Synchronous::Full,
            _ => Synchronous::Normal,
        }
    }

    pub fn busy_timeout(self) -> Duration {
        Duration::from_millis(match self {
            Db::State | Db::Search => 10_000,
            Db::Vectors => 5_000,
            Db::Metrics => 100,
        })
    }

    pub fn ddl(self) -> &'static str {
        match self {
            Db::State => ddl::STATE,
            Db::Search => ddl::SEARCH,
            Db::Vectors => ddl::VECTORS,
            Db::Metrics => ddl::METRICS,
        }
    }

    /// Whether the database's `meta` names the Vault.
    pub fn holds_vault_id(self) -> bool {
        !matches!(self, Db::Metrics)
    }
}

fn io(path: &Path, source: std::io::Error) -> StorageError {
    StorageError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Creates the state directory when missing and sets it to mode `0700`.
pub fn ensure_state_dir(state_path: &Path) -> Result<(), StorageError> {
    fs::create_dir_all(state_path).map_err(|e| io(state_path, e))?;
    fs::set_permissions(state_path, fs::Permissions::from_mode(DIR_MODE))
        .map_err(|e| io(state_path, e))
}

fn ensure_file(path: &Path) -> Result<(), StorageError> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path)
    {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io(path, e)),
    }
    fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE)).map_err(|e| io(path, e))
}

/// The time left before `deadline`, refused as busy once it has passed.
pub fn remaining(deadline: Instant) -> Result<Duration, StorageError> {
    match deadline.checked_duration_since(Instant::now()) {
        Some(left) if !left.is_zero() => Ok(left),
        _ => Err(StorageError::Busy("deadline exhausted".into())),
    }
}

/// The busy timeout for the next step: the database's own, capped by what is left of `deadline`.
fn step_timeout(db: Db, deadline: Option<Instant>) -> Result<Duration, StorageError> {
    match deadline {
        None => Ok(db.busy_timeout()),
        Some(d) => Ok(remaining(d)?.min(db.busy_timeout())),
    }
}

fn configure(
    conn: &Connection,
    db: Db,
    writable: bool,
    deadline: Option<Instant>,
) -> Result<(), StorageError> {
    configure_with(conn, db, writable, step_timeout(db, deadline)?)
}

fn configure_with(
    conn: &Connection,
    db: Db,
    writable: bool,
    busy: Duration,
) -> Result<(), StorageError> {
    conn.busy_timeout(busy)?;
    let mode: String = if writable {
        conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?
    } else {
        conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?
    };
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StorageError::NotWal(mode));
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let synchronous = match db.synchronous() {
        Synchronous::Full => "FULL",
        Synchronous::Normal => "NORMAL",
    };
    conn.pragma_update(None, "synchronous", synchronous)?;
    Ok(())
}

fn meta(conn: &Connection, key: &str) -> Result<Option<String>, StorageError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()?)
}

fn check_identity(
    conn: &Connection,
    path: &Path,
    db: Db,
    vault_id: &str,
) -> Result<(), StorageError> {
    let version = meta(conn, "schema_version")?;
    if version.as_deref() != Some(SCHEMA_VERSION) {
        return Err(StorageError::SchemaVersion {
            path: path.to_owned(),
            found: version,
        });
    }
    if db.holds_vault_id() {
        let found = meta(conn, "vault_id")?;
        if found.as_deref() != Some(vault_id) {
            return Err(StorageError::VaultMismatch {
                path: path.to_owned(),
                expected: vault_id.to_owned(),
                found: found.unwrap_or_else(|| "none".to_owned()),
            });
        }
    }
    Ok(())
}

/// Runs `work` in a `BEGIN IMMEDIATE` transaction, committing when it succeeds.
pub fn with_immediate_tx<T>(
    conn: &mut Connection,
    work: impl FnOnce(&Transaction<'_>) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let value = work(&tx)?;
    tx.commit()?;
    Ok(value)
}

/// Opens a database for writing, creating it and its schema when missing.
pub fn open(state_path: &Path, db: Db, vault_id: &str) -> Result<Connection, StorageError> {
    open_by(state_path, db, vault_id, None)
}

/// [`open`] that gives up once `deadline` passes: every busy wait is capped by what is left.
pub fn open_within(
    state_path: &Path,
    db: Db,
    vault_id: &str,
    deadline: Instant,
) -> Result<Connection, StorageError> {
    open_by(state_path, db, vault_id, Some(deadline))
}

fn open_by(
    state_path: &Path,
    db: Db,
    vault_id: &str,
    deadline: Option<Instant>,
) -> Result<Connection, StorageError> {
    check_sqlite_floor()?;
    if !vault_id::is_uuid(vault_id) {
        return Err(StorageError::VaultIdInvalid(
            state_path.join(db.file_name()),
        ));
    }
    ensure_state_dir(state_path)?;
    let path = state_path.join(db.file_name());
    ensure_file(&path)?;
    let mut conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    configure(&conn, db, true, deadline)?;
    conn.busy_timeout(step_timeout(db, deadline)?)?;
    with_immediate_tx(&mut conn, |tx| {
        if let Some(version) = meta(tx, "schema_version")?
            && version != SCHEMA_VERSION
        {
            return Err(StorageError::SchemaVersion {
                path: path.clone(),
                found: Some(version),
            });
        }
        if db.holds_vault_id()
            && let Some(found) = meta(tx, "vault_id")?
            && found != vault_id
        {
            return Err(StorageError::VaultMismatch {
                path: path.clone(),
                expected: vault_id.to_owned(),
                found,
            });
        }
        tx.execute_batch(db.ddl())?;
        if db.holds_vault_id() {
            tx.execute(
                "INSERT OR IGNORE INTO meta(key, value) VALUES ('vault_id', ?1)",
                [vault_id],
            )?;
        }
        if db == Db::Metrics {
            crate::metrics::adopt_usage_stats(tx)?;
        }
        if db == Db::Search {
            tx.execute(
                "INSERT OR IGNORE INTO meta(key, value) VALUES ('index_epoch', ?1)",
                [vault_id::new_uuid()?],
            )?;
        }
        Ok(())
    })?;
    check_identity(&conn, &path, db, vault_id)?;
    for suffix in ["-wal", "-shm"] {
        let side = state_path.join(format!("{}{suffix}", db.file_name()));
        // SQLite may remove a side file at any moment: an absent one needs no mode.
        match fs::set_permissions(&side, fs::Permissions::from_mode(FILE_MODE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(&side, e)),
        }
    }
    Ok(conn)
}

/// Opens an existing database read-only (`SQLITE_OPEN_READ_ONLY`): no DDL, no write.
pub fn open_read_only(
    state_path: &Path,
    db: Db,
    vault_id: &str,
) -> Result<Connection, StorageError> {
    open_read_only_within(state_path, db, vault_id, db.busy_timeout())
}

/// [`open_read_only`] that waits at most `busy` on a locked database: for a reader that must
/// answer soon rather than wait for a writer.
pub fn open_read_only_within(
    state_path: &Path,
    db: Db,
    vault_id: &str,
    busy: Duration,
) -> Result<Connection, StorageError> {
    check_sqlite_floor()?;
    let path = state_path.join(db.file_name());
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    configure_with(&conn, db, false, busy)?;
    check_identity(&conn, &path, db, vault_id)?;
    Ok(conn)
}

/// The databases of one Vault under one state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Storage {
    pub state_path: PathBuf,
    pub vault_id: String,
}

impl Storage {
    /// The storage of the Vault at `vault` (its id created on first use).
    pub fn for_vault(state_path: &Path, vault: &Path) -> Result<Storage, StorageError> {
        Ok(Storage {
            state_path: state_path.to_owned(),
            vault_id: vault_id::vault_id(vault)?,
        })
    }

    pub fn open(&self, db: Db) -> Result<Connection, StorageError> {
        open(&self.state_path, db, &self.vault_id)
    }

    pub fn open_read_only(&self, db: Db) -> Result<Connection, StorageError> {
        open_read_only(&self.state_path, db, &self.vault_id)
    }

    /// Whether SQLite reads every page of an open database (`PRAGMA quick_check`).
    pub fn is_sound(conn: &Connection) -> bool {
        conn.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))
            .is_ok_and(|answer| answer == "ok")
    }

    /// Moves a damaged database out of the way as `<file>.damaged`, over an earlier one, so that
    /// the next open creates it anew. Only for a cache: nothing else holds what `state.sqlite`
    /// does. No connection of this process may still have the file open.
    pub fn set_aside(&self, db: Db) -> Result<PathBuf, StorageError> {
        let path = self.state_path.join(db.file_name());
        let aside = self.state_path.join(format!("{}.damaged", db.file_name()));
        match fs::rename(&path, &aside) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(&path, e)),
        }
        // A write-ahead log belongs to the file it was written for.
        for suffix in ["-wal", "-shm"] {
            let side = self.state_path.join(format!("{}{suffix}", db.file_name()));
            match fs::remove_file(&side) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io(&side, e)),
            }
        }
        Ok(aside)
    }

    /// [`Storage::open`] bounded by `deadline` (see [`open_within`]).
    pub fn open_within(&self, db: Db, deadline: Instant) -> Result<Connection, StorageError> {
        open_within(&self.state_path, db, &self.vault_id, deadline)
    }

    /// Opens (creating when missing) `state`, `search` and `metrics`, and `vectors` when
    /// embeddings are on.
    pub fn initialize(&self, embed: bool) -> Result<(), StorageError> {
        for db in Db::ALL {
            if db != Db::Vectors || embed {
                self.open(db)?;
            }
        }
        Ok(())
    }
}
