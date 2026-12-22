//! Crash recovery (`second-brain recover` and turn step 2).
//!
//! First, under the writer lock, the publish journal is settled: a swap a crashed publication
//! left in flight puts a person's displaced save back before any temporary file is removed.
//!
//! `refs/second-brain/settled == HEAD` together with `state.sqlite`'s `meta.settled_commit ==
//! HEAD` is the O(1) fast path: only stray staging files in the held directory are removed. The
//! checkpoint is written in the same transaction as the ledger rows, so a `state.sqlite` that
//! lost them (restored, replaced or pointed elsewhere) never hides behind the Git ref: its
//! `request_ledger` is rebuilt from the Core commits' trailers. Otherwise:
//!
//! 1. The real Git index is aligned: an entry still holding what a Core commit replaced is set
//!    to `HEAD`'s; an entry a person staged is kept.
//! 2. Every Core commit in `settled..HEAD` (first-parent chain) not yet reachable from
//!    `refs/second-brain/published` is published again: for each path its working-tree bytes
//!    are compared with the state before the commit and with `HEAD`; bytes equal to `before`
//!    are replaced by atomic exchange, bytes equal to `HEAD` are kept, and bytes equal to
//!    neither are a person's edit, kept untouched with Core's bytes recorded as a held save.
//!    So is a path that cannot be published as things stand; it stops nothing else.
//!    A commit a person made after the crash, from the bytes and the Git index the crash left,
//!    takes Core's text out of `HEAD` again: that text is recorded as a held save too
//!    ([`undone`]). `published` then advances to `HEAD`.
//! 3. Stray staging files in the working tree are removed when Git holds their bytes (any other
//!    bytes are kept as a held save) and `search.sqlite` is brought to `HEAD` (changed paths plus
//!    dirty ones; a rebuild when the indexed commit is unknown).
//! 4. The settlement of step 11 runs idempotently for every Core commit from its trailers
//!    (`request_ledger ON CONFLICT DO NOTHING`, matching proposals, followups), and `settled`
//!    advances to `HEAD`.
//!
//! An intervening human commit or `git pull` is the same walk: its Core ancestors are settled,
//! its own changes are reconciled into the index, and both refs advance to `HEAD`. Running
//! recovery twice in a row is a no-op the second time.
//!
//! What stays `unfinished` keeps every later write `busy`, so only what concerns the whole Vault
//! does: a full disk, a Git index another process has locked. What waits for one folder is
//! `waiting` and stops no write. The explicit `second-brain recover` also tries again the paths
//! that are held because they could not be published, and the temporary files of such folders.
//!
//! A Core commit is its `Request-Id` and `Input-Digest` trailers, not only its SHA. When the
//! settled commit is no longer in `HEAD`'s history (a rebase, an amend, a reset or a branch
//! switch), the settlement walks every Core commit of `HEAD` and reconciles the ledger with the
//! Vault history (`HEAD` and the local branches): a row whose commit left the history moves to
//! the reachable commit carrying the same request id (a rebased or amended copy), and a row
//! without one is dropped with its stored receipt, so a resend of that request applies again as
//! a new write. A row naming another commit still in the history (a cherry-pick) stands. An
//! explicit `second-brain recover` also reconciles rows a deleted branch left behind.
//!
//! The cached acknowledgements ([`crate::record::marks`]) have their own checkpoint,
//! `meta.acknowledged_through`, because another build may settle commits without knowing the
//! cache. Every recovery brings them to `HEAD` before anything else: nothing when the
//! checkpoint is `HEAD`, the trailers of the commits past it when it is an ancestor of `HEAD`,
//! and a rebuild from the whole first-parent history otherwise and on every explicit
//! `second-brain recover`.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::publish::{
    FileMode, JournalEntry, Placed, Publisher, Unpublished, Wanted, WentThrough,
    go_through_unpublished, held_saves, hold_undone, journal_entries, lasting, recover_journal,
    settle_stray_temp, sweep_staging,
};
use super::request::{Advisory, HeldSave};
use super::{Core, CoreError, Faults};
use crate::git::{CORE_EMAIL, CoreCommit, Entry, GitError, PUBLISHED_REF, Repo, SETTLED_REF, Tree};
use crate::index::Snapshot;
use crate::record::marks;
use crate::session::{self, ProcSource};
use crate::storage::with_immediate_tx;

/// What recovery did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RecoveryReport {
    pub fast_path: bool,
    pub head: String,
    pub settled_before: Option<String>,
    pub core_commits: Vec<String>,
    /// Paths recovery published.
    pub published: Vec<String>,
    /// Paths holding a person's edit that recovery kept.
    pub kept: Vec<String>,
    /// Paths whose save a crashed publication displaced and recovery put back.
    pub restored: Vec<String>,
    pub held_saves: Vec<HeldSave>,
    /// Real-index entries a person staged, left alone.
    pub index_kept: Vec<String>,
    /// Request ids whose ledger rows recovery wrote.
    pub ledger_restored: Vec<String>,
    /// Request ids whose ledger rows moved to a rebased or amended copy of their commit.
    pub ledger_rebound: Vec<String>,
    /// Request ids whose commits left the Vault history; their rows were removed.
    pub ledger_dropped: Vec<String>,
    /// Stray staging files removed.
    pub removed_temps: Vec<String>,
    pub reindexed: bool,
    /// Whether the cached acknowledgements were dropped and read again from the history.
    pub acknowledgements_rebuilt: bool,
    /// How many acknowledgements recovery read from the history into the cache: every one
    /// after a rebuild, else those of the commits past the checkpoint.
    pub acknowledgements_added: usize,
    /// What waits for the cause it names to go, such as a folder Core may not change. It stops no
    /// write; the next recovery tries again.
    pub waiting: Vec<String>,
    /// What could not be finished; the next turn tries again.
    pub unfinished: Vec<String>,
    /// The Vault paths `unfinished` is about.
    #[serde(skip)]
    pub unfinished_paths: Vec<String>,
}

/// A commit to settle and the paths whose followups it closes.
pub(crate) struct Settling {
    pub commit: CoreCommit,
    pub paths: Vec<String>,
    /// The receipt's advisories and held saves (JSON) a replay returns.
    pub receipt: Option<String>,
}

/// The `meta` key of the settlement checkpoint.
pub const SETTLED_KEY: &str = "settled_commit";

/// The `meta` key of a request's stored receipt metadata.
pub fn receipt_key(request_id: &str) -> String {
    format!("receipt:{request_id}")
}

/// The commit `state.sqlite` last settled through.
pub(crate) fn checkpoint(state: &Connection) -> Result<Option<String>, CoreError> {
    Ok(state
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [SETTLED_KEY],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(crate::storage::StorageError::from)?
        .filter(|v| !v.is_empty()))
}

/// What a settlement did to the request ledger.
#[derive(Debug, Default)]
pub(crate) struct Settled {
    /// Request ids whose rows were inserted.
    pub inserted: Vec<String>,
    /// Request ids whose rows moved to the reachable copy of their commit.
    pub rebound: Vec<String>,
    /// Request ids whose commits left the Vault history; their rows were removed.
    pub dropped: Vec<String>,
}

/// The Vault history a settlement reconciles the ledger against.
pub(crate) struct History {
    /// Every commit reachable from `HEAD` or a local branch.
    pub commits: BTreeSet<String>,
    /// Whether the settled commits are every Core commit of `HEAD`'s history: only then is a row
    /// whose commit left the history, and that none of them copies, dropped.
    pub complete: bool,
}

/// The request ids whose ledger rows name a commit outside `history`.
pub fn ledger_outside(
    state: &Connection,
    history: &BTreeSet<String>,
) -> Result<Vec<String>, crate::storage::StorageError> {
    let mut stmt = state.prepare("SELECT request_id, commit_sha FROM request_ledger")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut outside = Vec::new();
    for row in rows {
        let (id, commit) = row?;
        if !history.contains(&commit) {
            outside.push(id);
        }
    }
    Ok(outside)
}

/// Whether a commit's request id already has a ledger row naming another commit.
fn clashes(state: &Connection, commits: &[CoreCommit]) -> Result<bool, CoreError> {
    for c in commits {
        let Some(id) = c.request_id() else { continue };
        let found: Option<String> = state
            .query_row(
                "SELECT commit_sha FROM request_ledger WHERE request_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(crate::storage::StorageError::from)?;
        if found.is_some_and(|f| f != c.commit) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Step 11 for each commit, in one `state.sqlite` transaction that also moves the
/// `settled_commit` checkpoint to `through`. With a `history`, ledger rows whose commits left it
/// are rebound to a settled copy carrying the same request id, or dropped when the settled
/// commits are complete.
pub(crate) fn settle(
    state: &mut Connection,
    commits: &[Settling],
    through: &str,
    proc: &ProcSource,
    ttl_days: u32,
    history: Option<&History>,
) -> Result<Settled, CoreError> {
    let at = session::now();
    let result = with_immediate_tx(state, |tx| {
        let mut done = Settled::default();
        // Rows naming a commit outside the history, by request id: (digest, commit).
        let mut orphaned: BTreeMap<String, (String, String)> = BTreeMap::new();
        if let Some(h) = history {
            let mut stmt =
                tx.prepare("SELECT request_id, input_digest, commit_sha FROM request_ledger")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (id, digest, commit) = row?;
                if !h.commits.contains(&commit) {
                    orphaned.insert(id, (digest, commit));
                }
            }
        }
        for s in commits {
            let c = &s.commit;
            let (Some(request_id), Some(digest)) = (c.request_id(), c.input_digest()) else {
                continue;
            };
            let added = tx.execute(
                "INSERT INTO request_ledger(request_id, input_digest, commit_sha) \
                 VALUES (?1, ?2, ?3) ON CONFLICT(request_id) DO NOTHING",
                params![request_id, digest, c.commit],
            )?;
            if added > 0 {
                done.inserted.push(request_id.to_owned());
            } else if let Some((old_digest, old_commit)) = orphaned.remove(request_id) {
                // A rebase or an amend copied the commit: the row follows the copy.
                tx.execute(
                    "UPDATE request_ledger SET input_digest = ?2, commit_sha = ?3 \
                     WHERE request_id = ?1",
                    params![request_id, digest, c.commit],
                )?;
                if old_digest != digest {
                    tx.execute("DELETE FROM meta WHERE key = ?1", [receipt_key(request_id)])?;
                }
                tx.execute(
                    "UPDATE proposals SET commit_sha = ?3 WHERE request_id = ?1 AND commit_sha = ?2",
                    params![request_id, old_commit, c.commit],
                )?;
                done.rebound.push(request_id.to_owned());
            } else {
                let found: Option<String> = tx
                    .query_row(
                        "SELECT commit_sha FROM request_ledger WHERE request_id = ?1",
                        [request_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if found.as_deref() != Some(c.commit.as_str()) {
                    // Another commit of the history carries the same request id (a
                    // cherry-pick): the row keeps naming the earlier one.
                    continue;
                }
            }
            if let Some(receipt) = &s.receipt {
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
                    params![receipt_key(request_id), receipt],
                )?;
            }
            if let Some(proposal) = c.trailer("Proposal-Id") {
                let via = c.trailer("Approved").filter(|v| matches!(*v, "tty" | "ui"));
                tx.execute(
                    "UPDATE proposals SET state = 'committed', commit_sha = ?3, decided_at = ?4, \
                         change_set = NULL, approved_via = COALESCE(?5, approved_via) \
                     WHERE request_id = ?1 AND input_digest = ?2 AND state = 'pending'",
                    params![proposal, digest, c.commit, at, via],
                )?;
            }
            if let Some(who) = c.trailer("Session") {
                session::close(tx, who, &s.paths, at)?;
            }
            marks::insert(tx, &marks::of_commit(c))?;
        }
        if history.is_some_and(|h| h.complete) {
            for id in orphaned.keys() {
                tx.execute("DELETE FROM request_ledger WHERE request_id = ?1", [id])?;
                tx.execute("DELETE FROM meta WHERE key = ?1", [receipt_key(id)])?;
                done.dropped.push(id.clone());
            }
        }
        session::reap(tx, proc, ttl_days, at)?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SETTLED_KEY, through],
        )?;
        // The cache was complete through the commit before these (recovery saw to that
        // under this lock), so it is complete through `through` now.
        marks::set_checkpoint(tx, through)?;
        Ok(done)
    })?;
    Ok(result)
}

/// Aligns the real index for paths Core commits wrote: an entry still holding a state a Core
/// commit replaced or wrote moves to `HEAD`'s entry; any other staged entry is a person's and
/// is returned untouched.
pub(crate) fn align_index(
    repo: &Repo,
    head: &str,
    written: &BTreeMap<String, Vec<Option<Entry>>>,
) -> Result<Vec<String>, CoreError> {
    if written.is_empty() {
        return Ok(Vec::new());
    }
    let staged = repo.staged(head)?;
    let tree = repo.tree(head)?;
    let mut set = Vec::new();
    let mut kept = Vec::new();
    for (path, states) in written {
        let Some(entry) = staged.get(path) else {
            continue;
        };
        // The full entry (mode and object id): a mode-only change a person staged is theirs.
        let stale = states.iter().any(|s| s.as_ref() == entry.as_ref());
        if stale {
            set.push((path.clone(), tree.get(path).cloned()));
        } else {
            kept.push(path.clone());
        }
    }
    repo.set_index_entries(&set)?;
    Ok(kept)
}

/// The last Core commit of a walk that changed a path, and what it did there.
struct Last {
    commit: String,
    before: Option<Entry>,
    after: Option<Entry>,
    /// Whether the commit's files had been published when the walk began.
    done: bool,
}

/// The first seven digits of a commit id, as Git shows it.
fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The commit, not Core's, that last changed `path`, for a message.
pub(crate) fn changed_by(repo: &Repo, head: &str, path: &str) -> Result<String, GitError> {
    Ok(repo
        .path_log(head, path)?
        .into_iter()
        .find(|(_, _, email, _)| email != CORE_EMAIL)
        .map_or_else(
            || "a later commit".to_owned(),
            |(commit, ..)| format!("commit {}", short(&commit)),
        ))
}

/// Holds the text of every Core write a later commit took out of `HEAD`. A commit made from the
/// bytes and the Git index a crash left behind puts the old text back without its author
/// knowing; nothing in the work tree shows it afterwards.
fn undone(
    core: &Core,
    head: &str,
    tree: &Tree,
    last: &BTreeMap<String, Last>,
    already: &BTreeSet<(String, String)>,
) -> Result<Vec<HeldSave>, CoreError> {
    let mut held = Vec::new();
    for (path, wrote) in last {
        let now = tree.get(path);
        if now == wrote.after.as_ref()
            || (wrote.done && now != wrote.before.as_ref())
            || already.contains(&(wrote.commit.clone(), path.clone()))
        {
            continue;
        }
        let by = changed_by(&core.repo, head, path)?;
        let detail = if now == wrote.before.as_ref() {
            format!(
                "{by} put back what the document held before this write, which a crash had kept \
                 from the disk; neither Git's HEAD nor the disk holds the write"
            )
        } else {
            format!(
                "{by} replaced this write, which a crash had kept from the disk; its text may be \
                 missing from the document"
            )
        };
        let bytes = match &wrote.after {
            Some(entry) => Some(core.repo.blob(&entry.oid)?),
            None => None,
        };
        held.push(hold_undone(
            &core.held_dir(),
            &wrote.commit,
            path,
            bytes.as_deref(),
            &detail,
        )?);
    }
    Ok(held)
}

/// The first commit after the one of `save` that changed its path, and whether Core made it.
/// `None` when the history does not show the two one after the other.
fn replaced_by(
    repo: &Repo,
    head: &str,
    save: &HeldSave,
) -> Result<Option<(String, bool)>, GitError> {
    let mut next = None;
    for (commit, _, email, _) in repo.path_log(head, &save.path)? {
        if commit == save.commit {
            return Ok(next);
        }
        next = Some((commit, email == CORE_EMAIL));
    }
    Ok(None)
}

/// Goes through the held paths that could not be published. A write that a later commit took out
/// of `HEAD` stays held as an undone one: the file on disk holds the old text, so a person who
/// commits what `git status` shows undoes it without knowing. With `retry` the others are tried
/// again.
fn unpublished(core: &Core, head: &str, retry: bool) -> Result<WentThrough, CoreError> {
    let repo = &core.repo;
    let held_dir = core.held_dir();
    if !held_saves(&held_dir).iter().any(|s| s.unpublished) {
        return Ok(WentThrough::default());
    }
    let tree = repo.tree(head)?;
    let bytes = |entry: Option<&Entry>| entry.map(|e| repo.blob(&e.oid)).transpose();
    let look = |save: &HeldSave| -> Result<Unpublished, GitError> {
        // A commit outside the history leaves the record alone: nothing else may hold its text.
        if !repo.is_commit(&save.commit) || !repo.is_ancestor(&save.commit, head) {
            return Ok(Unpublished::Leave);
        }
        let changes = repo.changes(&save.commit)?;
        let (before, after) = changes.get(&save.path).cloned().unwrap_or_default();
        let now = tree.get(&save.path);
        if now != after.as_ref() {
            let by = match replaced_by(repo, head, save)? {
                // Core builds on the revision it read, so its next write replaced this one knowingly.
                Some((_, true)) => return Ok(Unpublished::Superseded),
                Some((commit, false)) => format!("commit {}", short(&commit)),
                None => "a later commit".to_owned(),
            };
            return Ok(Unpublished::Undone(if now == before.as_ref() {
                format!(
                    "{by} put back what the document held before this write, which could not be \
                     put in place; neither Git's HEAD nor the disk holds the write"
                )
            } else {
                format!(
                    "{by} replaced this write, which could not be put in place; its text may be \
                     missing from the document"
                )
            }));
        }
        if !retry {
            return Ok(Unpublished::Leave);
        }
        // The source of a move goes with its destination, unless `HEAD` has a document there again.
        let source = save
            .source
            .as_ref()
            .filter(|from| !tree.contains_key(*from))
            .and_then(|from| changes.get(from)?.0.as_ref());
        Ok(Unpublished::Retry(Wanted {
            before: bytes(before.as_ref())?,
            after: bytes(after.as_ref())?,
            executable: after.is_some_and(|e| e.mode == "100755"),
            source: bytes(source)?,
        }))
    };
    let mut failed = None;
    let went = go_through_unpublished(
        repo.root(),
        core.vault.device(),
        &held_dir,
        core.opts.allow_non_exchange_rename,
        &mut |save| {
            look(save).unwrap_or_else(|e| {
                failed = Some(e);
                Unpublished::Leave
            })
        },
    )?;
    match failed {
        Some(e) => Err(e.into()),
        None => Ok(went),
    }
}

/// Settles the temporary files a crash left in the work tree. One the journal still names holds
/// what its swap displaced and waits with it.
fn sweep_temps(core: &Core, head: &str, snap: &Snapshot, report: &mut RecoveryReport) {
    let repo = &core.repo;
    let held_dir = core.held_dir();
    let waiting: BTreeSet<String> = journal_entries(&held_dir)
        .unwrap_or_default()
        .iter()
        .map(JournalEntry::temp_path)
        .collect();
    let known = |data: &[u8]| repo.has_object(&repo.blob_id(data));
    for temp in snap.survey.temps.iter().filter(|t| !waiting.contains(*t)) {
        match settle_stray_temp(
            repo.root(),
            core.vault.device(),
            &held_dir,
            head,
            temp,
            &known,
        ) {
            Ok(Some(Ok(()))) => report.removed_temps.push(temp.clone()),
            Ok(Some(Err(save))) => report.held_saves.push(save),
            Ok(None) => {}
            Err(e) if lasting(&e) => report.waiting.push(format!("{temp}: {e}")),
            Err(e) => report.unfinished.push(format!("{temp}: {e}")),
        }
    }
}

/// Recovery. `thorough` (the explicit `second-brain recover`) also checks every ledger row
/// against the Vault history and tries the held unpublished paths again, even on the fast path;
/// a turn's step 2 stays O(1).
pub(crate) fn run(
    core: &Core,
    state: &mut Connection,
    search: &mut Connection,
    faults: &Faults,
    thorough: bool,
) -> Result<RecoveryReport, CoreError> {
    let repo = &core.repo;
    let held_dir = core.held_dir();
    let dev = core.vault.device();
    let mut report = RecoveryReport {
        removed_temps: sweep_staging(&held_dir)
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        ..RecoveryReport::default()
    };
    // 0. Swaps in flight, before any temporary file is removed.
    match recover_journal(repo.root(), dev, &held_dir) {
        Ok(j) => {
            report.restored = j.restored;
            report.held_saves.extend(j.rescued);
            report.removed_temps.extend(j.removed);
            report
                .waiting
                .extend(j.waiting.iter().map(ToString::to_string));
        }
        Err(e) => {
            report.head = repo.head()?;
            report.unfinished.push(format!("the publish journal: {e}"));
            return Ok(report);
        }
    }
    let head = repo.head()?;
    // The acknowledgements first: their checkpoint is their own, and every later step and
    // every later turn reads the cache as the history.
    let synced = marks::sync(repo, state, &head, thorough)?;
    report.acknowledgements_rebuilt = synced.rebuilt;
    report.acknowledgements_added = synced.added;
    if thorough {
        let went = unpublished(core, &head, true)?;
        report.published = went.published;
        report.held_saves.extend(went.held);
    }
    let settled = repo.resolve_ref(SETTLED_REF)?;
    let checkpoint = checkpoint(state)?;
    report.head = head.clone();
    report.settled_before = settled.clone();
    let mut history = None;
    let mut orphans = false;
    if thorough {
        let commits = repo.history_commits()?;
        orphans = !ledger_outside(state, &commits)?.is_empty();
        history = Some(commits);
    }
    if !orphans
        && settled.as_deref() == Some(head.as_str())
        && checkpoint.as_deref() == Some(head.as_str())
    {
        report.fast_path = report.published.is_empty();
        if thorough {
            let snap = core.snapshot()?;
            sweep_temps(core, &head, &snap, &mut report);
            if !report.fast_path {
                report.reindexed = core
                    .refresh_index(search, &snap, &BTreeSet::new())?
                    .is_some();
            }
        }
        return Ok(report);
    }
    let bound = settled.filter(|s| repo.is_commit(s));
    let commits = repo.core_commits(bound.as_deref(), &head)?;
    report.core_commits = commits.iter().map(|c| c.commit.clone()).collect();
    // The ledger is settled from its own checkpoint: a state.sqlite without one (or one off
    // HEAD's history) is rebuilt from every Core commit's trailers.
    let checked = checkpoint.filter(|c| repo.is_commit(c) && repo.is_ancestor(c, &head));
    let settle_bound = match (&bound, &checked) {
        _ if orphans => None,
        (Some(b), Some(c)) if repo.is_ancestor(c, b) => Some(c.clone()),
        (Some(b), Some(_)) => Some(b.clone()),
        _ => None,
    };
    let settle_commits = if settle_bound == bound {
        commits.clone()
    } else {
        repo.core_commits(settle_bound.as_deref(), &head)?
    };
    let published = repo.resolve_ref(PUBLISHED_REF)?;
    let tree = repo.tree(&head)?;

    let mut latest: BTreeMap<String, (String, Option<Entry>)> = BTreeMap::new();
    let mut last: BTreeMap<String, Last> = BTreeMap::new();
    // The source of each unpublished move, and where it went.
    let mut moved: BTreeMap<String, String> = BTreeMap::new();
    let mut written: BTreeMap<String, Vec<Option<Entry>>> = BTreeMap::new();
    let mut changed_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in &commits {
        let changes = repo.changes(&c.commit)?;
        let done = published
            .as_deref()
            .is_some_and(|p| repo.is_ancestor(&c.commit, p));
        for (path, (before, after)) in &changes {
            let states = written.entry(path.clone()).or_default();
            states.push(before.clone());
            states.push(after.clone());
            if !done {
                latest
                    .entry(path.clone())
                    .and_modify(|(commit, _)| *commit = c.commit.clone())
                    .or_insert_with(|| (c.commit.clone(), before.clone()));
            }
            last.insert(
                path.clone(),
                Last {
                    commit: c.commit.clone(),
                    before: before.clone(),
                    after: after.clone(),
                    done,
                },
            );
        }
        if !done {
            moved.extend(c.moves());
        }
        changed_paths.insert(c.commit.clone(), changes.keys().cloned().collect());
    }

    // 1. The real index, before any file: a person's commit made meanwhile takes `HEAD`'s
    // entries from it, not the ones the Core commits replaced.
    match align_index(repo, &head, &written) {
        Ok(kept) => report.index_kept = kept,
        Err(e) => report
            .unfinished
            .push(format!("the Git index of the Vault: {e}")),
    }

    // 2. Publish what the unpublished Core commits wrote. A path an earlier attempt held stays
    // as it is.
    let already: BTreeSet<(String, String)> = held_saves(&held_dir)
        .into_iter()
        .map(|s| (s.commit, s.path))
        .collect();
    let mut order: Vec<&String> = latest.keys().collect();
    order.sort_by_key(|p| (!tree.contains_key(*p), (*p).clone()));
    let mut specs = Vec::new();
    for path in &order {
        let (_, before) = &latest[*path];
        if let Some(e) = before {
            specs.push(e.oid.clone());
        }
        if let Some(e) = tree.get(*path) {
            specs.push(e.oid.clone());
        }
    }
    let blobs: BTreeMap<String, Vec<u8>> = specs
        .iter()
        .cloned()
        .zip(repo.cat_objects(&specs)?)
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect();
    let mut failed = false;
    for path in order {
        let (commit, before) = &latest[path];
        let wanted = tree.get(path);
        if already.contains(&(commit.clone(), path.clone())) {
            report.kept.push(path.clone());
            continue;
        }
        // The destination of a move that was not published: the document stays at its source.
        if wanted.is_none() && moved.get(path).is_some_and(|to| report.kept.contains(to)) {
            report.kept.push(path.clone());
            continue;
        }
        let publisher = Publisher {
            root: repo.root(),
            dev,
            held_dir: held_dir.clone(),
            commit,
            allow_rename: core.opts.allow_non_exchange_rename,
            race: None,
            crash_after_swap: false,
        };
        let before_bytes = before
            .as_ref()
            .and_then(|e| blobs.get(&e.oid))
            .map(Vec::as_slice);
        let after_bytes = wanted.and_then(|e| blobs.get(&e.oid)).map(Vec::as_slice);
        let mode = FileMode {
            executable: wanted.is_some_and(|e| e.mode == "100755"),
            like: moved
                .iter()
                .find(|(_, to)| *to == path)
                .map(|(from, _)| from.as_str()),
        };
        match publisher.place(path, before_bytes, after_bytes, mode) {
            Ok(Placed::Published) => report.published.push(path.clone()),
            Ok(Placed::AlreadyThere) => {}
            Ok(Placed::Held(save)) => {
                report.kept.push(path.clone());
                report.held_saves.push(save);
            }
            Err(e) => {
                failed = true;
                report
                    .unfinished
                    .push(format!("commit {} at {path}: {e}", short(commit)));
                report.unfinished_paths.push(path.clone());
            }
        }
    }
    if failed {
        return Ok(report);
    }
    // Only a walk from a known settled state can tell a commit that undid an unfinished write
    // from an ordinary edit of an old one.
    let known = |at: &Option<String>| at.as_ref().is_some_and(|c| repo.is_ancestor(c, &head));
    if known(&bound) && known(&published) {
        report
            .held_saves
            .extend(undone(core, &head, &tree, &last, &already)?);
    }
    // So may the commits since have undone a write that is held because its path was shut.
    report
        .held_saves
        .extend(unpublished(core, &head, false)?.held);
    if published.as_deref() != Some(head.as_str()) {
        repo.update_ref(PUBLISHED_REF, &head, None)?;
    }
    if faults.crash_in_recovery {
        return Err(CoreError::InjectedCrash(2));
    }

    // 3. Stray staging files and the index.
    let snap = core.snapshot()?;
    sweep_temps(core, &head, &snap, &mut report);
    // The paths the commits changed come from `indexed_commit..HEAD`, dirty ones from the stat
    // signatures: an index already at `HEAD` is left alone.
    report.reindexed = core
        .refresh_index(search, &snap, &BTreeSet::new())?
        .is_some();

    // 4. Settlement.
    for c in &settle_commits {
        if !changed_paths.contains_key(&c.commit) {
            let changes = repo.changes(&c.commit)?;
            changed_paths.insert(c.commit.clone(), changes.keys().cloned().collect());
        }
    }
    let held = held_saves(&held_dir);
    let settling: Vec<Settling> = settle_commits
        .iter()
        .map(|c| {
            let saves: Vec<&HeldSave> = held.iter().filter(|h| h.commit == c.commit).collect();
            let advisories: Vec<Advisory> = saves.iter().map(|h| h.advisory()).collect();
            Settling {
                paths: changed_paths.get(&c.commit).cloned().unwrap_or_default(),
                commit: c.clone(),
                receipt: Some(
                    serde_json::json!({"advisories": advisories, "held_saves": saves}).to_string(),
                ),
            }
        })
        .collect();
    // The ledger is reconciled with the Vault history when the walk covers all of HEAD (a
    // rewrite or switch left the checkpoint off HEAD's history) or a commit's request id is
    // already bound to another commit.
    let complete = settle_bound.is_none();
    if history.is_none() && (complete || clashes(state, &settle_commits)?) {
        history = Some(repo.history_commits()?);
    }
    let reconcile = history.map(|commits| History { commits, complete });
    let done = settle(
        state,
        &settling,
        &head,
        &core.opts.proc,
        core.opts.followup_ttl_days,
        reconcile.as_ref(),
    )?;
    report.ledger_restored = done.inserted;
    report.ledger_rebound = done.rebound;
    report.ledger_dropped = done.dropped;
    if report.unfinished.is_empty() {
        repo.update_ref(SETTLED_REF, &head, None)?;
    }
    Ok(report)
}
