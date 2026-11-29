//! The acknowledgements as rows: the cache in `state.sqlite` and the read a gate makes.
//!
//! The Vault's history is the record: every [`Mark`] is one `Acknowledged` trailer of a Core
//! commit. `state.sqlite.acknowledgements` caches them in history order, and
//! `meta.acknowledged_through` names the Vault commit the rows are complete through.
//!
//! - A write turn's step 11 inserts the rows of its commit and moves the checkpoint in the
//!   transaction that writes the ledger row ([`insert`], [`set_checkpoint`]).
//! - Recovery brings the cache to `HEAD` under the writer lock ([`sync`]): nothing when the
//!   checkpoint is `HEAD`; the trailers of `checkpoint..HEAD` when the checkpoint is an
//!   ancestor of `HEAD`; otherwise, and whenever a rebuild is asked for, every row is dropped
//!   and the whole first-parent history is read again.
//! - A gate reads without a lock ([`Reader`]): the cache when its checkpoint is the Vault's
//!   `HEAD`, else the cache plus the trailers of the commits past the checkpoint, read with one
//!   bounded `git log`; when the cache is absent or its checkpoint left the history, the whole
//!   history. So a commit that is not settled yet, a hand-made commit on top and a state
//!   another build wrote all read exactly.

use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;

use super::probe::{self, GitEnv, ProbeError};
use super::registry::same_repository;
use super::trailer::{ACKNOWLEDGED, Acknowledgement, Digest, RECORD_SKIP, is_commit_id};
use crate::git::{CoreCommit, Repo, core_log_args, parse_core_log};
use crate::storage::{self, Db, StorageError, with_immediate_tx};
use crate::view::{fs_git_dirs, fs_head, stored_vault_id};

/// The `meta` key of the Vault commit the cache is complete through.
pub const CHECKPOINT_KEY: &str = "acknowledged_through";

/// How long a lock-free reader waits on a locked database.
pub const READ_BUSY: Duration = Duration::from_millis(250);

/// What acknowledged: a change of the owner's documents, or a stated reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Record,
    Reason,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Record => "record",
            Kind::Reason => "reason",
        }
    }
}

/// One acknowledgement with the Vault commit that made it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mark {
    /// The repository as its hub listed it.
    pub repository: String,
    /// The repository commit acknowledged.
    pub commit: String,
    pub digest: Digest,
    /// The Core commit that carries the trailer.
    pub vault_commit: String,
    pub kind: Kind,
    /// The subject of that commit: the reason of the write, or the reason given.
    pub subject: String,
    /// Its committer time, in seconds since the UNIX epoch.
    pub at: i64,
}

/// The acknowledgements a Core commit carries.
pub fn of_commit(commit: &CoreCommit) -> Vec<Mark> {
    let kind = if commit.trailer(RECORD_SKIP).is_some() {
        Kind::Reason
    } else {
        Kind::Record
    };
    let subject = commit.trailer("Reason").unwrap_or_default();
    commit
        .trailers
        .iter()
        .filter(|(key, _)| key == ACKNOWLEDGED)
        .filter_map(|(_, value)| Acknowledgement::parse(value))
        .map(|a| Mark {
            repository: a.repository,
            commit: a.commit,
            digest: a.digest,
            vault_commit: commit.commit.clone(),
            kind,
            subject: subject.to_owned(),
            at: commit.time,
        })
        .collect()
}

/// Whether a commit carries an acknowledgement.
pub fn acknowledges(commit: &CoreCommit) -> bool {
    commit.trailers.iter().any(|(key, _)| key == ACKNOWLEDGED)
}

/// Adds rows to the cache; a row already there stays as it is.
pub(crate) fn insert(tx: &Transaction<'_>, marks: &[Mark]) -> rusqlite::Result<usize> {
    let mut added = 0;
    for m in marks {
        added += tx.execute(
            "INSERT INTO acknowledgements(repository, commit_sha, digest, vault_commit, kind, \
                 subject, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(vault_commit, repository, commit_sha, digest) DO NOTHING",
            params![
                m.repository,
                m.commit,
                m.digest.as_str(),
                m.vault_commit,
                m.kind.as_str(),
                m.subject,
                m.at
            ],
        )?;
    }
    Ok(added)
}

/// Moves the checkpoint: the cache is complete through `commit`.
pub(crate) fn set_checkpoint(tx: &Transaction<'_>, commit: &str) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![CHECKPOINT_KEY, commit],
    )
    .map(|_| ())
}

/// The Vault commit the cache is complete through, `None` when it never was.
pub fn checkpoint(state: &Connection) -> rusqlite::Result<Option<String>> {
    Ok(state
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [CHECKPOINT_KEY],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .filter(|v| !v.is_empty()))
}

/// Whether the database holds the cache table (a state an earlier build wrote does not, until
/// this build opens it for writing).
pub fn has_table(state: &Connection) -> rusqlite::Result<bool> {
    state.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' \
             AND name = 'acknowledgements')",
        [],
        |r| r.get(0),
    )
}

fn row_to_mark(r: &rusqlite::Row<'_>) -> rusqlite::Result<Mark> {
    let digest: String = r.get(2)?;
    let kind: String = r.get(4)?;
    Ok(Mark {
        repository: r.get(0)?,
        commit: r.get(1)?,
        digest: Digest::parse(&digest).unwrap_or(Digest::Unknown),
        vault_commit: r.get(3)?,
        kind: if kind == "reason" {
            Kind::Reason
        } else {
            Kind::Record
        },
        subject: r.get(5)?,
        at: r.get(6)?,
    })
}

const COLUMNS: &str = "repository, commit_sha, digest, vault_commit, kind, subject, at";

/// Every cached row, in history order.
pub fn cached(state: &Connection) -> rusqlite::Result<Vec<Mark>> {
    let mut stmt = state.prepare(&format!(
        "SELECT {COLUMNS} FROM acknowledgements ORDER BY seq"
    ))?;
    let rows = stmt.query_map([], row_to_mark)?;
    rows.collect()
}

/// The cached rows of the repositories listed under one of `spellings`, in history order.
fn cached_of(state: &Connection, spellings: &[String]) -> rusqlite::Result<Vec<Mark>> {
    let mut stmt = state.prepare(&format!(
        "SELECT {COLUMNS}, seq FROM acknowledgements WHERE repository = ?1 ORDER BY seq"
    ))?;
    let mut found: Vec<(i64, Mark)> = Vec::new();
    for spelling in spellings {
        let rows = stmt.query_map([spelling], |r| Ok((r.get::<_, i64>(7)?, row_to_mark(r)?)))?;
        for row in rows {
            found.push(row?);
        }
    }
    found.sort_by_key(|(seq, _)| *seq);
    Ok(found.into_iter().map(|(_, m)| m).collect())
}

/// The spellings under which the cache lists the repository `repository` names.
fn spellings_of(state: &Connection, repository: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = state.prepare("SELECT DISTINCT repository FROM acknowledgements")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut found = Vec::new();
    for row in rows {
        let listed = row?;
        if same_repository(&listed, repository) {
            found.push(listed);
        }
    }
    Ok(found)
}

/// The cached acknowledgements of one repository, in history order. Under the writer lock
/// and after recovery the cache is the history.
pub fn cached_for(state: &Connection, repository: &str) -> rusqlite::Result<Vec<Mark>> {
    cached_of(state, &spellings_of(state, repository)?)
}

/// The cached reasons given since `cutoff` (UNIX seconds), in history order; none when the
/// state holds no cache yet.
pub fn cached_reasons(state: &Connection, cutoff: i64) -> rusqlite::Result<Vec<Mark>> {
    if !has_table(state)? {
        return Ok(Vec::new());
    }
    let mut stmt = state.prepare(&format!(
        "SELECT {COLUMNS} FROM acknowledgements WHERE kind = 'reason' AND at >= ?1 ORDER BY seq"
    ))?;
    let rows = stmt.query_map([cutoff], row_to_mark)?;
    rows.collect()
}

/// What [`sync`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Synced {
    /// Whether every row was dropped and read again from the history.
    pub rebuilt: bool,
    /// The rows added.
    pub added: usize,
}

/// Brings the cache to `head`, under the writer lock. `rebuild` drops every row first.
pub(crate) fn sync(
    repo: &Repo,
    state: &mut Connection,
    head: &str,
    rebuild: bool,
) -> Result<Synced, crate::turn::CoreError> {
    let through = checkpoint(state).map_err(StorageError::from)?;
    if !rebuild && through.as_deref() == Some(head) {
        return Ok(Synced::default());
    }
    let bound = through
        .filter(|_| !rebuild)
        .filter(|c| repo.is_commit(c) && repo.is_ancestor(c, head));
    let commits = repo.core_commits(bound.as_deref(), head)?;
    let marks: Vec<Mark> = commits.iter().flat_map(of_commit).collect();
    let added = with_immediate_tx(state, |tx| {
        if bound.is_none() {
            tx.execute("DELETE FROM acknowledgements", [])?;
        }
        let added = insert(tx, &marks)?;
        set_checkpoint(tx, head)?;
        Ok(added)
    })?;
    Ok(Synced {
        rebuilt: bound.is_none(),
        added,
    })
}

/// Why the acknowledgements could not be read without a lock.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("{0} is not a Git work tree")]
    NoVault(String),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Git(#[from] ProbeError),
}

impl From<rusqlite::Error> for ReadError {
    fn from(e: rusqlite::Error) -> ReadError {
        ReadError::Storage(e.into())
    }
}

/// The acknowledgements of the Vault's history, read without a lock.
pub struct Reader {
    /// The cache, when it is usable.
    state: Option<Connection>,
    /// The acknowledgements of the commits the cache does not cover, in history order.
    beyond: Vec<Mark>,
    /// Whether the cache alone answered.
    pub cache_current: bool,
}

/// The Core commits of the Vault in `bound..head`, read with one bounded `git log`.
fn history(
    env: &GitEnv,
    vault: &Path,
    bound: Option<&str>,
    head: &str,
    deadline: Instant,
) -> Result<Vec<Mark>, ProbeError> {
    let args = core_log_args(bound, head);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = probe::git(env, vault, &refs, None, deadline)?;
    Ok(parse_core_log(&out).iter().flat_map(of_commit).collect())
}

impl Reader {
    /// Opens the read over the Vault at `vault` and the state directory `state_path`.
    pub fn open(
        env: &GitEnv,
        vault: &Path,
        state_path: &Path,
        deadline: Instant,
    ) -> Result<Reader, ReadError> {
        let (git_dir, common) =
            fs_git_dirs(vault).ok_or_else(|| ReadError::NoVault(vault.display().to_string()))?;
        let head = match fs_head(&git_dir, &common).filter(|h| is_commit_id(h)) {
            Some(head) => head,
            None => probe::head(env, vault, deadline)?
                .ok_or_else(|| ReadError::NoVault(vault.display().to_string()))?,
        };
        let state = match stored_vault_id(&common) {
            Some(id) if state_path.join(Db::State.file_name()).is_file() => Some(
                storage::open_read_only_within(state_path, Db::State, &id, READ_BUSY)?,
            ),
            _ => None,
        };
        let through = match &state {
            Some(conn) if has_table(conn)? => checkpoint(conn)?,
            _ => None,
        };
        let Some(through) = through else {
            return Ok(Reader {
                state: None,
                beyond: history(env, vault, None, &head, deadline)?,
                cache_current: false,
            });
        };
        if through == head {
            return Ok(Reader {
                state,
                beyond: Vec::new(),
                cache_current: true,
            });
        }
        // The checkpoint lags: it must still be on HEAD's history for its rows to count.
        let ancestor = probe::git(
            env,
            vault,
            &["merge-base", "--is-ancestor", &through, &head],
            None,
            deadline,
        );
        match ancestor {
            Ok(_) => Ok(Reader {
                state,
                beyond: history(env, vault, Some(&through), &head, deadline)?,
                cache_current: false,
            }),
            Err(ProbeError::Failed { .. }) => Ok(Reader {
                state: None,
                beyond: history(env, vault, None, &head, deadline)?,
                cache_current: false,
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// The acknowledgements of the repository `repository` names, in history order.
    pub fn of(&self, repository: &str) -> Result<Vec<Mark>, ReadError> {
        let mut found = match &self.state {
            Some(conn) => cached_for(conn, repository)?,
            None => Vec::new(),
        };
        found.extend(
            self.beyond
                .iter()
                .filter(|m| same_repository(&m.repository, repository))
                .cloned(),
        );
        Ok(found)
    }

    /// The reasons given since `cutoff` (UNIX seconds), newest first, at most `limit`.
    pub fn reasons_since(&self, cutoff: i64, limit: usize) -> Result<Vec<Mark>, ReadError> {
        let mut found: Vec<Mark> = match &self.state {
            Some(conn) => cached_reasons(conn, cutoff)?,
            None => Vec::new(),
        };
        found.extend(
            self.beyond
                .iter()
                .filter(|m| m.kind == Kind::Reason && m.at >= cutoff)
                .cloned(),
        );
        found.reverse();
        found.truncate(limit);
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core_commit(commit: &str, trailers: &[(&str, &str)]) -> CoreCommit {
        CoreCommit {
            commit: commit.to_owned(),
            parent: None,
            time: 1_767_225_600,
            trailers: trailers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn a_commit_gives_one_mark_per_trailer_and_a_skip_is_a_reason() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let record = core_commit(
            "first",
            &[
                ("Request-Id", "r1"),
                ("Reason", "Record the parser work"),
                (ACKNOWLEDGED, &format!("{a} clean /srv/src/app")),
                (ACKNOWLEDGED, &format!("{b} unknown /srv/my projects/api")),
                (ACKNOWLEDGED, "not a value"),
            ],
        );
        let marks = of_commit(&record);
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].repository, "/srv/src/app");
        assert_eq!(marks[0].commit, a);
        assert_eq!(marks[0].digest, Digest::Clean);
        assert_eq!(marks[0].kind, Kind::Record);
        assert_eq!(marks[0].subject, "Record the parser work");
        assert_eq!(marks[0].vault_commit, "first");
        assert_eq!(marks[0].at, 1_767_225_600);
        assert_eq!(marks[1].repository, "/srv/my projects/api");
        assert_eq!(marks[1].digest, Digest::Unknown);
        assert!(acknowledges(&record));

        let reason = core_commit(
            "second",
            &[
                ("Request-Id", "r2"),
                ("Reason", "Formatting only, nothing to record"),
                (RECORD_SKIP, "Projects/app"),
                (ACKNOWLEDGED, &format!("{a} clean /srv/src/app")),
            ],
        );
        assert_eq!(of_commit(&reason)[0].kind, Kind::Reason);
        let plain = core_commit("third", &[("Request-Id", "r3"), ("Reason", "A note")]);
        assert!(of_commit(&plain).is_empty() && !acknowledges(&plain));
    }
}
