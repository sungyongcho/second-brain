//! The single-writer turn: the normative 12-step write sequence and crash recovery.
//!
//! Under `<git-common-dir>/second-brain-writer.lock`:
//!
//! 1. verify the SQLite floor and the Vault id of `state.sqlite` and `search.sqlite`;
//! 2. recover unless `refs/second-brain/settled == HEAD` ([`recover`]);
//! 3. replay a known `request_id` (same `input_digest`) or refuse `request_conflict`;
//! 4. refresh dirty paths, refuse `unreadable`, `manual_edit` (working tree or Git index differs
//!    from `HEAD`, even when the caller read the dirty bytes) and `stale`, and a path that cannot
//!    stand where it is named: under a file, over a folder, or where nothing can be published;
//! 5. compose inbound wikilink rewrites for moves and retirements (`link_unrewritable`);
//! 6. judge the change set against the corpus, baseline-aware, with the Plan Gate (`judged`);
//! 7. gate rule changes, written-log changes, evidence loss and deletions (`approval_required`);
//! 8. commit atomically (`commit-tree`, a comparison of its tree with the change set, then an
//!    expected-old-OID `update-ref`): from here on the caller always receives `committed`;
//! 9. align the person's Git index, publish by atomic exchange, keeping a concurrent save, and
//!    advance `refs/second-brain/published`; a commit that took the write out of `HEAD`
//!    meanwhile is reported;
//! 10. update `search.sqlite` (`indexed_commit = <new>`);
//! 11. settle `state.sqlite` in one transaction and advance `refs/second-brain/settled`;
//! 12. count the write in `metrics.sqlite`, best effort.
//!
//! A refusal from steps 3–7 opens a followup per named path for the session.
//!
//! Before step 8 the turn reads, bounded in time, the state of the checkout its writer works
//! in, when that checkout belongs to a repository a written owner's hub lists, and the commit
//! carries an `Acknowledged` trailer for it ([`crate::record`]). [`Core::record_skip`] is the
//! same turn without a change: steps 4 to 7 have nothing to judge, the commit holds its
//! parent's tree, and its trailers acknowledge one checkout with a reason.

pub mod publish;
pub mod recover;
pub mod request;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension};

use self::publish::{FileMode, Obstacle, Placed, Publisher, hold_undone, obstacle};
pub use self::publish::{HELD_DIR, held_saves};
pub use self::recover::RecoveryReport;
use self::recover::{Settling, align_index, settle};
pub use self::request::{
    Advisory, Approval, ApprovedVia, Change, CommittedReceipt, HeldSave, InvalidRequest, Outcome,
    Passage, Refusal, RefusalCode, Rewritten, TRAILER_KEYS, WriteRequest, acknowledgement_trailers,
    commit_trailers,
};
use self::request::{UNPUBLISHED_NEXT_STEP, replace_passages};
use crate::config::{Config, ConfigError};
use crate::documents::corpus::check_candidate_with_blanks;
use crate::documents::links;
use crate::documents::lint::PLAN_WORK;
use crate::documents::size::SizeNotice;
use crate::documents::text::blank_payload;
use crate::documents::{
    ApprovalKind, Code, Corpus, Document, Effect, JudgeRules, Problem, Reading, Role,
    link_occurrences, parse, place,
};
use crate::fs_exchange::{Support, probe};
use crate::git::{
    CORE_EMAIL, CoreCommit, Entry, GitError, PUBLISHED_REF, Repo, SETTLED_REF, check_git_version,
    format_message, trailers,
};
use crate::index::{self, IndexError, IndexReport, Snapshot, SnapshotError};
use crate::lock::{LockError, WRITER_WAIT, WriterLock};
use crate::record::{
    self, ACKNOWLEDGED, Acknowledgement, Authors, Caller, STATE_READ, Standing, TURN_BUDGET, marks,
    registry, standing,
};
use crate::session::{self, ProcSource, SessionIdentity};
use crate::sqlite::check_sqlite_floor;
use crate::storage::{Db, Storage, StorageError, vault_id, with_immediate_tx};
use crate::vault::{MAX_FILE_BYTES, Vault, VaultError, revision};
use crate::wording::thousands;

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
    /// Commit this path as a person, with whatever their Git index holds, right after step 8.
    pub person_commits: Option<String>,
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
    /// A scheduled run's attribution and inspected snapshot. This never grants approval.
    pub(crate) timer: Option<crate::audit::TimerBasis>,
    /// `<owner>/RULES.md` paths `project add` creates; each is exempt from `rule_change` only
    /// while it is new and holds exactly [`crate::scaffold::OWNER_RULES_TEMPLATE`].
    pub scaffold: BTreeSet<String>,
    /// The diff manifest the principal reviewed: an approved turn refuses `stale` unless the
    /// manifest it composes now is identical.
    pub reviewed: Option<crate::proposals::DiffManifest>,
    /// The working directory of the writing process. A write acknowledges the checkout this
    /// directory lies in, when it belongs to a repository a written owner's hub lists: a
    /// record says something of the work its writer stands in, and nothing of another's.
    pub workdir: Option<PathBuf>,
    /// Checkouts the writing command names itself, acknowledged like the one of `workdir`:
    /// `project add --repo` names the repositories it registers.
    pub named: Vec<PathBuf>,
    /// The session that writes, as the notes of a repository's commits know sessions. A write
    /// acknowledges the commits that session made in every work tree of a written owner's
    /// repositories, wherever the writer stands.
    pub caller: Caller,
    #[doc(hidden)]
    pub faults: Faults,
}

impl TurnContext {
    pub fn new(session: SessionIdentity) -> TurnContext {
        TurnContext {
            session,
            approval: None,
            timer: None,
            scaffold: BTreeSet::new(),
            reviewed: None,
            workdir: None,
            named: Vec::new(),
            caller: Caller::default(),
            faults: Faults::default(),
        }
    }

    /// The context of a process that writes from `workdir` for the session `caller`.
    pub fn from_workdir(
        session: SessionIdentity,
        workdir: Option<PathBuf>,
        caller: Caller,
    ) -> TurnContext {
        TurnContext {
            workdir,
            caller,
            ..TurnContext::new(session)
        }
    }
}

/// `record skip`: a reason acknowledges one checkout of a registered repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub request_id: String,
    /// Why the work needs no record: one line of 10 to 200 characters.
    pub reason: String,
    /// The owner whose hub lists the repository.
    pub owner: String,
    /// The repository as that hub lists it.
    pub repository: String,
    /// The root of the work tree to acknowledge: the listed path or a linked work tree of it.
    pub checkout: PathBuf,
}

/// What `record skip` did.
#[derive(Debug, Clone, PartialEq)]
pub enum SkipOutcome {
    Committed(CommittedReceipt),
    /// Nothing is unrecorded: no commit was made.
    Recorded(Standing),
    Refused(Refusal),
}

/// What a turn did: a write commits or is refused; a skip may also find nothing to acknowledge.
enum Turned {
    Outcome(Outcome),
    Recorded(Standing),
}

impl From<Outcome> for Turned {
    fn from(outcome: Outcome) -> Turned {
        Turned::Outcome(outcome)
    }
}

/// The composed change set: the caller's changes plus Core's inbound-link rewrites.
#[derive(Default)]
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

fn refused<T: From<Outcome>>(refusal: Refusal) -> T {
    Outcome::Refused(refusal).into()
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

    /// Opens `state.sqlite` and `search.sqlite` under the writer lock. A damaged `search.sqlite`
    /// is set aside and created anew: it is a cache, and the next refresh fills it.
    pub(crate) fn open_dbs(&self) -> Result<Result<(Connection, Connection), Refusal>, CoreError> {
        let storage = self.storage()?;
        let mut opened = Vec::new();
        for db in [Db::State, Db::Search] {
            let conn = match storage.open(db) {
                Err(e) if db == Db::Search && e.is_damaged() => {
                    storage.set_aside(db)?;
                    storage.open(db)
                }
                other => other,
            };
            match conn {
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

    /// Replaces the file of an open `search.sqlite` with an empty one.
    fn renew_index(&self, search: &mut Connection) -> Result<(), CoreError> {
        let storage = self.storage()?;
        // Closed before its file moves, or this connection would go on with the old file.
        *search = Connection::open_in_memory().map_err(StorageError::from)?;
        storage.set_aside(Db::Search)?;
        *search = storage.open(Db::Search)?;
        Ok(())
    }

    /// [`index::refresh`]; when the file turns out to be damaged, over a new one.
    pub(crate) fn refresh_index(
        &self,
        search: &mut Connection,
        snap: &Snapshot,
        also: &BTreeSet<String>,
    ) -> Result<Option<IndexReport>, CoreError> {
        match index::refresh(search, snap, &self.repo, also) {
            Err(IndexError::Storage(e)) if e.is_damaged() => {
                self.renew_index(search)?;
                Ok(index::refresh(search, snap, &self.repo, also)?)
            }
            done => Ok(done?),
        }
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

    /// Brings `search.sqlite` up to the working tree (`rebuild` = from scratch, in place, or in a
    /// new file when SQLite finds the old one damaged) under the writer lock. Recovery runs first;
    /// an earlier commit it cannot finish refuses `busy`, as it refuses a write: an index of a
    /// `HEAD` whose files are not on disk would call itself current.
    pub fn index(&self, rebuild: bool) -> Result<Result<Option<IndexReport>, Refusal>, CoreError> {
        let _lock = match self.lock(self.opts.lock_wait)? {
            Ok(lock) => lock,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let (mut state, mut search) = match self.open_dbs()? {
            Ok(dbs) => dbs,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if rebuild && !crate::storage::Storage::is_sound(&search) {
            self.renew_index(&mut search)?;
        }
        let recovered = recover::run(self, &mut state, &mut search, &Faults::default(), false)?;
        if !recovered.unfinished.is_empty() {
            return Ok(Err(Refusal::unfinished(&recovered)));
        }
        let snap = self.snapshot()?;
        if rebuild {
            return Ok(Ok(Some(index::rebuild(&mut search, &snap, &self.repo)?)));
        }
        Ok(Ok(self.refresh_index(
            &mut search,
            &snap,
            &BTreeSet::new(),
        )?))
    }

    /// Records a refusal's followups (and reaps) inside the turn, then returns it.
    pub(crate) fn refuse<T: From<Outcome>>(
        &self,
        state: &mut Connection,
        request: &WriteRequest,
        ctx: &TurnContext,
        refusal: Refusal,
    ) -> Result<T, CoreError> {
        // A failed scheduled write belongs to its audit run, not a person's followup queue.
        if ctx.timer.is_some() {
            return Ok(refused(refusal));
        }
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
            split_hints: Vec<crate::organize::SplitPlan>,
            #[serde(default)]
            information: Vec<SizeNotice>,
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
                specs.extend(before.iter().map(|e| e.oid.clone()));
            }
            specs.extend(after.iter().map(|e| e.oid.clone()));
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
        let acknowledged = trailers(&self.repo.message(commit)?)
            .iter()
            .filter(|(key, _)| key == ACKNOWLEDGED)
            .filter_map(|(_, value)| Acknowledgement::parse(value))
            .collect();
        Ok(CommittedReceipt {
            status: "committed",
            request_id: request.request_id.clone(),
            input_digest: digest.to_owned(),
            commit_sha: commit.to_owned(),
            changed_paths: changes.keys().cloned().collect(),
            revisions: changes
                .iter()
                .filter(|(path, (_, after))| named.contains(*path) && after.is_some())
                .map(|(path, (_, after))| (path.clone(), rev(after)))
                .collect(),
            advisories: stored.advisories,
            split_hints: stored.split_hints,
            information: stored.information,
            replayed: true,
            rewritten,
            held_saves: stored.held_saves,
            pending: Vec::new(),
            acknowledged,
        })
    }

    /// The hub of `owner` as the change set leaves it: its new text when the request writes
    /// it, nothing when the request removes it, else the document the snapshot read.
    fn hub_after(&self, snap: &Snapshot, composed: &Composed, owner: &str) -> Option<Document> {
        let hub = crate::documents::path::hub_of(owner);
        match composed.changes.iter().rev().find(|(path, _)| *path == hub) {
            Some((_, Some(bytes))) => match parse(&hub, bytes) {
                Ok(Reading::Document(doc)) => Some(doc),
                _ => None,
            },
            Some((_, None)) => None,
            None => snap.reading(&hub).and_then(Reading::document).cloned(),
        }
    }

    /// The repository states a write acknowledges, read before `deadline`: the checkout its
    /// writer works in and each checkout the command names, when the checkout belongs to a
    /// registered repository that the hub of a written owner lists once the change set is
    /// applied. A write made anywhere else acknowledges nothing: a record another session
    /// writes, or one about something else, says nothing of work its writer did not stand in.
    /// A checkout that fails or does not answer in time is left out and named in an advisory.
    fn acknowledged_by(
        &self,
        request: &WriteRequest,
        snap: &Snapshot,
        composed: &Composed,
        ctx: &TurnContext,
        state: &Connection,
        deadline: Instant,
    ) -> (Vec<Acknowledgement>, Vec<Advisory>) {
        let mut found: Vec<Acknowledgement> = Vec::new();
        let mut unread: Vec<Advisory> = Vec::new();
        if ctx.workdir.is_none() && ctx.named.is_empty() && ctx.caller == Caller::default() {
            return (found, unread);
        }
        let owners: BTreeSet<String> = request
            .paths()
            .iter()
            .filter_map(|path| place(path).ok().and_then(|p| p.owner_root))
            .collect();
        let claims: Vec<registry::Claim> = owners
            .iter()
            .filter_map(|owner| self.hub_after(snap, composed, owner))
            .flat_map(|hub| registry::claims_of_hub(&hub))
            .collect();
        for dir in ctx.workdir.iter().chain(&ctx.named) {
            let Some(located) = registry::locate(&claims, dir, self.vault.root()) else {
                continue;
            };
            let within = deadline.min(Instant::now() + STATE_READ);
            match record::probe::read_state(&self.opts.git_env, &located.checkout, within) {
                Ok(state) => {
                    let Some(commit) = state.head else { continue };
                    let acknowledged = Acknowledgement {
                        repository: located.claim.repository,
                        commit,
                        digest: state.digest,
                    };
                    if !found.contains(&acknowledged) {
                        found.push(acknowledged);
                    }
                }
                Err(e) => unread.push(Advisory {
                    code: "repository_unread".into(),
                    path: crate::documents::path::hub_of(&located.claim.owner),
                    detail: format!(
                        "{} was not read, so this write acknowledges nothing in it: {e}",
                        located.checkout.display()
                    ),
                }),
            }
        }
        for claim in registry::registered(&claims, self.vault.root()) {
            let more = self.own_commits(&claim.repository, &found, &ctx.caller, state, deadline);
            found.extend(more);
        }
        (found, unread)
    }

    /// The commits the writing session made in a repository, in any of its work trees, that
    /// nothing of its own acknowledges and `found` does not reach: the newest of each line of
    /// work. Best effort: what cannot be read in time is asked for at the end of the turn.
    fn own_commits(
        &self,
        repository: &str,
        found: &[Acknowledgement],
        caller: &Caller,
        state: &Connection,
        deadline: Instant,
    ) -> Vec<Acknowledgement> {
        let checkout = Path::new(repository);
        let authors = Authors::load(&self.opts.state_path, checkout);
        if !authors.known() || *caller == Caller::default() {
            return Vec::new();
        }
        let mut known = marks::cached_for(state, repository).unwrap_or_default();
        known.extend(found.iter().map(|a| record::Mark {
            repository: a.repository.clone(),
            commit: a.commit.clone(),
            digest: a.digest.clone(),
            vault_commit: String::new(),
            kind: record::Kind::Record,
            subject: String::new(),
            at: 0,
        }));
        let env = &self.opts.git_env;
        let tips = authors
            .owed(env, checkout, &known, caller, deadline)
            .and_then(|owed| Authors::tips(env, checkout, &owed, deadline));
        tips.unwrap_or_default()
            .into_iter()
            .map(|commit| Acknowledgement {
                repository: repository.to_owned(),
                commit,
                digest: record::Digest::Unknown,
            })
            .collect()
    }

    /// The state a reason acknowledges, or why it acknowledges none: the hub of the owner
    /// must still list the repository, and the checkout must hold unrecorded work.
    fn acknowledged_by_skip(
        &self,
        skip: &Skip,
        snap: &Snapshot,
        state: &Connection,
        caller: &Caller,
        deadline: Instant,
    ) -> Result<Result<Vec<Acknowledgement>, Turned>, CoreError> {
        let refusal = |code, detail: String, next_step: &str| {
            let mut refusal = Refusal::new(code, detail);
            refusal.next_step = next_step.to_owned();
            Ok(Err(Turned::Outcome(refused(refusal))))
        };
        let claims = self
            .hub_after(snap, &Composed::default(), &skip.owner)
            .map(|hub| registry::claims_of_hub(&hub))
            .unwrap_or_default();
        let claim = registry::registered(&claims, self.vault.root())
            .into_iter()
            .find(|c| registry::same_repository(&c.repository, &skip.repository));
        let belongs = claim.as_ref().is_some_and(|c| {
            let common = registry::common_dir(Path::new(&c.repository));
            common.is_some() && common == registry::common_dir(&skip.checkout)
        });
        let Some(claim) = claim.filter(|_| belongs) else {
            return refusal(
                RefusalCode::Stale,
                format!(
                    "the hub of {} does not list {} as a repository of a running project",
                    skip.owner, skip.repository
                ),
                "Run `second-brain index`, then the command again from the repository.",
            );
        };
        let within = deadline.min(Instant::now() + STATE_READ);
        let env = &self.opts.git_env;
        let read = match record::probe::read_state(env, &skip.checkout, within) {
            Ok(read) => read,
            Err(e) => {
                return refusal(
                    RefusalCode::Unreadable,
                    format!("{} was not read: {e}", skip.checkout.display()),
                    "Nothing was acknowledged; run the command again.",
                );
            }
        };
        let known = marks::cached_for(state, &claim.repository).map_err(StorageError::from)?;
        let Some(head) = read.head.clone() else {
            let stands = standing::judge(&read, &known, 0, Vec::new());
            return Ok(Err(Turned::Recorded(stands)));
        };
        // What the session itself owes, here or in another work tree, although another session's
        // acknowledgement may lie above it.
        let owed = self.own_commits(&claim.repository, &[], caller, state, deadline);
        let acknowledged: BTreeSet<String> = known.iter().map(|m| m.commit.clone()).collect();
        let authors = Authors::load(&self.opts.state_path, &skip.checkout);
        // When the commits cannot be listed in time the reason still stands: it is the way out.
        if let Ok((count, first)) = standing::unrecorded(
            env,
            &skip.checkout,
            &head,
            &acknowledged,
            &[],
            &authors,
            deadline,
        ) {
            let stands = standing::judge(&read, &known, count, first);
            if stands.recorded && owed.is_empty() {
                return Ok(Err(Turned::Recorded(stands)));
            }
        }
        let mut found = vec![Acknowledgement {
            repository: claim.repository.clone(),
            commit: head,
            digest: read.digest,
        }];
        if !owed.is_empty() {
            let more = self.own_commits(&claim.repository, &found, caller, state, deadline);
            found.extend(more);
        }
        Ok(Ok(found))
    }

    /// The request with each replaced passage as the whole text it leaves, so that every later step
    /// judges, gates and commits it like any other write. The revisions are already checked: the
    /// text at `HEAD` is the one the caller read.
    fn with_whole_texts(
        &self,
        request: &WriteRequest,
        snap: &Snapshot,
    ) -> Result<Result<WriteRequest, Refusal>, CoreError> {
        let mut whole = request.clone();
        let mut faults = Vec::new();
        for change in &mut whole.changes {
            let Change::Replace {
                path,
                revision,
                passages,
            } = change
            else {
                continue;
            };
            let bytes = self.repo.blob_at(&snap.head, path)?.unwrap_or_default();
            let done = match String::from_utf8(bytes) {
                Ok(text) => replace_passages(&text, passages),
                Err(_) => Err(vec!["the document is not UTF-8 text".to_owned()]),
            };
            match done {
                Ok(text) => {
                    *change = Change::Put {
                        path: std::mem::take(path),
                        revision: Some(std::mem::take(revision)),
                        text,
                    };
                }
                Err(found) => faults.push((path.clone(), found)),
            }
        }
        if faults.is_empty() {
            return Ok(Ok(whole));
        }
        let detail: Vec<String> = faults
            .iter()
            .map(|(path, found)| format!("{path}: {}", found.join("; ")))
            .collect();
        Ok(Err(Refusal::new(
            RefusalCode::PassageMismatch,
            detail.join("; "),
        )
        .paths(faults.into_iter().map(|(path, _)| path))))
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
                Change::Replace { .. } => unreachable!("a passage became its whole text"),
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

    /// Why a composed path cannot stand where it is named. A path under a file, or a document
    /// over a folder, would make Git's index drop what is there without a word; a name the file
    /// system cannot hold, or a folder Core may not change, would leave a commit whose file never
    /// reaches the disk. The writer mends the first three with another path, the owner the last.
    fn misplaced(
        &self,
        composed: &Composed,
        snap: &Snapshot,
    ) -> Result<Option<Refusal>, CoreError> {
        let written: BTreeSet<&str> = composed
            .changes
            .iter()
            .filter(|(_, data)| data.is_some())
            .map(|(path, _)| path.as_str())
            .collect();
        let is_file = |path: &str| {
            snap.head_tree.contains_key(path)
                || snap.survey.files.contains_key(path)
                || written.contains(path)
        };
        let is_folder = |path: &str| {
            let inside = format!("{path}/");
            snap.survey.directories.contains(path)
                || snap
                    .head_tree
                    .range(inside.clone()..)
                    .next()
                    .is_some_and(|(p, _)| p.starts_with(&inside))
        };
        let mut problems = Vec::new();
        let mut states = Vec::new();
        for (path, data) in &composed.changes {
            if data.is_some() {
                let above = path
                    .match_indices('/')
                    .map(|(at, _)| &path[..at])
                    .find(|folder| is_file(folder));
                let detail = match above {
                    Some(file) => Some(format!(
                        "{file} is a file, so no document can stand under it"
                    )),
                    None if is_folder(path) => {
                        Some("a folder has this name, so no document can take it".to_owned())
                    }
                    None => None,
                };
                if let Some(detail) = detail {
                    problems.push(Problem::new(Code::NotWritable, path, detail));
                    continue;
                }
            }
            match obstacle(self.repo.root(), self.vault.device(), path)? {
                Some(Obstacle::Name(detail)) => {
                    problems.push(Problem::new(Code::PathSyntax, path, detail));
                }
                Some(Obstacle::State(detail)) => states.push((path.clone(), detail)),
                None => {}
            }
        }
        if !problems.is_empty() {
            let mut refusal = Refusal::new(
                RefusalCode::Judged,
                "the change set names paths where no document can stand",
            )
            .paths(problems.iter().map(|p| p.path.clone()));
            refusal.problems = problems;
            return Ok(Some(refusal));
        }
        if states.is_empty() {
            return Ok(None);
        }
        let detail: Vec<&str> = states.iter().map(|(_, d)| d.as_str()).collect();
        let mut refusal = Refusal::new(RefusalCode::Unreadable, detail.join("; "));
        refusal.next_step = "Ask the principal to give Core back the right to change the folder \
                             the detail names, then send the same request again."
            .to_owned();
        Ok(Some(refusal.paths(states.into_iter().map(|(p, _)| p))))
    }

    /// The refusal of a write that reaches files which differ from Git. Mostly a person changed
    /// them, as `detail` says. Where Core could not publish its own commit, the file holds the
    /// text from before it, and committing that file would undo the commit.
    fn not_as_in_git(&self, paths: Vec<String>, detail: &str) -> Refusal {
        let waiting: Vec<HeldSave> = held_saves(&self.held_dir())
            .into_iter()
            .filter(|save| paths.iter().any(|path| save.explains(path)))
            .collect();
        if waiting.is_empty() {
            return Refusal::new(RefusalCode::ManualEdit, detail).paths(paths);
        }
        let detail: Vec<String> = waiting
            .iter()
            .map(|save| {
                format!(
                    "commit {} wrote {}, which is not in place yet: {}",
                    save.commit.get(..7).unwrap_or(&save.commit),
                    save.path,
                    save.detail
                )
            })
            .collect();
        let explained = paths
            .into_iter()
            .filter(|path| waiting.iter().any(|save| save.explains(path)));
        let mut refusal = Refusal::new(RefusalCode::Busy, detail.join("; ")).paths(explained);
        refusal.next_step = UNPUBLISHED_NEXT_STEP.to_owned();
        refusal
    }

    /// Steps 4–7 over a snapshot, without writing anything: unreadable targets, manual edits,
    /// stale revisions, inbound-link rewrites, the judge and the Plan Gate, and the approvals
    /// local governance gates on. Shared by the write turn and `propose`.
    pub(crate) fn evaluate_with(
        &self,
        request: &WriteRequest,
        snap: Snapshot,
        scaffold: &BTreeSet<String>,
        force_manual_review: bool,
    ) -> Result<Result<(Evaluated, Corpus), Refusal>, CoreError> {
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
            return Ok(Err(self.not_as_in_git(
                manual,
                "the person changed these paths and has not committed them",
            )));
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

        let request = &match self.with_whole_texts(request, &snap)? {
            Ok(request) => request,
            Err(refusal) => return Ok(Err(refusal)),
        };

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
            return Ok(Err(self.not_as_in_git(
                dirty_sources,
                "the rewrite of inbound links reaches paths the person changed and has not committed",
            )));
        }

        if let Some(refusal) = self.misplaced(&composed, &snap)? {
            return Ok(Err(refusal));
        }

        // No commit may hold a file the Vault reader refuses: the byte cap is hard, unlike the
        // configurable character measure, and applies to caller writes and automatic rewrites.
        let oversized: Vec<Problem> = composed
            .changes
            .iter()
            .filter_map(|(path, data)| {
                let bytes = data.as_ref()?;
                (bytes.len() as u64 > MAX_FILE_BYTES).then(|| {
                    Problem::new(
                        Code::SizeExceeded,
                        path,
                        format!(
                            "{} bytes, over {} bytes",
                            thousands(bytes.len()),
                            thousands(MAX_FILE_BYTES as usize)
                        ),
                    )
                    .quantity(bytes.len())
                })
            })
            .collect();
        if !oversized.is_empty() {
            let mut refusal = Refusal::new(
                RefusalCode::Judged,
                "the change set writes a document over the 1,048,576-byte file limit",
            )
            .paths(oversized.iter().map(|p| p.path.clone()));
            refusal.problems = oversized;
            return Ok(Err(refusal));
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
        // Step 6: the judge and the Plan Gate.
        let mut began = BTreeMap::new();
        for (path, _) in &composed.changes {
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
        let (verdict, after) = check_candidate_with_blanks(
            &composed.changes,
            &snap.corpus,
            &started,
            &composed.successors,
            &composed.moves,
            &blanked,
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
        if self.opts.gate_all_writes || force_manual_review {
            for path in &named {
                gated
                    .entry(path.clone())
                    .or_default()
                    .insert(ApprovalKind::ManualReview);
            }
        }
        let evaluated = Evaluated {
            snap,
            composed,
            verdict,
            gated,
        };
        Ok(Ok((evaluated, after)))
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
        match self.turn(request, ctx, None)? {
            Turned::Outcome(outcome) => Ok(outcome),
            Turned::Recorded(_) => unreachable!("only a skip finds nothing to acknowledge"),
        }
    }

    /// Acknowledges one checkout of a registered repository with a reason: a Core commit that
    /// changes no file and carries the reason, `Record-Skip` and the `Acknowledged` trailer.
    /// It is a write turn like any other (the writer lock, recovery, the request ledger),
    /// refuses `stale` when the owner's hub does not list the repository, and commits nothing
    /// when the checkout holds no unrecorded work.
    pub fn record_skip(&self, skip: &Skip, ctx: &TurnContext) -> Result<SkipOutcome, CoreError> {
        record::check_reason(&skip.reason).map_err(InvalidRequest)?;
        let request = WriteRequest {
            request_id: skip.request_id.clone(),
            reason: skip.reason.clone(),
            observed: None,
            sources: Vec::new(),
            changes: Vec::new(),
        };
        request.validate_head()?;
        let _lock = match self.lock(self.opts.lock_wait)? {
            Ok(lock) => lock,
            Err(refusal) => return Ok(SkipOutcome::Refused(refusal)),
        };
        Ok(match self.turn(&request, ctx, Some(skip))? {
            Turned::Outcome(Outcome::Committed(receipt)) => SkipOutcome::Committed(receipt),
            Turned::Outcome(Outcome::Refused(refusal)) => SkipOutcome::Refused(refusal),
            Turned::Recorded(stands) => SkipOutcome::Recorded(stands),
        })
    }

    /// The turn: a write of `request`'s changes, or, with `skip`, a reason that changes none.
    fn turn(
        &self,
        request: &WriteRequest,
        ctx: &TurnContext,
        skip: Option<&Skip>,
    ) -> Result<Turned, CoreError> {
        match skip {
            None => request.validate()?,
            Some(_) => request.validate_head()?,
        }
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
            return Ok(refused(Refusal::unfinished(&recovered)));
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
                return Ok(refused(Refusal::unfinished(&reconciled)));
            }
            row = ledger_row(&state, &request.request_id)?;
        }
        if let Some((stored, commit)) = row {
            if stored == digest {
                return Ok(
                    Outcome::Committed(self.replayed(&state, request, &digest, &commit)?).into(),
                );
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

        // Steps 4–7: refresh, then evaluate. A reason changes nothing: there is nothing to
        // judge and nothing to gate.
        let snap = self.snapshot()?;
        self.refresh_index(&mut search, &snap, &BTreeSet::new())?;
        let ev = match skip {
            None => match self.evaluate_with(
                request,
                snap,
                &ctx.scaffold,
                ctx.reviewed.as_ref().is_some_and(|r| r.manual_review),
            )? {
                Ok((ev, after)) => {
                    if let Some(timer) = &ctx.timer {
                        let submission = crate::audit::TimerSubmission {
                            staged: &[],
                            policy: timer.policy,
                        };
                        if let Some(refusal) = crate::audit::timer_refusal(
                            self, &state, request, &ev, &after, submission,
                        )? {
                            return Ok(refused(refusal));
                        }
                    }
                    ev
                }
                Err(refusal) => return self.refuse(&mut state, request, ctx, refusal),
            },
            Some(_) => Evaluated {
                snap,
                composed: Composed::default(),
                verdict: crate::documents::Verdict::default(),
                gated: BTreeMap::new(),
            },
        };
        if let Some(reviewed) = &ctx.reviewed
            && let Some(refusal) = crate::proposals::drifted(self, request, &ev, reviewed)?
        {
            return self.refuse(&mut state, request, ctx, refusal);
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

        // Before the point of no return: the filesystem must swap atomically. A reason
        // publishes no file, so it needs no exchange.
        let support = if skip.is_some() {
            Support::Exchange
        } else if ctx.faults.unsupported_filesystem {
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

        // The repository states this commit acknowledges, read within a bound.
        let budget = Instant::now() + TURN_BUDGET;
        let (acknowledged, unread) = match skip {
            None => self.acknowledged_by(request, &snap, &composed, ctx, &state, budget),
            Some(skip) => {
                match self.acknowledged_by_skip(skip, &snap, &state, &ctx.caller, budget)? {
                    Ok(acknowledged) => (acknowledged, Vec::new()),
                    Err(turned) => return Ok(turned),
                }
            }
        };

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
        let mut trailers = commit_trailers(
            request,
            &digest,
            &ctx.session.session,
            ctx.approval.as_ref(),
            ctx.timer
                .as_ref()
                .map(|timer| timer.run_id.as_str())
                .or_else(|| ctx.reviewed.as_ref()?.audit_run_id.as_deref()),
        );
        trailers.extend(acknowledgement_trailers(
            skip.map(|s| s.owner.as_str()),
            &acknowledged,
        ));
        let message = format_message(&request.reason, &trailers);
        let commit = self
            .repo
            .commit_tree(&snap.head, &entries, &message, &self.held_dir())?;
        // No branch names the commit yet: one that changes a path the change set does not name
        // is left behind.
        let unnamed = self
            .repo
            .unnamed_changes(&commit, &snap.head_tree, &entries)?;
        if !unnamed.is_empty() {
            let refusal = Refusal::new(
                RefusalCode::Judged,
                format!(
                    "the commit would not hold exactly this change set, so nothing was written; \
                     it differs at {}",
                    unnamed.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
            )
            .paths(unnamed);
            return self.refuse(&mut state, request, ctx, refusal);
        }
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
        if let Some(path) = &ctx.faults.person_commits {
            self.repo.run(&["add", "--", path])?;
            self.repo
                .run(&["commit", "-q", "-m", "a person's commit"])?;
        }

        // From here the write has landed: failures only leave work for recovery.
        let mut pending: Vec<String> = Vec::new();
        let mut held = Vec::new();

        // Step 9: the person's Git index first, so that a commit of theirs in this window takes
        // the new entries from it and not the ones this commit replaced.
        let mut written: BTreeMap<String, Vec<Option<Entry>>> = BTreeMap::new();
        for (path, entry) in &entries {
            written
                .entry(path.clone())
                .or_default()
                .extend([snap.head_tree.get(path).cloned(), entry.clone()]);
        }
        let aligned = align_index(&self.repo, &commit, &written);

        // Publication.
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
            let mode = FileMode {
                executable: composed.modes.get(path).is_some_and(|m| m == "100755"),
                like: targets.get(path.as_str()).copied(),
            };
            match publisher.place(path, before.as_deref(), after.as_deref(), mode) {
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
            match self.replaced_meanwhile(&branch, &commit, &entries) {
                Ok(saves) => held.extend(saves),
                Err(e) => pending.push(format!("a check of HEAD after publication: {e}")),
            }
        }
        if let Err(e) = aligned {
            pending.push(format!("the Git index of the Vault: {e}"));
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
                .and_then(|after| self.refresh_index(&mut search, &after, &changed));
            if let Err(e) = synced {
                pending.push(format!("search index: {e}"));
            }
        }
        if ctx.faults.crash_after == Some(10) {
            return Err(CoreError::InjectedCrash(10));
        }

        let mut advisories = Vec::new();
        let limits = self.opts.rules.size_limits();
        for size in &verdict.size.advisories {
            advisories.push(Advisory {
                code: "doc_soft_limit".into(),
                path: size.path.clone(),
                detail: format!("{} {}", size.advisory_measurement(limits), size.detail),
            });
        }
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
        advisories.extend(held.iter().map(HeldSave::advisory));
        advisories.extend(unread);
        // Step 11: state.sqlite settlement.
        if pending.is_empty() && ctx.faults.fail_settlement {
            pending.push("settlement: injected failure".to_owned());
        }
        // The cached acknowledgements carry the commit's own time, as recovery reads it.
        let mut time = 0;
        if pending.is_empty() && !acknowledged.is_empty() {
            match self.repo.commit_time(&commit) {
                Ok(at) => time = at,
                Err(e) => pending.push(format!("settlement: {e}")),
            }
        }
        if pending.is_empty() {
            let core_commit = CoreCommit {
                commit: commit.clone(),
                parent: Some(snap.head.clone()),
                time,
                trailers: trailers.clone(),
            };
            let settling = [Settling {
                commit: core_commit,
                paths: named.clone(),
                receipt: Some(
                    serde_json::json!({"advisories": advisories, "information": verdict.size.information, "held_saves": held}).to_string(),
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

        // Whose acknowledgement it was, for the stop gate: best effort, as the trailer stands.
        if ctx.caller != Caller::default() {
            for a in &acknowledged {
                let _ = record::author::note_acknowledged(
                    &self.opts.state_path,
                    Path::new(&a.repository),
                    &commit,
                    std::slice::from_ref(&a.commit),
                    &ctx.caller,
                );
            }
        }

        // Step 12: metrics, best effort.
        let changed_paths: Vec<String> = entries
            .iter()
            .map(|(p, _)| p.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.count_writes(&entries, &composed.moves);
        let named: BTreeSet<String> = request.paths().into_iter().collect();
        let revisions = composed
            .changes
            .iter()
            .filter(|(path, _)| named.contains(path))
            .filter_map(|(path, data)| Some((path.clone(), revision(data.as_ref()?))))
            .collect();

        Ok(Turned::Outcome(Outcome::Committed(CommittedReceipt {
            status: "committed",
            request_id: request.request_id.clone(),
            input_digest: digest,
            commit_sha: commit,
            changed_paths,
            revisions,
            advisories,
            split_hints: Vec::new(),
            information: verdict.size.information,
            replayed: false,
            rewritten: composed.rewritten,
            held_saves: held,
            pending,
            acknowledged,
        })))
    }

    /// The written paths another commit took out of `HEAD` while the turn published them: a
    /// person's commit from the files as they stood before. The disk holds the write, so the
    /// document reads as uncommitted until someone commits it.
    fn replaced_meanwhile(
        &self,
        branch: &str,
        commit: &str,
        entries: &[(String, Option<Entry>)],
    ) -> Result<Vec<HeldSave>, CoreError> {
        let head = self.repo.head()?;
        if head == commit || self.repo.current_branch()? != branch {
            return Ok(Vec::new());
        }
        let tree = self.repo.tree(&head)?;
        let mut saves = Vec::new();
        for (path, entry) in entries {
            if tree.get(path) == entry.as_ref() {
                continue;
            }
            let by = recover::changed_by(&self.repo, &head, path)?;
            let bytes = match entry {
                Some(e) => Some(self.repo.blob(&e.oid)?),
                None => None,
            };
            saves.push(hold_undone(
                &self.held_dir(),
                commit,
                path,
                bytes.as_deref(),
                &format!(
                    "{by} was made while Core published this write and replaced it in Git's \
                     HEAD; the work tree holds the write, uncommitted"
                ),
            )?);
        }
        Ok(saves)
    }

    /// Step 12: `note_stats` in `metrics.sqlite`, best effort within [`METRICS_DEADLINE`]: a
    /// write per written path, a move carries its counts to the new path, a removal drops the
    /// row. Callers count the call itself in `calls`.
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
