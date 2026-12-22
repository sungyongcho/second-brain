//! The read side `health` and `context` share: the bounds they read with, the index they read
//! from, and the open followups and pending proposals of `state.sqlite`.
//!
//! Two ways in:
//!
//! - [`open_index_only`] makes zero Git calls, walks nothing and takes no lock: it resolves the
//!   Git directories and `HEAD` from files alone and opens the databases read-only. A working
//!   tree edit since the last index goes unseen; a `HEAD` the index has not caught up with, or
//!   rows another build projected, mark the view `index_stale`.
//! - [`open_live`] compares a stat walk, `HEAD` and this build's projection with the index.
//!   When they differ it tries the writer lock without waiting (`LOCK_NB`); holding it, and
//!   with `refs/second-brain/settled` at `HEAD`, it brings `search.sqlite` up to date. A busy
//!   lock, or an unsettled commit that only a write turn or `recover` may settle, leaves the
//!   index as it is, marked `index_stale`.
//!
//! Neither ever writes `state.sqlite`: a read reports followups, it never reaps them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value as Json;

use crate::config::{Config, ConfigError};
use crate::documents::{FileKind, place};
use crate::git::{GitError, Repo, SETTLED_REF, Tree};
use crate::index::{self, IndexError, Snapshot, SnapshotError};
use crate::lock::{LockError, WriterLock};
use crate::session::{PERSISTENT, ProcSource, UNKNOWN_BOOT};
use crate::storage::{self, Db, StorageError, vault_id};
use crate::turn::{Core, CoreError, CoreOptions};
use crate::vault::{Survey, VaultError};

/// Why a read failed.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The path names no Vault document.
    #[error("{0}")]
    InvalidPath(String),
    /// No hub owns the name.
    #[error("{0}")]
    UnknownOwner(String),
    /// The index has never been built.
    #[error("the index of this Vault has not been built; run `second-brain index`")]
    IndexNotReady,
}

impl From<rusqlite::Error> for QueryError {
    fn from(e: rusqlite::Error) -> QueryError {
        QueryError::Storage(e.into())
    }
}

impl QueryError {
    /// A short machine-readable code.
    pub fn code(&self) -> &'static str {
        match self {
            QueryError::InvalidPath(_) => "invalid_path",
            QueryError::UnknownOwner(_) => "unknown_owner",
            QueryError::IndexNotReady => "index_not_ready",
            QueryError::Storage(e) => e.code(),
            QueryError::Config(_) => "config",
            _ => "error",
        }
    }
}

/// The bounds a read applies, from `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub soft_doc_chars: usize,
    pub max_doc_chars: usize,
    pub grace_doc_chars: Option<usize>,
    pub verified_days: u32,
    pub stale_slice_days: u32,
    pub followup_ttl_days: u32,
    pub context_max_logs: u32,
    pub context_max_bytes: u32,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            soft_doc_chars: 8_000,
            max_doc_chars: 16_000,
            grace_doc_chars: None,
            verified_days: 90,
            stale_slice_days: 14,
            followup_ttl_days: 7,
            context_max_logs: 10,
            context_max_bytes: 24_576,
        }
    }
}

impl Settings {
    pub fn from_config(config: &Config) -> Settings {
        Settings {
            soft_doc_chars: config.soft_doc_chars,
            max_doc_chars: config.max_doc_chars,
            grace_doc_chars: config.grace_doc_chars,
            verified_days: config.verified_days,
            stale_slice_days: config.stale_slice_days,
            followup_ttl_days: config.followup_ttl_days,
            context_max_logs: config.context_max_logs,
            context_max_bytes: config.context_max_bytes,
        }
    }
}

/// How current the index a read served is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct IndexStatus {
    /// Whether `search.sqlite` exists and names an indexed commit.
    pub index_ready: bool,
    pub index_generation: i64,
    /// The epoch `search.sqlite` was created or last rebuilt in. With the generation it names
    /// one state of the index.
    pub index_epoch: String,
    pub indexed_commit: String,
    /// The index may lag the Vault: `HEAD` moved past it, it holds rows another build
    /// projected, or a refresh could not run.
    pub index_stale: bool,
    /// Whether this read refreshed `search.sqlite` itself.
    pub refreshed: bool,
}

/// Open read-only connections and what is known about the Vault around them.
pub struct View {
    pub search: Option<Connection>,
    pub state: Option<Connection>,
    pub index: IndexStatus,
    /// `<git-common-dir>/second-brain-held`, when the Git directory is known.
    pub held_dir: Option<PathBuf>,
    /// The `HEAD` tree, on a live view whose index is current.
    pub head_tree: Option<Tree>,
    /// Whether an interrupted write turn waits for `second-brain recover`, on a live view.
    /// Ordinary commits of the owner after the last settled turn are no interruption.
    pub interrupted: bool,
    pub vault_path: PathBuf,
    pub state_path: PathBuf,
    pub proc: ProcSource,
}

impl View {
    /// The search connection, or [`QueryError::IndexNotReady`].
    pub fn search(&self) -> Result<&Connection, QueryError> {
        match &self.search {
            Some(conn) if self.index.index_ready => Ok(conn),
            _ => Err(QueryError::IndexNotReady),
        }
    }

    /// Hold one search snapshot for a read, reusing any transaction the caller already holds.
    pub fn read_snapshot(&self) -> rusqlite::Result<Option<rusqlite::Transaction<'_>>> {
        match &self.search {
            Some(search) if search.is_autocommit() => search.unchecked_transaction().map(Some),
            _ => Ok(None),
        }
    }

    pub(crate) fn live_followups(
        &self,
        ttl_days: u32,
        now: f64,
    ) -> Result<Vec<Followup>, QueryError> {
        live_followups(self.state.as_ref(), &self.proc, ttl_days, now)
    }

    /// The index as the read snapshot the caller holds sees it, so a report built from one
    /// [`View::read_snapshot`] names the epoch and generation of the rows it read. A writer
    /// that moved the index after this view judged it leaves the answer `index_stale`: nothing
    /// compared the newer index with the Vault.
    pub fn observed_index(&self) -> Result<IndexStatus, QueryError> {
        let seen = status_of(self.search.as_ref())?;
        let moved = seen.index_epoch != self.index.index_epoch
            || seen.index_generation != self.index.index_generation
            || seen.indexed_commit != self.index.indexed_commit;
        Ok(IndexStatus {
            index_stale: self.index.index_stale || seen.index_stale || moved,
            refreshed: self.index.refreshed,
            ..seen
        })
    }

    /// The persisted walk facts (`meta.survey_json`).
    pub fn survey(&self) -> Result<Json, QueryError> {
        let Some(conn) = &self.search else {
            return Ok(Json::Null);
        };
        Ok(index::meta(conn, "survey_json")?
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Json::Null))
    }
}

/// The Git directory and the common directory of the work tree at `vault`, from files alone
/// (`.git` as a directory, or a `gitdir:` file with an optional `commondir`).
pub fn fs_git_dirs(vault: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot = vault.join(".git");
    let meta = fs::symlink_metadata(&dot).ok()?;
    let git_dir = if meta.is_dir() {
        dot
    } else if meta.is_file() {
        let text = fs::read_to_string(&dot).ok()?;
        let rest = text.lines().next()?.strip_prefix("gitdir: ")?.trim();
        let path = PathBuf::from(rest);
        if path.is_absolute() {
            path
        } else {
            vault.join(path)
        }
    } else {
        return None;
    };
    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => {
            let path = PathBuf::from(text.trim());
            if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            }
        }
        Err(_) => git_dir.clone(),
    };
    Some((git_dir, common))
}

/// The commit `HEAD` names, from files alone (loose ref, then `packed-refs`).
pub fn fs_head(git_dir: &Path, common_dir: &Path) -> Option<String> {
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let Some(name) = head.strip_prefix("ref: ") else {
        return Some(head.to_owned());
    };
    if !safe_ref_name(name) {
        return None;
    }
    for dir in [git_dir, common_dir] {
        if let Ok(text) = fs::read_to_string(dir.join(name)) {
            return Some(text.trim().to_owned());
        }
    }
    let packed = fs::read_to_string(common_dir.join("packed-refs")).ok()?;
    packed
        .lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with('^'))
        .find_map(|l| {
            let (oid, found) = l.split_once(' ')?;
            (found == name).then(|| oid.to_owned())
        })
}

/// Whether a symbolic ref names a ref under `refs/` that a join keeps inside the Git directory:
/// relative, with no empty, `.` or `..` component, and no NUL or backslash.
fn safe_ref_name(name: &str) -> bool {
    name.starts_with("refs/")
        && !name.contains(['\0', '\\'])
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The Vault id stored under the common directory, never created by a read.
pub fn stored_vault_id(common_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(common_dir.join(vault_id::FILE_NAME)).ok()?;
    let id = text.trim_end_matches('\n');
    vault_id::is_uuid(id).then(|| id.to_owned())
}

fn open_existing(
    state_path: &Path,
    db: Db,
    vault_id: &str,
) -> Result<Option<Connection>, QueryError> {
    if !state_path.join(db.file_name()).is_file() {
        return Ok(None);
    }
    Ok(Some(storage::open_read_only(state_path, db, vault_id)?))
}

fn status_of(search: Option<&Connection>) -> Result<IndexStatus, QueryError> {
    let Some(conn) = search else {
        return Ok(IndexStatus::default());
    };
    // One snapshot for every field, unless the caller already holds one.
    let _snapshot = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    let indexed = index::meta(conn, "indexed_commit")?.unwrap_or_default();
    let generation = index::meta(conn, "index_generation")?
        .and_then(|g| g.parse().ok())
        .unwrap_or(0);
    let index_ready = !indexed.is_empty();
    Ok(IndexStatus {
        index_ready,
        index_generation: generation,
        index_epoch: index::meta(conn, "index_epoch")?.unwrap_or_default(),
        indexed_commit: indexed,
        // Rows another build projected lag this one until a rebuild.
        index_stale: index_ready && !index::projection_current(conn)?,
        refreshed: false,
    })
}

fn empty_view(
    vault_path: &Path,
    state_path: &Path,
    proc: ProcSource,
    held_dir: Option<PathBuf>,
) -> View {
    View {
        search: None,
        state: None,
        index: IndexStatus::default(),
        held_dir,
        head_tree: None,
        interrupted: false,
        vault_path: vault_path.to_owned(),
        state_path: state_path.to_owned(),
        proc,
    }
}

/// The index-only view: zero Git calls, zero stat walk, zero writer lock.
pub fn open_index_only(
    vault_path: &Path,
    state_path: &Path,
    proc: ProcSource,
) -> Result<View, QueryError> {
    let Some((git_dir, common_dir)) = fs_git_dirs(vault_path) else {
        return Ok(empty_view(vault_path, state_path, proc, None));
    };
    let held_dir = Some(common_dir.join(crate::turn::HELD_DIR));
    let Some(id) = stored_vault_id(&common_dir) else {
        return Ok(empty_view(vault_path, state_path, proc, held_dir));
    };
    let search = open_existing(state_path, Db::Search, &id)?;
    let state = open_existing(state_path, Db::State, &id)?;
    let mut index = status_of(search.as_ref())?;
    if index.index_ready
        && let Some(head) = fs_head(&git_dir, &common_dir)
    {
        index.index_stale |= head != index.indexed_commit;
    }
    Ok(View {
        search,
        state,
        index,
        ..empty_view(vault_path, state_path, proc, held_dir)
    })
}

fn stored_signatures(conn: &Connection) -> Result<BTreeMap<String, String>, QueryError> {
    let mut stmt = conn.prepare("SELECT path, signature FROM notes")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

use crate::index::survey_keys as keys;

/// Whether a stat walk differs from what the index recorded.
fn walk_differs(survey: &Survey, stored: &BTreeMap<String, String>, recorded: &Json) -> bool {
    let rejected = keys(&recorded["rejected"]);
    let hidden: BTreeSet<String> = survey.hidden.iter().cloned().collect();
    if hidden != keys(&recorded["hidden"]) || survey.directories != keys(&recorded["directories"]) {
        return true;
    }
    let skipped: BTreeMap<String, String> = survey
        .skipped
        .iter()
        .map(|(p, w)| (p.clone(), w.as_str().to_owned()))
        .collect();
    let recorded_skipped: BTreeMap<String, String> = recorded["skipped"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    if skipped != recorded_skipped {
        return true;
    }
    // Files that are not notes: link targets (attachments, `.base` files) and paths outside
    // the layout. One that appeared or disappeared changes link resolution or a finding.
    let mut others = BTreeSet::new();
    let mut outside = BTreeSet::new();
    for path in survey.files.keys() {
        match place(path) {
            Ok(p) if p.kind == FileKind::NotDocument => {
                others.insert(p.path);
            }
            Ok(p) if p.kind == FileKind::OutsideLayout => {
                outside.insert(path.clone());
            }
            Ok(_) => {}
            Err(_) => {
                outside.insert(path.clone());
            }
        }
    }
    if others != keys(&recorded["others"]) || outside != keys(&recorded["outside"]) {
        return true;
    }
    if stored
        .keys()
        .any(|p| !survey.files.contains_key(p.as_str()))
    {
        return true;
    }
    if rejected
        .iter()
        .any(|p| !survey.files.contains_key(p.as_str()))
    {
        return true;
    }
    // Documents the index does not hold carry their stat signature in the survey: a repaired
    // (or otherwise touched) rejected note is a change.
    let unindexed: Option<BTreeMap<String, String>> = recorded["unindexed"].as_object().map(|m| {
        m.iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
            .collect()
    });
    survey.files.iter().any(|(path, stat)| {
        if !place(path).is_ok_and(|p| p.kind == FileKind::Document) {
            return false;
        }
        let signature = stat.signature();
        match unindexed.as_ref().and_then(|u| u.get(path)) {
            Some(recorded) => recorded != &signature,
            None if unindexed.is_some() => stored.get(path) != Some(&signature),
            None => !rejected.contains(path) && stored.get(path) != Some(&signature),
        }
    })
}

/// Whether `HEAD` moved past the settled commit only through ordinary (non-Core) commits, with
/// every Core turn published and settled (`settled == published`).
fn human_only(repo: &Repo, settled: Option<&str>, head: &str) -> Result<bool, QueryError> {
    let published = repo.resolve_ref(crate::git::PUBLISHED_REF)?;
    if published.as_deref() != settled {
        return Ok(false);
    }
    if let Some(s) = settled
        && !(repo.is_commit(s) && repo.is_ancestor(s, head))
    {
        return Ok(false);
    }
    Ok(repo.core_commits(settled, head)?.is_empty())
}

/// Whether every Core turn up to `head` is published and settled.
fn settled_at(repo: &Repo, head: &str) -> Result<bool, QueryError> {
    let settled = repo.resolve_ref(SETTLED_REF)?;
    Ok(settled.as_deref() == Some(head) || human_only(repo, settled.as_deref(), head)?)
}

/// The live view: a stat walk, and a refresh under a non-blocking writer lock when the walk or
/// `HEAD` moved past the index.
pub fn open_live(opts: &CoreOptions) -> Result<View, QueryError> {
    let core = Core::open(opts.clone())?;
    let repo: &Repo = core.repo();
    let held_dir = Some(core.held_dir());
    let state_path = &opts.state_path;
    let empty = || {
        empty_view(
            &opts.vault_path,
            state_path,
            opts.proc.clone(),
            held_dir.clone(),
        )
    };
    let Some(id) = stored_vault_id(repo.common_dir()) else {
        return Ok(empty());
    };
    let head = repo.head()?;
    let dirty = {
        let Some(search) = open_existing(state_path, Db::Search, &id)? else {
            return Ok(View {
                state: open_existing(state_path, Db::State, &id)?,
                ..empty()
            });
        };
        let indexed = index::meta(&search, "indexed_commit")?.unwrap_or_default();
        let recorded: Json = index::meta(&search, "survey_json")?
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Json::Null);
        let stored = stored_signatures(&search)?;
        let projected = index::projection_current(&search)?;
        // The read snapshot ends here, before any lock is tried.
        drop(search);
        indexed != head
            || !projected
            || recorded["existing_doc_ceiling"].as_u64()
                != Some(opts.rules.size_limits().existing_max as u64)
            || walk_differs(&core.vault().walk()?, &stored, &recorded)
    };
    let mut stale = false;
    let mut refreshed = false;
    let mut interrupted = false;
    if dirty {
        match WriterLock::try_acquire(repo.common_dir())? {
            None => stale = true,
            Some(_lock) => {
                // Re-verify under the lock: only a settled `HEAD` may be indexed by a read, or a
                // `HEAD` that ordinary human commits moved past a fully settled Core history
                // (no Core turn left unpublished or unsettled).
                let head_now = repo.head()?;
                if !settled_at(repo, &head_now)? {
                    interrupted = true;
                    stale = true;
                } else {
                    let storage = storage::Storage {
                        state_path: state_path.clone(),
                        vault_id: id.clone(),
                    };
                    let mut search = storage.open(Db::Search)?;
                    let snap = Snapshot::load(core.vault(), repo, opts.rules.clone())?;
                    index::refresh(&mut search, &snap, repo, &BTreeSet::new())?;
                    refreshed = true;
                }
            }
        }
    }
    let search = open_existing(state_path, Db::Search, &id)?;
    let state = open_existing(state_path, Db::State, &id)?;
    let mut index = status_of(search.as_ref())?;
    index.index_stale |= stale || (index.index_ready && index.indexed_commit != repo.head()?);
    index.refreshed = refreshed;
    let head_tree = if index.index_ready && !index.index_stale {
        Some(repo.tree(&index.indexed_commit)?)
    } else {
        None
    };
    // An index already at an unsettled `HEAD` needed no refresh, so nothing above looked. A turn
    // that runs right now holds the writer lock and is no interruption.
    if !dirty && !settled_at(repo, &repo.head()?)? {
        interrupted = match WriterLock::try_acquire(repo.common_dir())? {
            Some(_lock) => !settled_at(repo, &repo.head()?)?,
            None => false,
        };
    }
    Ok(View {
        search,
        state,
        index,
        head_tree,
        interrupted,
        ..empty()
    })
}

/// One open followup a read reports.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Followup {
    pub session: String,
    pub path: String,
    pub request_id: String,
    pub code: String,
    pub next_step: String,
    pub created_at: f64,
}

/// The open followups whose owner is still alive: a persistent session within the TTL, or a
/// process of this boot that still runs, within the TTL. Rows a write turn would reap are left
/// out, and left alone.
pub fn live_followups(
    state: Option<&Connection>,
    proc: &ProcSource,
    ttl_days: u32,
    now: f64,
) -> Result<Vec<Followup>, QueryError> {
    let Some(state) = state else {
        return Ok(Vec::new());
    };
    let boot = proc.boot_id().unwrap_or_else(|| UNKNOWN_BOOT.to_owned());
    let cutoff = now - f64::from(ttl_days) * 86_400.0;
    let mut stmt = state.prepare(
        "SELECT session, path, request_id, code, next_step, created_at, boot_id, pid, \
             process_start_time FROM followups WHERE state = 'open' ORDER BY session, path",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            Followup {
                session: r.get(0)?,
                path: r.get(1)?,
                request_id: r.get(2)?,
                code: r.get(3)?,
                next_step: r.get(4)?,
                created_at: r.get(5)?,
            },
            r.get::<_, String>(6)?,
            r.get::<_, Option<i64>>(7)?,
            r.get::<_, Option<i64>>(8)?,
        ))
    })?;
    let mut live = Vec::new();
    for row in rows {
        let (f, row_boot, pid, start) = row?;
        if f.created_at < cutoff {
            continue;
        }
        if row_boot != PERSISTENT {
            if row_boot != boot && row_boot != UNKNOWN_BOOT {
                continue;
            }
            if let Some(pid) = pid
                && !proc.alive(pid, start)
            {
                continue;
            }
        }
        live.push(f);
    }
    Ok(live)
}

/// The number of pending proposals.
pub fn pending_proposals(state: Option<&Connection>) -> Result<i64, QueryError> {
    let Some(state) = state else {
        return Ok(0);
    };
    Ok(state
        .query_row(
            "SELECT count(*) FROM proposals WHERE state = 'pending'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Whether `path` lies in `owner` (the owner itself or below it).
pub fn within(path: &str, owner: &str) -> bool {
    path == owner
        || path
            .strip_prefix(owner)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The half-open UTF-8 byte range `[lo, hi)` of paths strictly below `owner` (`"{owner}/..."`).
///
/// `'/'` (`0x2F`) is immediately followed by `'0'` (`0x30`), so in SQLite's default `BINARY`
/// collation `col >= lo AND col < hi` holds if and only if `col` starts with `"{owner}/"`.
pub fn within_bounds(owner: &str) -> (String, String) {
    (format!("{owner}/"), format!("{owner}0"))
}

/// The half-open range for one owner's descendants or, without an owner, all indexed Vault paths.
/// Indexed paths start with an ASCII layout name, below the unscoped upper bound.
pub fn path_bounds(owner: Option<&str>) -> (String, String) {
    match owner {
        Some(owner) => within_bounds(owner),
        None => (String::new(), "\u{10FFFF}".to_owned()),
    }
}

/// The owner a name names: an owner root (`Projects/<p>` or `System`) or a bare project slug,
/// when a hub of that owner is indexed.
pub fn resolve_owner(search: &Connection, name: &str) -> Result<String, QueryError> {
    let name = name.trim().trim_end_matches('/');
    let mut candidates = vec![name.to_owned()];
    if !name.contains('/') {
        candidates.push(format!("Projects/{name}"));
    }
    for candidate in &candidates {
        let found: Option<String> = search
            .query_row(
                "SELECT path FROM notes WHERE role = 'hub' AND +scope = ?1",
                [candidate],
                |r| r.get(0),
            )
            .optional()?;
        if found.is_some() {
            return Ok(candidate.clone());
        }
    }
    Err(QueryError::UnknownOwner(format!(
        "no hub owns {name:?}; name an owner root such as Projects/<project> or System"
    )))
}

/// Days since the UNIX epoch of a proleptic Gregorian date.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The day number of a `YYYY-MM-DD` prefix.
pub fn day_of(text: &str) -> Option<i64> {
    let date = text.get(..10)?;
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_head_follows_only_a_ref_inside_the_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join("git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        let oid = "0123456789abcdef0123456789abcdef01234567";
        fs::write(git.join("refs/heads/main"), format!("{oid}\n")).unwrap();
        // A file outside the Git directory that a `..` ref would name.
        fs::write(dir.path().join("outside"), "not-a-ref\n").unwrap();
        let head = |text: &str| {
            fs::write(git.join("HEAD"), text).unwrap();
            fs_head(&git, &git)
        };
        assert_eq!(head("ref: refs/heads/main\n").as_deref(), Some(oid));
        assert_eq!(head("ref: refs/../../outside\n"), None);
        assert_eq!(head("ref: ../outside\n"), None);
        assert_eq!(
            head(&format!("ref: {}\n", dir.path().join("outside").display())),
            None
        );
        assert_eq!(head("ref: refs/heads/./main\n"), None);
        assert_eq!(head("ref: refs\\heads\\main\n"), None);
        assert_eq!(head("ref: refs//heads/main\n"), None);
    }

    #[test]
    fn a_held_snapshot_names_the_index_it_reads() {
        let dir = tempfile::tempdir().unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let writer = storage::open(dir.path(), Db::Search, id).unwrap();
        let write = |generation: &str| {
            writer
                .execute_batch(&format!(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES \
                     ('indexed_commit', 'abc'), ('index_generation', '{generation}'), \
                     ('projection_generation', '{generation}'), \
                     ('projection_version', '{}')",
                    index::PROJECTION_VERSION
                ))
                .unwrap();
        };
        write("1");
        let search = storage::open_read_only(dir.path(), Db::Search, id).unwrap();
        let view = View {
            index: status_of(Some(&search)).unwrap(),
            search: Some(search),
            ..empty_view(dir.path(), dir.path(), ProcSource::default(), None)
        };
        assert!(view.index.index_ready && !view.index.index_stale);
        assert!(!view.index.index_epoch.is_empty());
        assert_eq!(view.observed_index().unwrap(), view.index);

        // The first read pins the snapshot: a writer that moves the index afterwards does not
        // change what the snapshot's reader is told it read.
        let snapshot = view.read_snapshot().unwrap();
        assert_eq!(view.observed_index().unwrap(), view.index);
        write("2");
        assert_eq!(view.observed_index().unwrap(), view.index);
        drop(snapshot);
        // A later read sees the moved index, which this view never compared with the Vault.
        let moved = view.observed_index().unwrap();
        assert_eq!(moved.index_generation, 2);
        assert_eq!(moved.index_epoch, view.index.index_epoch);
        assert!(moved.index_stale);
    }

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(day_of("2026-01-01"), Some(20_454));
        assert_eq!(day_of("2026-01-01T10:00:00+02:00"), Some(20_454));
        assert_eq!(day_of("2026-13-01"), None);
        assert_eq!(day_of("soon"), None);
    }

    #[test]
    fn owners_contain_their_paths() {
        assert!(within("Projects/a/b.md", "Projects/a"));
        assert!(within("Projects/a", "Projects/a"));
        assert!(!within("Projects/ab/b.md", "Projects/a"));
        let (lo, hi) = within_bounds("Projects/a");
        for path in [
            "Projects/a",
            "Projects/a-2/b.md",
            "Projects/a.md",
            "Projects/a/b.md",
            "Projects/a/sub/c.md",
            "Projects/a0/b.md",
            "Projects/ab/b.md",
            "Projects/a_2/b.md",
        ] {
            let in_bounds = path >= lo.as_str() && path < hi.as_str();
            assert_eq!(in_bounds, path.starts_with("Projects/a/"), "{path}");
        }
        let (all_lo, all_hi) = path_bounds(None);
        for path in [
            "",
            "PRINCIPAL.md",
            "System/System.md",
            "Notes/caf\u{00E9}.md",
        ] {
            assert!(path >= all_lo.as_str() && path < all_hi.as_str(), "{path}");
        }
        assert_eq!(path_bounds(Some("Projects/a")), (lo, hi));
    }

    #[test]
    fn heads_resolve_from_files() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let (g, c) = fs_git_dirs(dir.path()).unwrap();
        assert_eq!((g.clone(), c.clone()), (git.clone(), git.clone()));
        assert_eq!(fs_head(&g, &c), None);
        fs::write(
            git.join("packed-refs"),
            "# pack-refs\nabc refs/heads/main\n",
        )
        .unwrap();
        assert_eq!(fs_head(&g, &c).as_deref(), Some("abc"));
        fs::write(git.join("refs/heads/main"), "def\n").unwrap();
        assert_eq!(fs_head(&g, &c).as_deref(), Some("def"));
        let linked = tempfile::tempdir().unwrap();
        let wt = git.join("worktrees/x");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join("commondir"), "../..\n").unwrap();
        fs::write(wt.join("HEAD"), "0123\n").unwrap();
        fs::write(
            linked.path().join(".git"),
            format!("gitdir: {}\n", wt.display()),
        )
        .unwrap();
        let (g, c) = fs_git_dirs(linked.path()).unwrap();
        assert_eq!(g, wt);
        assert_eq!(
            fs::canonicalize(&c).unwrap(),
            fs::canonicalize(&git).unwrap()
        );
        assert_eq!(fs_head(&g, &c).as_deref(), Some("0123"));
    }
}
