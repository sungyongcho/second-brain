//! The single-writer turn: the normative 12-step write sequence and crash recovery.
//!
//! Under `<git-common-dir>/second-brain-writer.lock`:
//!
//! 1. verify the SQLite floor and the Vault id of `state.sqlite` and `search.sqlite`;
//! 2. recover unless `refs/second-brain/settled == HEAD` ([`recover`]);
//! 3. replay a known `request_id` (same `input_digest`) or refuse `request_conflict`;
//! 4. refresh dirty paths, refuse `unreadable`, `manual_edit` (working tree or Git index differs
//!    from `HEAD`, even when the caller read the dirty bytes) and `stale`;
//! 5. compose inbound wikilink rewrites for moves and retirements (`link_unrewritable`);
//! 6. judge the change set against the corpus, baseline-aware, with the Plan Gate (`judged`);
//! 7. gate rule changes, written-log changes and deletions (`approval_required`);
//! 8. commit atomically (`commit-tree` + expected-old-OID `update-ref`): from here on the caller
//!    always receives `committed`;
//! 9. publish by atomic exchange, keeping a concurrent save, and advance
//!    `refs/second-brain/published`;
//! 10. update `search.sqlite` (`indexed_commit = <new>`);
//! 11. settle `state.sqlite` in one transaction and advance `refs/second-brain/settled`;
//! 12. count the write in `metrics.sqlite`, best effort.
//!
//! A refusal from steps 3–7 opens a followup per named path for the session.

pub mod publish;
pub mod recover;
pub mod request;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};

pub use self::publish::{HELD_DIR, held_saves};
use self::publish::{Placed, Publisher};
pub use self::recover::RecoveryReport;
use self::recover::{Settling, align_index, settle};
pub use self::request::{
    Advisory, Approval, ApprovedVia, Change, CommittedReceipt, HeldSave, InvalidRequest, Outcome,
    Refusal, RefusalCode, Rewritten, TRAILER_KEYS, WriteRequest, commit_trailers,
};
use crate::config::{Config, ConfigError};
use crate::documents::links;
use crate::documents::lint::PLAN_WORK;
use crate::documents::text::blank_payload;
use crate::documents::{
    ApprovalKind, Effect, JudgeRules, Reading, Role, check_candidate, link_occurrences, parse,
};
use crate::fs_exchange::{Support, probe};
use crate::git::{
    CORE_EMAIL, CoreCommit, Entry, GitError, PUBLISHED_REF, Repo, SETTLED_REF, check_git_version,
    format_message, trailers,
};
use crate::index::{self, IndexError, IndexReport, Snapshot, SnapshotError};
use crate::lock::{LockError, WRITER_WAIT, WriterLock};
use crate::session::{self, ProcSource, SessionIdentity};
use crate::sqlite::check_sqlite_floor;
use crate::storage::{Db, Storage, StorageError, vault_id, with_immediate_tx};
use crate::vault::{Vault, VaultError, revision};

/// How long step 12 may take.
pub const METRICS_DEADLINE: Duration = crate::metrics::DEADLINE;

/// Why a turn failed without a refusal (an input or infrastructure error).
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error(transparent)]
    InvalidRequest(#[from] InvalidRequest),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A fault-injection crash (tests only).
    #[error("injected crash after step {0}")]
    InjectedCrash(u8),
}

impl From<crate::sqlite::SqliteError> for CoreError {
    fn from(e: crate::sqlite::SqliteError) -> CoreError {
        CoreError::Storage(e.into())
    }
}

/// What Core needs to run.
#[derive(Debug, Clone)]
pub struct CoreOptions {
    pub vault_path: PathBuf,
    pub state_path: PathBuf,
    pub rules: Arc<JudgeRules>,
    pub allow_non_exchange_rename: bool,
    /// `[governance] gate_all_writes`: every write needs `manual_review` approval.
    pub gate_all_writes: bool,
    pub followup_ttl_days: u32,
    pub lock_wait: Duration,
    /// Variables added to every Git command.
    pub git_env: Vec<(OsString, OsString)>,
    pub proc: ProcSource,
}

impl CoreOptions {
    pub fn new(vault_path: PathBuf, state_path: PathBuf) -> CoreOptions {
        CoreOptions {
            vault_path,
            state_path,
            rules: Arc::new(JudgeRules::default()),
            allow_non_exchange_rename: false,
            gate_all_writes: false,
            followup_ttl_days: 7,
            lock_wait: WRITER_WAIT,
            git_env: Vec::new(),
            proc: ProcSource::default(),
        }
    }

    pub fn from_config(config: &Config) -> Result<CoreOptions, ConfigError> {
        Ok(CoreOptions {
            rules: config.shared_rules()?,
            allow_non_exchange_rename: config.allow_non_exchange_rename,
            gate_all_writes: config.governance.gate_all_writes,
            followup_ttl_days: config.followup_ttl_days,
            ..CoreOptions::new(config.vault_path.clone(), config.state_path.clone())
        })
    }
}

/// Fault injection for the crash and race tests. Production callers leave it at the default.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// Return [`CoreError::InjectedCrash`] right after this step (8 to 11), as a process death.
    pub crash_after: Option<u8>,
    /// Crash inside recovery after it republished files.
    pub crash_in_recovery: bool,
    /// Write these bytes at this path between staging and the exchange (a concurrent save).
    pub concurrent_save: Option<(String, Vec<u8>)>,
    /// Return [`CoreError::InjectedCrash`]`(9)` right after the first exchange or move-aside of
    /// step 9, before the displaced bytes are inspected.
    pub crash_after_swap: bool,
    /// Make step 11's settlement fail (it is left to recovery).
    pub fail_settlement: bool,
    /// Treat the Vault's filesystem as lacking atomic exchange.
    pub unsupported_filesystem: bool,
    /// Hold the writer lock this long before working.
    pub hold_lock_for: Option<Duration>,
}

/// Who writes, under which approval.
#[derive(Debug, Clone)]
pub struct TurnContext {
    pub session: SessionIdentity,
    pub approval: Option<Approval>,
    /// `<owner>/RULES.md` paths `project add` creates; each is exempt from `rule_change` only
    /// while it is new and holds exactly [`crate::scaffold::OWNER_RULES_TEMPLATE`].
    pub scaffold: BTreeSet<String>,
    /// The diff manifest the principal reviewed: an approved turn refuses `stale` unless the
    /// manifest it composes now is identical.
    pub reviewed: Option<crate::proposals::DiffManifest>,
    #[doc(hidden)]
    pub faults: Faults,
}

impl TurnContext {
    pub fn new(session: SessionIdentity) -> TurnContext {
        TurnContext {
            session,
            approval: None,
            scaffold: BTreeSet::new(),
            reviewed: None,
            faults: Faults::default(),
        }
    }
}

/// The composed change set: the caller's changes plus Core's inbound-link rewrites.
pub(crate) struct Composed {
    /// Each path's new bytes (`None` = removed), in publication order.
    pub changes: Vec<(String, Option<Vec<u8>>)>,
    /// The mode each written path takes.
    pub modes: BTreeMap<String, String>,
    pub moves: BTreeMap<String, String>,
    pub successors: BTreeMap<String, String>,
    pub rewritten: Vec<Rewritten>,
    pub unrewritable: Vec<crate::documents::Problem>,
}

/// Steps 4–7 of a change set that nothing refused.
pub(crate) struct Evaluated {
    pub snap: Snapshot,
    pub composed: Composed,
    pub verdict: crate::documents::Verdict,
    /// The approvals local governance gates the change on (empty = auto-commit).
    pub gated: BTreeMap<String, BTreeSet<ApprovalKind>>,
}

/// The single-writer core of one Vault.
pub struct Core {
    pub(crate) opts: CoreOptions,
    pub(crate) vault: Vault,
    pub(crate) repo: Repo,
}

fn refused(refusal: Refusal) -> Outcome {
    Outcome::Refused(refusal)
}

fn running(path: &str, data: &[u8]) -> bool {
    matches!(parse(path, data), Ok(Reading::Document(d)) if d.state().is_some_and(|s| s.is_running()))
}

/// The ledger row of `request_id`: its input digest and commit.
fn ledger_row(
    state: &Connection,
    request_id: &str,
) -> Result<Option<(String, String)>, StorageError> {
    Ok(state
        .query_row(
            "SELECT input_digest, commit_sha FROM request_ledger WHERE request_id = ?1",
            [request_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Whether a slice has been running at any commit of its history, following Core moves.
pub fn slice_started(repo: &Repo, head: &str, path: &str) -> Result<bool, GitError> {
    let mut pending = vec![(head.to_owned(), path.to_owned())];
    let mut seen = BTreeSet::new();
    while let Some((start, name)) = pending.pop() {
        if !seen.insert((start.clone(), name.clone())) {
            continue;
        }
        let log = repo.path_log(&start, &name)?;
        let specs: Vec<String> = log.iter().map(|(c, ..)| format!("{c}:{name}")).collect();
        for ((_, parents, email, body), data) in log.iter().zip(repo.cat_objects(&specs)?) {
            if data.is_some_and(|d| running(&name, &d)) {
                return Ok(true);
            }
            if email == CORE_EMAIL
                && let Some(parent) = parents.first()
            {
                for (key, value) in trailers(body) {
                    if key == "Moved"
                        && let Some((old, new)) = crate::git::parse_pair(&value)
                        && new == name
                    {
                        pending.push((parent.clone(), old));
                    }
                }
            }
        }
    }
    Ok(false)
}

impl Core {
    /// Opens the Vault: `git >= 2.38`, the SQLite floor, a directory without symlinks, and the
    /// top-level work tree of a Git repository with a commit on a branch.
    pub fn open(opts: CoreOptions) -> Result<Core, CoreError> {
        check_git_version()?;
        check_sqlite_floor()?;
        let vault = Vault::open(&opts.vault_path)?;
        let repo = Repo::open(vault.root(), &opts.git_env)?;
        Ok(Core { opts, vault, repo })
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    pub fn options(&self) -> &CoreOptions {
        &self.opts
    }

    /// `<git-common-dir>/second-brain-held`.
    pub fn held_dir(&self) -> PathBuf {
        self.repo.common_dir().join(HELD_DIR)
    }

    /// The Vault's storage (its id created on first use).
    pub fn storage(&self) -> Result<Storage, CoreError> {
        Ok(Storage {
            state_path: self.opts.state_path.clone(),
            vault_id: vault_id::read_or_create(self.repo.common_dir())?,
        })
    }

    /// A judged snapshot of the working tree.
    pub fn snapshot(&self) -> Result<Snapshot, CoreError> {
        Ok(Snapshot::load(
            &self.vault,
            &self.repo,
            self.opts.rules.clone(),
        )?)
    }

    pub(crate) fn lock(&self, wait: Duration) -> Result<Result<WriterLock, Refusal>, CoreError> {
        match WriterLock::acquire(self.repo.common_dir(), wait) {
            Ok(lock) => Ok(Ok(lock)),
            Err(LockError::Busy { waited, .. }) => Ok(Err(Refusal::new(
                RefusalCode::Busy,
                format!("another writer held the Vault's writer lock for {waited:?}"),
            ))),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn open_dbs(&self) -> Result<Result<(Connection, Connection), Refusal>, CoreError> {
        let storage = self.storage()?;
        let mut opened = Vec::new();
        for db in [Db::State, Db::Search] {
            match storage.open(db) {
                Ok(conn) => opened.push(conn),
                Err(e @ StorageError::VaultMismatch { .. }) => {
                    return Ok(Err(Refusal::new(RefusalCode::VaultMismatch, e.to_string())));
                }
                Err(e) => return Err(e.into()),
            }
        }
        let search = opened.pop().expect("two connections");
        let state = opened.pop().expect("two connections");
        Ok(Ok((state, search)))
    }

    /// Runs crash recovery under the writer lock.
    pub fn recover(&self, faults: &Faults) -> Result<Result<RecoveryReport, Refusal>, CoreError> {
        let _lock = match self.lock(self.opts.lock_wait)? {
            Ok(lock) => lock,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let (mut state, mut search) = match self.open_dbs()? {
            Ok(dbs) => dbs,
            Err(refusal) => return Ok(Err(refusal)),
        };
        recover::run(self, &mut state, &mut search, faults, true).map(Ok)
    }

    /// Brings `search.sqlite` up to the working tree (`rebuild` = in place, from scratch) under
    /// the writer lock. Recovery runs first.
    pub fn index(&self, rebuild: bool) -> Result<Result<Option<IndexReport>, Refusal>, CoreError> {
        let _lock = match self.lock(self.opts.lock_wait)? {
            Ok(lock) => lock,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let (mut state, mut search) = match self.open_dbs()? {
            Ok(dbs) => dbs,
            Err(refusal) => return Ok(Err(refusal)),
        };
        recover::run(self, &mut state, &mut search, &Faults::default(), false)?;
        let snap = self.snapshot()?;
        if rebuild {
            return Ok(Ok(Some(index::rebuild(&mut search, &snap, &self.repo)?)));
        }
        Ok(Ok(index::refresh(
            &mut search,
            &snap,
            &self.repo,
            &BTreeSet::new(),
        )?))
    }

    /// Records a refusal's followups (and reaps) inside the turn, then returns it.
    pub(crate) fn refuse(
        &self,
        state: &mut Connection,
        request: &WriteRequest,
        ctx: &TurnContext,
        refusal: Refusal,
    ) -> Result<Outcome, CoreError> {
        let at = session::now();
        let paths = request.paths();
        with_immediate_tx(state, |tx| {
            session::record(
                tx,
                &ctx.session,
                &request.request_id,
                &paths,
                refusal.code.as_str(),
                &refusal.next_step,
                at,
            )?;
            session::reap(tx, &self.opts.proc, self.opts.followup_ttl_days, at)?;
            Ok(())
        })?;
        Ok(refused(refusal))
    }

    /// The receipt of an earlier commit of the same request.
    fn replayed(
        &self,
        state: &Connection,
        request: &WriteRequest,
        digest: &str,
        commit: &str,
    ) -> Result<CommittedReceipt, CoreError> {
        #[derive(serde::Deserialize, Default)]
        struct Stored {
            #[serde(default)]
            advisories: Vec<Advisory>,
            #[serde(default)]
            held_saves: Vec<HeldSave>,
        }
        let stored: Stored = state
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [recover::receipt_key(&request.request_id)],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(StorageError::from)?
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let changes = self.repo.changes(commit)?;
        let named: BTreeSet<String> = request.paths().into_iter().collect();
        let mut specs = Vec::new();
        for (path, (before, after)) in &changes {
            if !named.contains(path) {
                specs.extend(before.iter().chain(after.iter()).map(|e| e.oid.clone()));
            }
        }
        let blobs: BTreeMap<String, Vec<u8>> = specs
            .iter()
            .cloned()
            .zip(self.repo.cat_objects(&specs)?)
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        let rev = |e: &Option<Entry>| {
            e.as_ref()
                .and_then(|e| blobs.get(&e.oid))
                .map(|b| revision(b))
                .unwrap_or_default()
        };
        let rewritten = changes
            .iter()
            .filter(|(p, _)| !named.contains(*p))
            .map(|(path, (before, after))| Rewritten {
                path: path.clone(),
                before: rev(before),
                after: rev(after),
            })
            .collect();
        Ok(CommittedReceipt {
            status: "committed",
            request_id: request.request_id.clone(),
            input_digest: digest.to_owned(),
            commit_sha: commit.to_owned(),
            changed_paths: changes.keys().cloned().collect(),
            advisories: stored.advisories,
            replayed: true,
            rewritten,
            held_saves: stored.held_saves,
            pending: Vec::new(),
        })
    }

    /// Step 5: the caller's changes with every link to a moved or retired document rewritten.
    fn compose(&self, request: &WriteRequest, snap: &Snapshot) -> Result<Composed, CoreError> {
        let mut moves = BTreeMap::new();
        let mut successors = BTreeMap::new();
        for change in &request.changes {
            match change {
                Change::Move { path, to, .. } => {
                    moves.insert(path.clone(), to.clone());
                }
                Change::Delete {
                    path,
                    successor: Some(s),
                    ..
                } => {
                    successors.insert(path.clone(), s.clone());
                }
                _ => {}
            }
        }
        let plan_work = |path: &str| {
            snap.reading(path)
                .and_then(|r| r.place().role)
                .is_some_and(|role| PLAN_WORK.contains(&role))
        };
        let moved: BTreeMap<String, String> = moves
            .iter()
            .chain(successors.iter())
            .filter(|(old, _)| !plan_work(old))
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect();
        let mut changes: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        let mut modes = BTreeMap::new();
        let mut unrewritable = Vec::new();
        let mode_of = |path: &str| {
            snap.head_tree
                .get(path)
                .map_or_else(|| "100644".to_owned(), |e| e.mode.clone())
        };
        let rewrite = |path: &str, text: &str, out: &mut Vec<crate::documents::Problem>| {
            if moved.is_empty() {
                return text.to_owned();
            }
            let (new, found) = links::rewrite(path, text, &moved, &link_occurrences(text));
            out.extend(found);
            new
        };
        for change in &request.changes {
            match change {
                Change::Put { path, text, .. } => {
                    let text = rewrite(path, text, &mut unrewritable);
                    modes.insert(path.clone(), mode_of(path));
                    changes.push((path.clone(), Some(text.into_bytes())));
                }
                Change::Delete { path, .. } => changes.push((path.clone(), None)),
                Change::Move { path, to, .. } => {
                    let data = self.repo.blob_at(&snap.head, path)?.unwrap_or_default();
                    let data = match String::from_utf8(data) {
                        Ok(text) => rewrite(path, &text, &mut unrewritable).into_bytes(),
                        Err(e) => e.into_bytes(),
                    };
                    modes.insert(to.clone(), mode_of(path));
                    changes.push((to.clone(), Some(data)));
                    changes.push((path.clone(), None));
                }
            }
        }
        let named: BTreeSet<String> = request.paths().into_iter().collect();
        let mut rewritten = Vec::new();
        if !moved.is_empty() {
            for (path, reading) in &snap.corpus.readings {
                if named.contains(path) || !snap.corpus.admitted(path) {
                    continue;
                }
                let Some(doc) = reading.document() else {
                    continue;
                };
                let reaches = doc.occurrences.iter().any(|l| {
                    l.target
                        .as_deref()
                        .and_then(links::path_of)
                        .is_some_and(|p| moved.contains_key(&p))
                });
                if !reaches {
                    continue;
                }
                let new = rewrite(path, &doc.text, &mut unrewritable);
                if new != doc.text {
                    rewritten.push(Rewritten {
                        path: path.clone(),
                        before: doc.revision.clone(),
                        after: revision(new.as_bytes()),
                    });
                    modes.insert(path.clone(), mode_of(path));
                    changes.push((path.clone(), Some(new.into_bytes())));
                }
            }
        }
        Ok(Composed {
            changes,
            modes,
            moves,
            successors,
            rewritten,
            unrewritable,
        })
    }

    /// Whether the working tree holds the `HEAD` state of `path`. A file the snapshot does not
    /// read (not a document) is compared with its `HEAD` blob here: a clean attachment is never
    /// a person's uncommitted edit.
    fn matches_head(&self, snap: &Snapshot, path: &str) -> bool {
        if snap.matches_head(path) {
            return true;
        }
        match (snap.files.get(path), snap.head_tree.get(path)) {
            (None, Some(entry)) if snap.survey.files.contains_key(path) => self
                .vault
                .read(path)
                .is_ok_and(|read| self.repo.blob_id(&read.data) == entry.oid),
            _ => false,
        }
    }

    /// The revision of the working-tree bytes at `path`; a file the snapshot does not read (not
    /// a document) is read here, so the caller's revision of it is checked like any other.
    fn revision_of(&self, snap: &Snapshot, path: &str) -> Option<String> {
        if let Some(found) = snap.revision(path) {
            return Some(found.to_owned());
        }
        if !snap.survey.files.contains_key(path) {
            return None;
        }
        self.vault.read(path).ok().map(|read| revision(&read.data))
    }

    /// Steps 4–7 over a snapshot, without writing anything: unreadable targets, manual edits,
    /// stale revisions, inbound-link rewrites, the judge and the Plan Gate, and the approvals
    /// local governance gates on. Shared by the write turn and `propose`.
    pub(crate) fn evaluate(
        &self,
        request: &WriteRequest,
        snap: Snapshot,
        scaffold: &BTreeSet<String>,
    ) -> Result<Result<Evaluated, Refusal>, CoreError> {
        let named = request.paths();
        let blocked: Vec<(String, String)> = named
            .iter()
            .filter_map(|p| snap.blocked(p).map(|d| (p.clone(), d)))
            .collect();
        if !blocked.is_empty() {
            let detail = blocked
                .iter()
                .map(|(_, d)| d.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Ok(Err(Refusal::new(RefusalCode::Unreadable, detail)
                .paths(blocked.into_iter().map(|(p, _)| p))));
        }
        let staged = self.repo.staged(&snap.head)?;
        let manual: Vec<String> = named
            .iter()
            .filter(|p| !self.matches_head(&snap, p) || staged.contains_key(*p))
            .cloned()
            .collect();
        if !manual.is_empty() {
            return Ok(Err(Refusal::new(
                RefusalCode::ManualEdit,
                "the person changed these paths and has not committed them",
            )
            .paths(manual)));
        }
        let mut current = BTreeMap::new();
        for change in &request.changes {
            let found = self.revision_of(&snap, change.path());
            if found.as_deref() != change.revision() {
                current.insert(change.path().to_owned(), found);
            }
            if let Change::Move { to, .. } = change
                && let Some(found) = self.revision_of(&snap, to)
            {
                current.insert(to.clone(), Some(found));
            }
        }
        if !current.is_empty() {
            let mut refusal = Refusal::new(
                RefusalCode::Stale,
                "these paths do not hold the revision read",
            )
            .paths(current.keys().cloned());
            refusal.current = current;
            return Ok(Err(refusal));
        }

        // Step 5: inbound link rewrites.
        let composed = self.compose(request, &snap)?;
        if !composed.unrewritable.is_empty() {
            let mut refusal = Refusal::new(
                RefusalCode::LinkUnrewritable,
                "step 5 cannot rewrite these inbound links in place",
            )
            .paths(composed.unrewritable.iter().map(|p| p.path.clone()));
            refusal.problems = composed.unrewritable.clone();
            return Ok(Err(refusal));
        }
        let dirty_sources: Vec<String> = composed
            .rewritten
            .iter()
            .filter(|r| !self.matches_head(&snap, &r.path) || staged.contains_key(&r.path))
            .map(|r| r.path.clone())
            .collect();
        if !dirty_sources.is_empty() {
            return Ok(Err(Refusal::new(
                RefusalCode::ManualEdit,
                "the rewrite of inbound links reaches paths the person changed and has not committed",
            )
            .paths(dirty_sources)));
        }

        // Blanking a non-empty document is a deletion in disguise: the judge and governance see
        // it as one, while the commit keeps the blank bytes the caller sent. Only valid text is
        // blank: a payload with a forbidden character is judged as text and refused.
        let blanked: BTreeSet<String> = request
            .changes
            .iter()
            .filter_map(|c| match c {
                Change::Put { path, text, .. } if blank_payload(text) => Some(path),
                _ => None,
            })
            .filter(|path| {
                self.repo
                    .blob_at(&snap.head, path)
                    .ok()
                    .flatten()
                    .is_some_and(|before| !String::from_utf8_lossy(&before).trim().is_empty())
            })
            .cloned()
            .collect();
        let judged: Vec<(String, Option<Vec<u8>>)> = composed
            .changes
            .iter()
            .map(|(path, data)| {
                if blanked.contains(path) {
                    (path.clone(), None)
                } else {
                    (path.clone(), data.clone())
                }
            })
            .collect();

        // Step 6: the judge and the Plan Gate.
        let mut began = BTreeMap::new();
        for (path, _) in &judged {
            if snap
                .reading(path)
                .and_then(Reading::document)
                .is_some_and(|d| {
                    d.role() == Role::Slice && d.state() == Some(crate::documents::SliceState::Held)
                })
            {
                began.insert(path.clone(), slice_started(&self.repo, &snap.head, path)?);
            }
        }
        let started = |p: &str| began.get(p).copied().unwrap_or(false);
        let verdict = check_candidate(
            &judged,
            &snap.corpus,
            &started,
            &composed.successors,
            &composed.moves,
        );
        if !verdict.unjudged.is_empty() {
            let detail = verdict
                .unjudged
                .iter()
                .map(|(p, e)| format!("{p} reads {}", e.join(", ")))
                .collect::<Vec<_>>()
                .join("; ");
            return Ok(Err(Refusal::new(
                RefusalCode::Unreadable,
                format!("the judgement reads entries Core cannot open: {detail}"),
            )
            .paths(verdict.unjudged.keys().cloned())));
        }
        if !verdict.problems.is_empty() {
            let mut refusal =
                Refusal::new(RefusalCode::Judged, "the change set adds refusing problems").paths(
                    verdict
                        .problems
                        .iter()
                        .map(|p| p.path.clone())
                        .collect::<BTreeSet<_>>(),
                );
            refusal.problems = verdict.problems.clone();
            return Ok(Err(refusal));
        }

        // Step 7: local governance.
        let mut gated = verdict.gated_approvals();
        // A move removes its source only as the other half of the move: it is no deletion unless
        // the role card gates the removal itself (plans and slices).
        for from in composed.moves.keys() {
            let card_gates = verdict
                .kinds
                .get(from)
                .is_some_and(|k| k.contains(&ApprovalKind::Deletion));
            if !card_gates && let Some(kinds) = gated.get_mut(from) {
                kinds.remove(&ApprovalKind::Deletion);
                if kinds.is_empty() {
                    gated.remove(from);
                }
            }
        }
        // The narrow scaffold exemption: a brand-new `<owner>/RULES.md` holding exactly the
        // embedded starter template.
        for path in scaffold {
            let exact = request.changes.iter().any(|c| {
                matches!(c, Change::Put { path: p, revision: None, text }
                    if p == path && text == crate::scaffold::OWNER_RULES_TEMPLATE)
            });
            if exact
                && path.ends_with("/RULES.md")
                && snap.revision(path).is_none()
                && gated
                    .get(path)
                    .is_some_and(|k| k.iter().all(|k| *k == ApprovalKind::RuleChange))
            {
                gated.remove(path);
            }
        }
        if self.opts.gate_all_writes {
            for path in &named {
                gated
                    .entry(path.clone())
                    .or_default()
                    .insert(ApprovalKind::ManualReview);
            }
        }
        Ok(Ok(Evaluated {
            snap,
            composed,
            verdict,
            gated,
        }))
    }

    /// Runs one write turn.
    pub fn write(&self, request: &WriteRequest, ctx: &TurnContext) -> Result<Outcome, CoreError> {
        request.validate()?;
        // Step 1: the lock.
        let _lock = match self.lock(self.opts.lock_wait)? {
            Ok(lock) => lock,
            Err(refusal) => return Ok(refused(refusal.paths(request.paths()))),
        };
        self.write_locked(request, ctx)
    }

    /// Takes the Vault's writer lock (`busy` when another writer holds it past `wait`).
    pub(crate) fn acquire(&self) -> Result<Result<WriterLock, Refusal>, CoreError> {
        self.lock(self.opts.lock_wait)
    }

    /// Steps 1–12 for a caller that already holds the writer lock.
    pub(crate) fn write_locked(
        &self,
        request: &WriteRequest,
        ctx: &TurnContext,
    ) -> Result<Outcome, CoreError> {
        request.validate()?;
        let digest = request.input_digest();
        let named = request.paths();

        // Step 1: the floor and the Vault id.
        if let Some(pause) = ctx.faults.hold_lock_for {
            std::thread::sleep(pause);
        }
        check_sqlite_floor()?;
        let (mut state, mut search) = match self.open_dbs()? {
            Ok(dbs) => dbs,
            Err(refusal) => return Ok(refused(refusal)),
        };

        // The branch is read under the lock, never trusted from `Core::open`.
        let branch = match self.repo.current_branch() {
            Ok(branch) => branch,
            Err(e) => {
                return Ok(refused(
                    Refusal::new(RefusalCode::Stale, e.to_string()).paths(named.clone()),
                ));
            }
        };

        // Step 2: recovery (O(1) when settled == HEAD).
        let recovered = recover::run(self, &mut state, &mut search, &ctx.faults, false)?;
        if !recovered.unfinished.is_empty() {
            return Ok(refused(Refusal::new(
                RefusalCode::Busy,
                format!(
                    "an earlier Core commit is not finished: {}",
                    recovered.unfinished.join("; ")
                ),
            )));
        }

        // Step 3: idempotent replay, before any revision check. A row naming a commit outside
        // the Vault history (a branch deleted after a later write settled the switch) never
        // replays: the ledger is reconciled first, which drops the row or moves it to a copy.
        let mut row = ledger_row(&state, &request.request_id)?;
        if let Some((_, commit)) = &row
            && !self.repo.is_ancestor(commit, &recovered.head)
            && !self.repo.history_commits()?.contains(commit)
        {
            let reconciled = recover::run(self, &mut state, &mut search, &ctx.faults, true)?;
            if !reconciled.unfinished.is_empty() {
                return Ok(refused(Refusal::new(
                    RefusalCode::Busy,
                    format!(
                        "an earlier Core commit is not finished: {}",
                        reconciled.unfinished.join("; ")
                    ),
                )));
            }
            row = ledger_row(&state, &request.request_id)?;
        }
        if let Some((stored, commit)) = row {
            if stored == digest {
                return Ok(Outcome::Committed(
                    self.replayed(&state, request, &digest, &commit)?,
                ));
            }
            let refusal = Refusal::new(
                RefusalCode::RequestConflict,
                format!(
                    "request id {} already names commit {commit} of another input",
                    request.request_id
                ),
            );
            return self.refuse(&mut state, request, ctx, refusal);
        }
        // One namespace with `propose`: a plain write never takes the id of a proposal, pending
        // or closed; only the approval of that proposal commits under it.
        let executing = ctx.approval.as_ref().and_then(|a| a.proposal_id.as_deref())
            == Some(request.request_id.as_str());
        if !executing && let Some(status) = crate::proposals::state_of(&state, &request.request_id)?
        {
            let refusal = Refusal::new(
                RefusalCode::RequestConflict,
                format!(
                    "request id {} already names a {status} proposal",
                    request.request_id
                ),
            );
            return self.refuse(&mut state, request, ctx, refusal);
        }

        // Steps 4–7: refresh, then evaluate.
        let snap = self.snapshot()?;
        index::refresh(&mut search, &snap, &self.repo, &BTreeSet::new())?;
        let ev = match self.evaluate(request, snap, &ctx.scaffold)? {
            Ok(ev) => ev,
            Err(refusal) => return self.refuse(&mut state, request, ctx, refusal),
        };
        if let Some(reviewed) = &ctx.reviewed {
            let mut now = crate::proposals::manifest_of(self, request, &ev)?;
            now.purge = reviewed.purge.clone();
            if &now != reviewed {
                let mut refusal = Refusal::new(
                    RefusalCode::Stale,
                    "the diff Core composes now differs from the reviewed diff manifest",
                )
                .paths(now.drift(reviewed));
                refusal.next_step = crate::proposals::STALE_NEXT_STEP.to_owned();
                return self.refuse(&mut state, request, ctx, refusal);
            }
            // A purge re-enumerates its owner folder under the lock: a file added since the
            // review (a new note, a finished slice) is never left behind or deleted unseen.
            if let Some(scope) = &reviewed.purge {
                let members = crate::proposals::purge_members(&ev.snap, &scope.owner);
                if members != scope.members {
                    let drift: BTreeSet<String> = members
                        .iter()
                        .chain(scope.members.iter())
                        .filter(|p| !(members.contains(p) && scope.members.contains(p)))
                        .cloned()
                        .collect();
                    let mut refusal = Refusal::new(
                        RefusalCode::Stale,
                        format!(
                            "the files under {} changed since the purge was reviewed",
                            scope.owner
                        ),
                    )
                    .paths(drift);
                    refusal.next_step = crate::proposals::STALE_NEXT_STEP.to_owned();
                    return self.refuse(&mut state, request, ctx, refusal);
                }
            }
        }
        if let Some(approval) = &ctx.approval {
            let mut wanted = approval.rewritten.clone();
            let mut found = ev.composed.rewritten.clone();
            wanted.sort();
            found.sort();
            if wanted != found {
                let mut refusal = Refusal::new(
                    RefusalCode::Stale,
                    "step 5 composes another rewrite of inbound links than the one approved",
                );
                refusal.current = found
                    .iter()
                    .map(|r| (r.path.clone(), Some(r.before.clone())))
                    .collect();
                return self.refuse(&mut state, request, ctx, refusal);
            }
        }
        let Evaluated {
            snap,
            composed,
            verdict,
            gated,
        } = ev;
        let gate = match &ctx.approval {
            None if !gated.is_empty() => Some(Refusal::new(
                RefusalCode::ApprovalRequired,
                "the change needs the principal's approval",
            )),
            Some(_) if gated.is_empty() => Some(Refusal::new(
                RefusalCode::ApprovalNotNeeded,
                "nothing in the change needs approval",
            )),
            Some(a) if !a.covers(&gated) => Some(Refusal::new(
                RefusalCode::ApprovalRequired,
                "the approval does not cover every gated change",
            )),
            _ => None,
        };
        if let Some(mut refusal) = gate {
            refusal.paths = gated.keys().cloned().collect();
            refusal.approvals = gated;
            return self.refuse(&mut state, request, ctx, refusal);
        }

        // Before the point of no return: the filesystem must swap atomically.
        let support = if ctx.faults.unsupported_filesystem {
            Support::Unsupported
        } else {
            probe(self.vault.root())?
        };
        if support != Support::Exchange && !self.opts.allow_non_exchange_rename {
            let refusal = Refusal::new(
                RefusalCode::UnsupportedFilesystem,
                format!(
                    "{} does not support atomic exchange renames",
                    self.vault.root().display()
                ),
            );
            return self.refuse(&mut state, request, ctx, refusal);
        }

        // Step 8: the atomic commit.
        let mut entries: Vec<(String, Option<Entry>)> = Vec::new();
        for (path, data) in &composed.changes {
            let entry = match data {
                None => None,
                Some(bytes) => Some(Entry {
                    mode: composed
                        .modes
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| "100644".into()),
                    oid: self.repo.write_blob(bytes)?,
                }),
            };
            entries.push((path.clone(), entry));
        }
        let trailers = commit_trailers(
            request,
            &digest,
            &ctx.session.session,
            ctx.approval.as_ref(),
        );
        let message = format_message(&request.reason, &trailers);
        let commit = self
            .repo
            .commit_tree(&snap.head, &entries, &message, &self.held_dir())?;
        if self.repo.current_branch().ok().as_deref() != Some(branch.as_str()) {
            let refusal = Refusal::new(
                RefusalCode::Stale,
                "HEAD switched to another branch during the turn",
            );
            return self.refuse(&mut state, request, ctx, refusal);
        }
        if let Err(e) = self
            .repo
            .advance_branch(&branch, &commit, &snap.head, &request.request_id)
        {
            if self.repo.head()? != snap.head {
                let refusal = Refusal::new(
                    RefusalCode::Stale,
                    "the branch moved between the refresh and the commit",
                );
                return self.refuse(&mut state, request, ctx, refusal);
            }
            return Err(e.into());
        }
        if ctx.faults.crash_after == Some(8) {
            return Err(CoreError::InjectedCrash(8));
        }

        // From here the write has landed: failures only leave work for recovery.
        let mut pending: Vec<String> = Vec::new();
        let mut held = Vec::new();

        // Step 9: publication.
        let publisher = Publisher {
            root: self.repo.root(),
            dev: self.vault.device(),
            held_dir: self.held_dir(),
            commit: &commit,
            allow_rename: self.opts.allow_non_exchange_rename,
            race: ctx.faults.concurrent_save.as_ref(),
            crash_after_swap: ctx.faults.crash_after_swap,
        };
        // A branch switch after the commit: the working tree belongs to another branch now, and
        // recovery publishes once HEAD names the commit's history again.
        if self.repo.current_branch().ok().as_deref() != Some(branch.as_str()) {
            pending.push("HEAD switched to another branch after the commit".to_owned());
        }
        let mut skip_removal: BTreeSet<String> = BTreeSet::new();
        let targets: BTreeMap<&str, &str> = composed
            .moves
            .iter()
            .map(|(a, b)| (b.as_str(), a.as_str()))
            .collect();
        for (path, after) in &composed.changes {
            if !pending.is_empty() {
                break;
            }
            if skip_removal.contains(path) {
                continue;
            }
            let before = self.repo.blob_at(&snap.head, path);
            let before = match before {
                Ok(b) => b,
                Err(e) => {
                    pending.push(format!("publication of {path}: {e}"));
                    break;
                }
            };
            let executable = composed.modes.get(path).is_some_and(|m| m == "100755");
            match publisher.place(path, before.as_deref(), after.as_deref(), executable) {
                Ok(Placed::Held(save)) => {
                    if let Some(source) = targets.get(path.as_str()) {
                        skip_removal.insert((*source).to_owned());
                    }
                    held.push(save);
                }
                Ok(_) => {}
                Err(e) => {
                    pending.push(format!("publication of {path}: {e}"));
                    break;
                }
            }
        }
        if pending.is_empty()
            && let Err(e) = self.repo.update_ref(PUBLISHED_REF, &commit, None)
        {
            pending.push(format!("{PUBLISHED_REF}: {e}"));
        }
        if pending.is_empty() {
            let mut written: BTreeMap<String, Vec<Option<Entry>>> = BTreeMap::new();
            for (path, entry) in &entries {
                written
                    .entry(path.clone())
                    .or_default()
                    .extend([snap.head_tree.get(path).cloned(), entry.clone()]);
            }
            if let Err(e) = align_index(&self.repo, &commit, &written) {
                pending.push(format!("git index: {e}"));
            }
        }
        if ctx.faults.crash_after == Some(9) || (ctx.faults.crash_after_swap && !pending.is_empty())
        {
            return Err(CoreError::InjectedCrash(9));
        }

        // Step 10: search.sqlite.
        if pending.is_empty() {
            let changed: BTreeSet<String> = entries.iter().map(|(p, _)| p.clone()).collect();
            let synced = self
                .snapshot()
                .and_then(|after| Ok(index::refresh(&mut search, &after, &self.repo, &changed)?));
            if let Err(e) = synced {
                pending.push(format!("search index: {e}"));
            }
        }
        if ctx.faults.crash_after == Some(10) {
            return Err(CoreError::InjectedCrash(10));
        }

        let mut advisories: Vec<Advisory> = verdict
            .soft_advisory
            .iter()
            .map(|p| Advisory {
                code: "doc_soft_limit".into(),
                path: p.clone(),
                detail: format!(
                    "{p} is over {} characters; consider splitting it or moving history into logs/",
                    self.opts.rules.soft_doc_chars
                ),
            })
            .collect();
        advisories.extend(
            verdict
                .reported
                .iter()
                .chain(verdict.existing.iter())
                .filter(|p| p.effect() != Effect::Reject)
                .map(|p| Advisory {
                    code: p.code.as_str().to_owned(),
                    path: p.path.clone(),
                    detail: p.detail.clone(),
                }),
        );
        advisories.extend(held.iter().map(|h| Advisory {
            code: "held_save".into(),
            path: h.path.clone(),
            detail: h.detail.clone(),
        }));
        // Step 11: state.sqlite settlement.
        if pending.is_empty() && ctx.faults.fail_settlement {
            pending.push("settlement: injected failure".to_owned());
        }
        if pending.is_empty() {
            let core_commit = CoreCommit {
                commit: commit.clone(),
                parent: Some(snap.head.clone()),
                trailers: trailers.clone(),
            };
            let settling = [Settling {
                commit: core_commit,
                paths: named.clone(),
                receipt: Some(
                    serde_json::json!({"advisories": advisories, "held_saves": held}).to_string(),
                ),
            }];
            match settle(
                &mut state,
                &settling,
                &commit,
                &self.opts.proc,
                self.opts.followup_ttl_days,
                None,
            ) {
                Ok(_) => {
                    if let Err(e) = self.repo.update_ref(SETTLED_REF, &commit, None) {
                        pending.push(format!("{SETTLED_REF}: {e}"));
                    }
                }
                Err(e) => pending.push(format!("settlement: {e}")),
            }
        }
        if ctx.faults.crash_after == Some(11) {
            return Err(CoreError::InjectedCrash(11));
        }

        // Step 12: metrics, best effort.
        let changed_paths: Vec<String> = entries
            .iter()
            .map(|(p, _)| p.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.count_writes(&entries, &composed.moves);

        Ok(Outcome::Committed(CommittedReceipt {
            status: "committed",
            request_id: request.request_id.clone(),
            input_digest: digest,
            commit_sha: commit,
            changed_paths,
            advisories,
            replayed: false,
            rewritten: composed.rewritten,
            held_saves: held,
            pending,
        }))
    }

    /// Step 12: `note_stats` in `metrics.sqlite`, best effort within [`METRICS_DEADLINE`]: a
    /// write per written path, a move carries its counts to the new path, a removal drops the
    /// row. Callers count the call itself in `usage_stats`.
    fn count_writes(&self, entries: &[(String, Option<Entry>)], moves: &BTreeMap<String, String>) {
        let Ok(storage) = self.storage() else { return };
        let metrics = crate::metrics::Metrics::new(storage);
        let written: Vec<String> = entries
            .iter()
            .filter(|(_, e)| e.is_some())
            .map(|(p, _)| p.clone())
            .collect();
        let removed: Vec<String> = entries
            .iter()
            .filter(|(p, e)| e.is_none() && !moves.contains_key(p))
            .map(|(p, _)| p.clone())
            .collect();
        metrics.record_writes(&written, moves, &removed);
    }
}
