//! Proposals: the reviewed path for gated writes.
//!
//! - [`propose`] judges a change set exactly as a write turn would (judge, Plan Gate,
//!   `manual_edit`, current revisions, inbound-link rewrites), refuses `approval_not_needed`
//!   when local governance gates nothing, and otherwise persists a versioned [`DiffManifest`]
//!   in `state.sqlite.proposals`: every explicit change with its before and after text, every
//!   inbound wikilink rewrite Core computed, every affected path and the approval kinds of each.
//!   It holds the writer lock, so a proposal and a write share one request-id namespace, and
//!   writes only `state.sqlite`, in short `BEGIN IMMEDIATE` transactions.
//! - [`approve_proposal`] takes `<git-common-dir>/second-brain-writer.lock`, claims the pending
//!   row, recomputes the manifest from the live Vault and runs the normal atomic turn with the
//!   `Approved` and `Proposal-Id` trailers; any drift from the reviewed manifest refuses
//!   `stale`. The turn's settlement marks the proposal `committed` in the same `state.sqlite`
//!   transaction as the ledger row and the followups. A transient refusal (`busy`, an
//!   uncommitted manual edit, the filesystem or the state directory) leaves it `pending`; any
//!   other refusal settles it as `refused`.
//! - [`reject_proposal`] (owner) and [`withdraw_proposal`] (proposer) settle a pending row as
//!   `withdrawn` with a one-line reason and close its followups. A row an approval has claimed
//!   cannot be withdrawn while that approval holds the writer lock.
//! - [`check_human_presence`] guards CLI approval and rejection. The viewer checks the same
//!   agent markers and requires a terminal unless the owner enables terminal-free launch.

pub mod diff;

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::documents::ApprovalKind;
use crate::git::SETTLED_REF;
use crate::lock::WriterLock;
use crate::session::{self, SessionIdentity};
use crate::storage::{Db, StorageError, with_immediate_tx};
use crate::turn::{
    Approval, ApprovedVia, Change, Core, CoreError, Evaluated, InvalidRequest, Outcome, Refusal,
    RefusalCode, Rewritten, TurnContext, WriteRequest,
};
use crate::vault::revision;

pub use self::diff::{DiffLine, Tag, escape_controls};

/// The version of the manifest layout.
pub const MANIFEST_VERSION: u32 = 1;

/// How many leading characters of a proposal id the approval prompt accepts.
pub const SHORT_ID_CHARS: usize = 12;

/// The longest withdrawal or rejection reason.
pub const MAX_DECISION_REASON_CHARS: usize = 500;

/// The next step of an approval refused because the Vault moved since the review.
pub const STALE_NEXT_STEP: &str = "The Vault changed after the proposal was reviewed; read the \
named paths again, build the change set on their current revisions and send a fresh propose.";

/// The next step of `propose` when nothing is gated.
pub const NOT_NEEDED_NEXT_STEP: &str = "Use write directly.";

/// Environment variables that mark a coding agent's process: the names the clients set in the
/// shell of their command tool, read from inside each of them (`tests/agent_markers.rs` in the
/// `second-brain` crate holds what was found, with the versions).
///
/// - `AI_AGENT`: Claude Code and Devin, and any client that follows the same convention.
/// - `CLAUDECODE`, `CLAUDE_CODE_SESSION_ID`: Claude Code.
/// - `CODEX_THREAD_ID`, `CODEX_CI`: Codex.
/// - `ANTIGRAVITY_AGENT`, `ANTIGRAVITY_CONVERSATION_ID`: Antigravity, whose command tool runs in
///   a terminal, so that nothing else tells it from the owner.
/// - `CURSOR_AGENT`: Cursor.
/// - `T3CODE_THREAD_ID`: every agent T3 Code starts. Its own terminals can carry it too, and there
///   it marks nobody ([`session::in_t3_terminal`]).
/// - `CI` and `SECOND_BRAIN_AUDIT`: a build job and an audit's provider.
pub const AGENT_MARKERS: [&str; 11] = [
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
    "CODEX_CI",
    "ANTIGRAVITY_AGENT",
    "ANTIGRAVITY_CONVERSATION_ID",
    "CURSOR_AGENT",
    session::T3_THREAD,
    "CI",
    "SECOND_BRAIN_AUDIT",
];

/// The next step a successful `propose` returns.
pub fn proposed_next_step(id: &str) -> String {
    format!(
        "Ask the human owner to review `second-brain proposals show {id}` and approve in an \
         interactive terminal or `second-brain ui`."
    )
}

/// The leading characters of a proposal id the approval prompt accepts.
pub fn short_id(id: &str) -> String {
    id.chars().take(SHORT_ID_CHARS).collect()
}

/// Whether the operator typed the proposal's short id or its full id.
pub fn confirmation_matches(typed: &str, id: &str) -> bool {
    let typed = typed.trim();
    !typed.is_empty() && (typed == id || typed == short_id(id))
}

/// The first coding-agent marker set in the environment.
pub fn agent_marker(env: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    let person = session::in_t3_terminal(env);
    AGENT_MARKERS.into_iter().find(|name| {
        if person && *name == session::T3_THREAD {
            return false;
        }
        env(name).is_some_and(|v| {
            let v = v.trim();
            !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
        })
    })
}

/// Refuse approval commands launched from a marked coding-agent environment.
pub fn check_agent_marker(env: &dyn Fn(&str) -> Option<String>) -> Result<(), Box<Refusal>> {
    if let Some(marker) = agent_marker(env) {
        return Err(Box::new(Refusal::new(
            RefusalCode::HumanPresenceRequired,
            format!("the coding-agent environment marker {marker} is set"),
        )));
    }
    Ok(())
}

/// The human-presence guard: refuses `human_presence_required` unless both standard input and
/// standard output are terminals and no coding-agent marker is set. Same-UID processes share
/// OS permissions; this stops accidental or helpful self-approval, not a hostile process.
pub fn check_human_presence(
    env: &dyn Fn(&str) -> Option<String>,
    stdin_tty: bool,
    stdout_tty: bool,
) -> Result<(), Box<Refusal>> {
    check_agent_marker(env)?;
    require_terminal(stdin_tty && stdout_tty)
}

/// Require a terminal on both standard streams.
pub fn require_terminal(terminal: bool) -> Result<(), Box<Refusal>> {
    if !terminal {
        return Err(Box::new(Refusal::new(
            RefusalCode::HumanPresenceRequired,
            "standard input and standard output must both be an interactive terminal",
        )));
    }
    Ok(())
}

/// Checks a withdrawal or rejection reason: one non-empty line of at most 500 characters.
pub fn check_decision_reason(reason: &str) -> Result<(), InvalidRequest> {
    let chars = reason.trim().chars().count();
    if chars == 0 || reason.chars().count() > MAX_DECISION_REASON_CHARS {
        return Err(InvalidRequest(
            "reason must hold 1 to 500 characters".to_owned(),
        ));
    }
    if reason.chars().any(char::is_control) {
        return Err(InvalidRequest(
            "reason must be one line without control characters".to_owned(),
        ));
    }
    Ok(())
}

/// One change the caller asked for, as the owner reviews it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplicitChange {
    /// `put`, `move` or `delete`.
    pub kind: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    /// The revision and text at `path` now (`None` for a new file).
    pub before_revision: Option<String>,
    pub before_text: Option<String>,
    /// The revision and text written (at `to` for a move; `None` for a deletion).
    pub after_revision: Option<String>,
    pub after_text: Option<String>,
    /// A put that blanks a non-empty file, governed as a deletion.
    #[serde(default)]
    pub blanked: bool,
}

/// One inbound wikilink rewrite Core computed for a move or a retirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundRewrite {
    pub source: String,
    pub before_revision: String,
    pub after_revision: String,
    pub before_text: String,
    pub after_text: String,
}

/// The complete diff the owner reviews and approves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffManifest {
    pub version: u32,
    pub request_id: String,
    pub input_digest: String,
    pub reason: String,
    #[serde(default)]
    pub observed: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    pub changes: Vec<ExplicitChange>,
    pub rewrites: Vec<InboundRewrite>,
    /// Every path the approved turn writes or removes, sorted.
    pub paths: Vec<String>,
    /// Each gated path's approval kinds.
    pub approvals: BTreeMap<String, Vec<String>>,
    /// For `project delete --purge`: the owner folder and every member path reviewed. The
    /// approval re-enumerates the folder under the writer lock and refuses `stale` when it
    /// changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge: Option<PurgeScope>,
    /// Whether the proposal was explicitly routed through human review even when local
    /// governance would otherwise commit the change directly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual_review: bool,
    /// The audit run that submitted the proposal, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_run_id: Option<String>,
}

/// The owner folder a purge removes and the members it held when it was proposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeScope {
    pub owner: String,
    pub members: Vec<String>,
}

/// Every entry under `owner/` in a snapshot: readable files, refused entries and unexpected
/// hidden ones (Core staging files excluded), sorted.
pub fn purge_members(snap: &crate::index::Snapshot, owner: &str) -> Vec<String> {
    let prefix = format!("{owner}/");
    let mut out: BTreeSet<String> = snap
        .survey
        .files
        .keys()
        .chain(snap.survey.skipped.keys())
        .chain(snap.survey.hidden.iter())
        .filter(|p| p.starts_with(&prefix))
        .cloned()
        .collect();
    for temp in &snap.survey.temps {
        out.remove(temp);
    }
    out.into_iter().collect()
}

/// One file of a rendered manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    /// `put`, `move`, `delete` or `rewrite` (an inbound-link rewrite).
    pub kind: String,
    pub path: String,
    pub title: String,
    pub kinds: Vec<String>,
    pub lines: Vec<DiffLine>,
}

impl DiffManifest {
    /// The approvals as kinds.
    pub fn approval_kinds(&self) -> BTreeMap<String, BTreeSet<ApprovalKind>> {
        self.approvals
            .iter()
            .map(|(p, k)| {
                (
                    p.clone(),
                    k.iter().filter_map(|k| ApprovalKind::parse(k)).collect(),
                )
            })
            .collect()
    }

    /// The inbound rewrites as the turn reports them.
    pub fn rewritten(&self) -> Vec<Rewritten> {
        self.rewrites
            .iter()
            .map(|r| Rewritten {
                path: r.source.clone(),
                before: r.before_revision.clone(),
                after: r.after_revision.clone(),
            })
            .collect()
    }

    /// The paths whose part of the manifest differs from `other`'s.
    pub fn drift(&self, other: &DiffManifest) -> Vec<String> {
        let mut out = BTreeSet::new();
        let changes = |m: &DiffManifest| -> BTreeMap<String, ExplicitChange> {
            m.changes
                .iter()
                .map(|c| (c.path.clone(), c.clone()))
                .collect()
        };
        let rewrites = |m: &DiffManifest| -> BTreeMap<String, InboundRewrite> {
            m.rewrites
                .iter()
                .map(|r| (r.source.clone(), r.clone()))
                .collect()
        };
        let (a, b) = (changes(self), changes(other));
        for path in a.keys().chain(b.keys()) {
            if a.get(path) != b.get(path) {
                out.insert(path.clone());
            }
        }
        let (a, b) = (rewrites(self), rewrites(other));
        for path in a.keys().chain(b.keys()) {
            if a.get(path) != b.get(path) {
                out.insert(path.clone());
            }
        }
        for path in self.approvals.keys().chain(other.approvals.keys()) {
            if self.approvals.get(path) != other.approvals.get(path) {
                out.insert(path.clone());
            }
        }
        out.into_iter().collect()
    }

    /// The manifest as unified diffs: every explicit change, then every inbound rewrite.
    pub fn files(&self) -> Vec<FileDiff> {
        let kinds = |path: &str| self.approvals.get(path).cloned().unwrap_or_default();
        let mut out = Vec::new();
        for c in &self.changes {
            let (title, new_name) = match c.kind.as_str() {
                "move" => {
                    let to = c.to.clone().unwrap_or_default();
                    (format!("move {} -> {to}", c.path), to)
                }
                "delete" => match &c.successor {
                    Some(s) => (format!("retire {} (successor {s})", c.path), c.path.clone()),
                    None => (format!("delete {}", c.path), c.path.clone()),
                },
                _ if c.blanked => (format!("blank {}", c.path), c.path.clone()),
                _ if c.before_text.is_none() => (format!("create {}", c.path), c.path.clone()),
                _ => (format!("update {}", c.path), c.path.clone()),
            };
            let mut all_kinds = kinds(&c.path);
            if let Some(to) = &c.to {
                all_kinds.extend(kinds(to));
            }
            out.push(FileDiff {
                kind: c.kind.clone(),
                path: c.path.clone(),
                title,
                kinds: all_kinds,
                lines: diff::unified(
                    c.before_text.as_deref(),
                    c.after_text.as_deref(),
                    &c.path,
                    &new_name,
                ),
            });
        }
        for r in &self.rewrites {
            out.push(FileDiff {
                kind: "rewrite".to_owned(),
                path: r.source.clone(),
                title: format!("inbound link rewrite {}", r.source),
                kinds: kinds(&r.source),
                lines: diff::unified(
                    Some(&r.before_text),
                    Some(&r.after_text),
                    &r.source,
                    &r.source,
                ),
            });
        }
        out
    }

    /// The manifest as one unified diff, with ANSI colors when `color`.
    pub fn render(&self, color: bool) -> String {
        let mut out = String::new();
        for file in self.files() {
            let kinds = if file.kinds.is_empty() {
                String::new()
            } else {
                format!(" [{}]", file.kinds.join(", "))
            };
            out.push_str(&format!(
                "# {}{}\n",
                escape_controls(&file.title),
                escape_controls(&kinds)
            ));
            for line in &file.lines {
                let text = line.unified();
                let paint = match line.tag {
                    Tag::Header => "\x1b[1m",
                    Tag::Hunk => "\x1b[36m",
                    Tag::Removed => "\x1b[31m",
                    Tag::Added => "\x1b[32m",
                    Tag::Context => "",
                    Tag::NoNewline => "\x1b[36m",
                };
                if color && !paint.is_empty() {
                    out.push_str(&format!("{paint}{text}\x1b[0m\n"));
                } else {
                    out.push_str(&text);
                    out.push('\n');
                }
            }
            out.push('\n');
        }
        out
    }
}

fn kinds_json(map: &BTreeMap<String, BTreeSet<ApprovalKind>>) -> BTreeMap<String, Vec<String>> {
    map.iter()
        .map(|(p, k)| (p.clone(), k.iter().map(|k| k.as_str().to_owned()).collect()))
        .collect()
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The manifest of an evaluated change set: what the approved turn will write.
pub(crate) fn manifest_of(
    core: &Core,
    request: &WriteRequest,
    ev: &Evaluated,
) -> Result<DiffManifest, CoreError> {
    let head = &ev.snap.head;
    let mut wanted: Vec<String> = Vec::new();
    for change in &request.changes {
        wanted.push(change.path().to_owned());
    }
    for r in &ev.composed.rewritten {
        wanted.push(r.path.clone());
    }
    wanted.sort();
    wanted.dedup();
    let specs: Vec<String> = wanted.iter().map(|p| format!("{head}:{p}")).collect();
    let before: BTreeMap<String, Vec<u8>> = wanted
        .iter()
        .cloned()
        .zip(core.repo().cat_objects(&specs)?)
        .filter_map(|(p, b)| b.map(|b| (p, b)))
        .collect();
    let after: BTreeMap<&str, Option<&Vec<u8>>> = ev
        .composed
        .changes
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_ref()))
        .collect();
    let before_of = |path: &str| before.get(path);
    let after_of = |path: &str| after.get(path).copied().flatten();
    let mut changes = Vec::new();
    for change in &request.changes {
        let path = change.path();
        let held = before_of(path);
        let entry = match change {
            Change::Put { .. } | Change::Replace { .. } => {
                let written = after_of(path);
                ExplicitChange {
                    kind: "put".into(),
                    path: path.to_owned(),
                    to: None,
                    successor: None,
                    before_revision: held.map(|b| revision(b)),
                    before_text: held.map(|b| lossy(b)),
                    after_revision: written.map(|b| revision(b)),
                    after_text: written.map(|b| lossy(b)),
                    blanked: written
                        .is_some_and(|b| crate::documents::text::blank_payload(&lossy(b)))
                        && held.is_some_and(|b| !lossy(b).trim().is_empty()),
                }
            }
            Change::Move { to, .. } => {
                let written = after_of(to);
                ExplicitChange {
                    kind: "move".into(),
                    path: path.to_owned(),
                    to: Some(to.clone()),
                    successor: None,
                    before_revision: held.map(|b| revision(b)),
                    before_text: held.map(|b| lossy(b)),
                    after_revision: written.map(|b| revision(b)),
                    after_text: written.map(|b| lossy(b)),
                    blanked: false,
                }
            }
            Change::Delete { successor, .. } => ExplicitChange {
                kind: "delete".into(),
                path: path.to_owned(),
                to: None,
                successor: successor.clone(),
                before_revision: held.map(|b| revision(b)),
                before_text: held.map(|b| lossy(b)),
                after_revision: None,
                after_text: None,
                blanked: false,
            },
        };
        changes.push(entry);
    }
    let mut rewrites: Vec<InboundRewrite> = ev
        .composed
        .rewritten
        .iter()
        .map(|r| InboundRewrite {
            source: r.path.clone(),
            before_revision: r.before.clone(),
            after_revision: r.after.clone(),
            before_text: before_of(&r.path).map(|b| lossy(b)).unwrap_or_default(),
            after_text: after_of(&r.path).map(|b| lossy(b)).unwrap_or_default(),
        })
        .collect();
    rewrites.sort_by(|a, b| a.source.cmp(&b.source));
    let mut paths: Vec<String> = ev.composed.changes.iter().map(|(p, _)| p.clone()).collect();
    paths.sort();
    paths.dedup();
    Ok(DiffManifest {
        version: MANIFEST_VERSION,
        request_id: request.request_id.clone(),
        input_digest: request.input_digest(),
        reason: request.reason.clone(),
        observed: request.observed.clone(),
        sources: request.sources.clone(),
        changes,
        rewrites,
        paths,
        approvals: kinds_json(&ev.gated),
        purge: None,
        manual_review: false,
        audit_run_id: None,
    })
}

/// Why a change set as it composes now is not the one the owner reviewed: another diff, another
/// rewrite of an inbound link, or, for a purge, another set of files under its owner folder. A
/// purge re-enumerates the folder, so that a file added since the review (a new note, a finished
/// slice) is never left behind or deleted unseen.
pub(crate) fn drifted(
    core: &Core,
    request: &WriteRequest,
    ev: &crate::turn::Evaluated,
    reviewed: &DiffManifest,
) -> Result<Option<Refusal>, CoreError> {
    let stale = |detail: String, paths: Vec<String>| {
        let mut refusal = Refusal::new(RefusalCode::Stale, detail).paths(paths);
        refusal.next_step = STALE_NEXT_STEP.to_owned();
        Ok(Some(refusal))
    };
    let mut now = manifest_of(core, request, ev)?;
    now.purge = reviewed.purge.clone();
    now.manual_review = reviewed.manual_review;
    now.audit_run_id = reviewed.audit_run_id.clone();
    if &now != reviewed {
        return stale(
            "the diff Core composes now differs from the reviewed diff manifest".to_owned(),
            now.drift(reviewed),
        );
    }
    if let Some(scope) = &reviewed.purge {
        let members = purge_members(&ev.snap, &scope.owner);
        if members != scope.members {
            let drift: BTreeSet<&String> = members
                .iter()
                .chain(scope.members.iter())
                .filter(|p| !(members.contains(p) && scope.members.contains(p)))
                .collect();
            return stale(
                format!(
                    "the files under {} changed since the purge was reviewed",
                    scope.owner
                ),
                drift.into_iter().cloned().collect(),
            );
        }
    }
    Ok(None)
}

/// What the approval of a pending proposal would refuse as the Vault stands, so that its owner
/// learns it before the review and not after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outdated {
    /// The refusal code: `stale` ends the proposal, `manual_edit` leaves it pending.
    pub code: String,
    pub detail: String,
    /// The paths that moved since the review.
    pub paths: Vec<String>,
}

impl Outdated {
    /// The notice above the decision: what would happen, which paths moved, what to do.
    pub fn notice(&self) -> String {
        let waits = RefusalCode::ALL
            .into_iter()
            .any(|c| c.as_str() == self.code && transient(c));
        format!(
            "{} {}: {}.{} {}",
            if waits {
                "This proposal cannot be applied yet."
            } else {
                "This proposal can no longer be applied."
            },
            "Approving it now would answer",
            escape_controls(&format!("{}, {}", self.code, self.detail)),
            if self.paths.is_empty() {
                String::new()
            } else {
                format!(" Moved: {}.", escape_controls(&self.paths.join(", ")))
            },
            match (waits, self.code == RefusalCode::ManualEdit.as_str()) {
                (true, true) => "Commit or discard the edit first; the proposal stays pending.",
                // An earlier write is not in place yet, and committing its file would undo it.
                (true, false) => {
                    "Remove the cause and run `second-brain recover` first; the proposal stays \
                     pending."
                }
                _ => "Reject it, and ask for a new proposal if the change is still wanted.",
            }
        )
    }
}

/// Fills [`Proposal::outdated`] of every pending proposal of `list` from one snapshot. Nothing is
/// written, and no lock is taken: an approval judges again.
pub fn mark_outdated(core: &Core, list: &mut [Proposal]) -> Result<(), CoreError> {
    if !list.iter().any(|p| p.state == "pending") {
        return Ok(());
    }
    let state = core.storage()?.open(Db::State)?;
    let snap = core.snapshot()?;
    for p in list.iter_mut().filter(|p| p.state == "pending") {
        let stored: Option<(Option<String>, String)> = state
            .query_row(
                "SELECT change_set, diff_manifest FROM proposals \
                 WHERE request_id = ?1 AND state = 'pending'",
                [&p.request_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(StorageError::from)?;
        let Some((Some(change_set), manifest)) = stored else {
            continue;
        };
        let (Ok(request), Ok(reviewed)) = (
            WriteRequest::from_json(&change_set),
            serde_json::from_str::<DiffManifest>(&manifest),
        ) else {
            continue;
        };
        let none = BTreeSet::new();
        let refusal =
            match core.evaluate_with(&request, snap.clone(), &none, reviewed.manual_review)? {
                Ok((ev, _)) => drifted(core, &request, &ev, &reviewed)?,
                Err(refusal) => Some(refusal),
            };
        p.outdated = refusal.map(|r| Outdated {
            code: r.code.as_str().to_owned(),
            detail: r.detail,
            paths: r.paths,
        });
    }
    Ok(())
}

/// A stored proposal.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Proposal {
    pub request_id: String,
    pub short_id: String,
    pub input_digest: String,
    pub session: String,
    /// `pending`, `committed`, `refused` or `withdrawn`.
    pub state: String,
    /// The request's reason (the commit message).
    pub request_reason: String,
    pub approvals: BTreeMap<String, Vec<String>>,
    pub paths: Vec<String>,
    pub rewrites: usize,
    pub created_at: f64,
    pub decided_at: Option<f64>,
    pub commit_sha: Option<String>,
    pub approved_via: Option<String>,
    pub withdrawn_by: Option<String>,
    /// The withdrawal or rejection reason.
    pub reason: Option<String>,
    pub refusal: Option<Json>,
    /// Why a pending proposal can no longer be applied ([`mark_outdated`] fills it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outdated: Option<Outdated>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<DiffManifest>,
}

const COLUMNS: &str = "request_id, input_digest, session, diff_manifest, state, created_at, \
    decided_at, commit_sha, approved_via, withdrawn_by, reason, refusal";

fn row_to_proposal(r: &rusqlite::Row<'_>) -> rusqlite::Result<Proposal> {
    let id: String = r.get(0)?;
    let manifest_text: String = r.get(3)?;
    let manifest: DiffManifest = serde_json::from_str(&manifest_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let refusal: Option<String> = r.get(11)?;
    Ok(Proposal {
        short_id: short_id(&id),
        request_id: id,
        input_digest: r.get(1)?,
        session: r.get(2)?,
        state: r.get(4)?,
        request_reason: manifest.reason.clone(),
        approvals: manifest.approvals.clone(),
        paths: manifest.paths.clone(),
        rewrites: manifest.rewrites.len(),
        created_at: r.get(5)?,
        decided_at: r.get(6)?,
        commit_sha: r.get(7)?,
        approved_via: r.get(8)?,
        withdrawn_by: r.get(9)?,
        reason: r.get(10)?,
        refusal: refusal.and_then(|t| serde_json::from_str(&t).ok()),
        outdated: None,
        manifest: Some(manifest),
    })
}

/// The proposals in `state.sqlite`, oldest first (`pending_only` = pending ones). The listed
/// rows carry no manifest.
pub fn list(state: &Connection, pending_only: bool) -> Result<Vec<Proposal>, StorageError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM proposals {} ORDER BY created_at, rowid",
        if pending_only {
            "WHERE state = 'pending'"
        } else {
            ""
        }
    );
    let mut stmt = state.prepare(&sql)?;
    let rows = stmt
        .query_map([], row_to_proposal)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|mut p| {
            p.manifest = None;
            p
        })
        .collect())
}

/// Resolves a full proposal id or a unique prefix of one.
pub fn resolve(state: &Connection, id: &str) -> Result<Result<String, Refusal>, StorageError> {
    let exact: Option<String> = state
        .query_row(
            "SELECT request_id FROM proposals WHERE request_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(found) = exact {
        return Ok(Ok(found));
    }
    let mut stmt = state.prepare(
        "SELECT request_id FROM proposals WHERE substr(request_id, 1, length(?1)) = ?1 \
         ORDER BY request_id LIMIT 4",
    )?;
    let found = stmt
        .query_map([id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(match found.len() {
        1 if !id.is_empty() => Ok(found.into_iter().next().expect("one id")),
        0 | 1 => {
            let mut refusal =
                Refusal::new(RefusalCode::SourceNotFound, format!("no proposal {id}"));
            refusal.next_step = "List the proposals with `second-brain proposals list`.".into();
            Err(refusal)
        }
        _ => {
            let mut refusal = Refusal::new(
                RefusalCode::SourceNotFound,
                format!("{id} is the prefix of more than one proposal"),
            );
            refusal.next_step = "Name the proposal by its full id.".into();
            refusal.candidates = found;
            Err(refusal)
        }
    })
}

/// One proposal with its manifest.
pub fn get(state: &Connection, id: &str) -> Result<Result<Proposal, Refusal>, StorageError> {
    let id = match resolve(state, id)? {
        Ok(id) => id,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let sql = format!("SELECT {COLUMNS} FROM proposals WHERE request_id = ?1");
    Ok(Ok(state.query_row(&sql, [&id], row_to_proposal)?))
}

/// What `propose` returned.
#[derive(Debug, Clone, PartialEq)]
pub enum ProposeOutcome {
    Proposed(Proposed),
    /// An ungated timer fix awaiting the audit's verified terminal result, not an approval.
    Staged {
        request_id: String,
        replayed: bool,
    },
    Refused(Refusal),
}

/// A persisted proposal's receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposed {
    pub status: &'static str,
    pub request_id: String,
    pub short_id: String,
    pub input_digest: String,
    pub approvals: BTreeMap<String, Vec<String>>,
    pub paths: Vec<String>,
    pub rewrites: usize,
    /// The same proposal was already pending.
    pub replayed: bool,
    pub next_step: String,
}

impl ProposeOutcome {
    pub fn to_json(&self) -> Json {
        match self {
            ProposeOutcome::Proposed(p) => serde_json::to_value(p).expect("a receipt serializes"),
            ProposeOutcome::Staged {
                request_id,
                replayed,
            } => json!({
                "status": "staged",
                "request_id": request_id,
                "replayed": replayed,
                "next_step": "List this request id in staged in the final audit result. The timer will validate it again before committing."
            }),
            ProposeOutcome::Refused(r) => r.to_json(),
        }
    }

    pub fn proposed(&self) -> Option<&Proposed> {
        match self {
            ProposeOutcome::Proposed(p) => Some(p),
            ProposeOutcome::Staged { .. } | ProposeOutcome::Refused(_) => None,
        }
    }

    pub fn refused(&self) -> Option<&Refusal> {
        match self {
            ProposeOutcome::Refused(r) => Some(r),
            ProposeOutcome::Staged { .. } | ProposeOutcome::Proposed(_) => None,
        }
    }
}

fn proposed_receipt(manifest: &DiffManifest, replayed: bool) -> Proposed {
    Proposed {
        status: "proposed",
        request_id: manifest.request_id.clone(),
        short_id: short_id(&manifest.request_id),
        input_digest: manifest.input_digest.clone(),
        approvals: manifest.approvals.clone(),
        paths: manifest.paths.clone(),
        rewrites: manifest.rewrites.len(),
        replayed,
        next_step: proposed_next_step(&manifest.request_id),
    }
}

fn open_state(core: &Core) -> Result<Result<Connection, Refusal>, CoreError> {
    match core.storage()?.open(Db::State) {
        Ok(conn) => Ok(Ok(conn)),
        Err(e @ StorageError::VaultMismatch { .. }) => {
            Ok(Err(Refusal::new(RefusalCode::VaultMismatch, e.to_string())))
        }
        Err(e) => Err(e.into()),
    }
}

/// The state of the proposal a request id names, if any.
pub fn state_of(state: &Connection, id: &str) -> Result<Option<String>, StorageError> {
    Ok(state
        .query_row(
            "SELECT state FROM proposals WHERE request_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Submits a change set for the principal's review.
pub fn propose(
    core: &Core,
    request: &WriteRequest,
    who: &SessionIdentity,
) -> Result<ProposeOutcome, CoreError> {
    propose_with_audit(core, request, who, false, None)
}

/// Submits a change set through human review even when local governance would otherwise commit
/// it directly.
pub fn propose_manual(
    core: &Core,
    request: &WriteRequest,
    who: &SessionIdentity,
) -> Result<ProposeOutcome, CoreError> {
    propose_with_audit(core, request, who, true, None)
}

/// Submits an audit change set through human review, attributed to its audit run.
pub fn propose_audit(
    core: &Core,
    request: &WriteRequest,
    who: &SessionIdentity,
    audit_run_id: Option<&str>,
) -> Result<ProposeOutcome, CoreError> {
    propose_with_audit(core, request, who, true, audit_run_id)
}

/// [`propose`], with explicit manual-review routing and optional audit-run attribution.
pub fn propose_with_audit(
    core: &Core,
    request: &WriteRequest,
    who: &SessionIdentity,
    manual_review: bool,
    audit_run_id: Option<&str>,
) -> Result<ProposeOutcome, CoreError> {
    propose_scoped(core, request, who, None, manual_review, audit_run_id, None)
}

pub(crate) fn propose_scheduled(
    core: &Core,
    request: &WriteRequest,
    who: &SessionIdentity,
    manual_review: bool,
    run_id: &str,
    timer: crate::audit::TimerSubmission<'_>,
) -> Result<ProposeOutcome, CoreError> {
    propose_scoped(
        core,
        request,
        who,
        None,
        manual_review,
        Some(run_id),
        Some(timer),
    )
}

/// Submits the deletion of every file under `owner` (`project delete --purge`): the manifest
/// records the folder's members, and the approval refuses `stale` when the folder changed.
pub fn propose_purge(
    core: &Core,
    request: &WriteRequest,
    who: &SessionIdentity,
    owner: &str,
) -> Result<ProposeOutcome, CoreError> {
    propose_scoped(core, request, who, Some(owner), false, None, None)
}

fn propose_scoped(
    core: &Core,
    request: &WriteRequest,
    who: &SessionIdentity,
    purge: Option<&str>,
    manual_review: bool,
    audit_run_id: Option<&str>,
    timer: Option<crate::audit::TimerSubmission<'_>>,
) -> Result<ProposeOutcome, CoreError> {
    request.validate()?;
    // One request-id namespace with `write`: the writer lock keeps a proposal from claiming an
    // id between a write's step 3 check and that write's step 11 ledger row.
    let _lock = match core.acquire()? {
        Ok(lock) => lock,
        Err(refusal) => return Ok(ProposeOutcome::Refused(refusal)),
    };
    let digest = request.input_digest();
    let mut state = match open_state(core)? {
        Ok(conn) => conn,
        Err(refusal) => return Ok(ProposeOutcome::Refused(refusal)),
    };
    let ctx = TurnContext::new(who.clone());
    let committed: Option<String> = state
        .query_row(
            "SELECT commit_sha FROM request_ledger WHERE request_id = ?1",
            [&request.request_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StorageError::from)?;
    if let Some(commit) = committed {
        let refusal = Refusal::new(
            RefusalCode::RequestConflict,
            format!(
                "request id {} already names commit {commit}",
                request.request_id
            ),
        );
        return Ok(ProposeOutcome::Refused(refusal));
    }
    let existing: Option<(String, String, String)> = state
        .query_row(
            "SELECT input_digest, state, diff_manifest FROM proposals WHERE request_id = ?1",
            [&request.request_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(StorageError::from)?;
    if let Some((stored, status, manifest)) = existing {
        if stored == digest
            && status == "pending"
            && let Ok(manifest) = serde_json::from_str::<DiffManifest>(&manifest)
        {
            if manifest.manual_review == manual_review
                && manifest.audit_run_id.as_deref() == audit_run_id
            {
                return Ok(ProposeOutcome::Proposed(proposed_receipt(&manifest, true)));
            }
            return Ok(ProposeOutcome::Refused(Refusal::new(
                RefusalCode::RequestConflict,
                format!(
                    "request id {} already names a pending proposal with different review routing",
                    request.request_id
                ),
            )));
        }
        return Ok(ProposeOutcome::Refused(Refusal::new(
            RefusalCode::RequestConflict,
            format!(
                "request id {} already names a {status} proposal",
                request.request_id
            ),
        )));
    }

    if let Some(timer) = &timer {
        let submitted: i64 = state.query_row(
            "SELECT count(*) FROM proposals WHERE json_extract(diff_manifest, '$.audit_run_id') = ?1",
            [audit_run_id],
            |r| r.get(0),
        ).map_err(StorageError::from)?;
        if submitted as usize + timer.staged.len() >= crate::audit::MAX_STAGED_FIXES {
            return Ok(ProposeOutcome::Refused(Refusal::new(
                RefusalCode::RequestConflict,
                "the scheduled audit already submitted two requests",
            )));
        }
    }
    let snap = core.snapshot()?;
    let (ev, after) = match core.evaluate_with(request, snap, &BTreeSet::new(), manual_review)? {
        Ok(ev) => ev,
        Err(refusal) if timer.is_some() => return Ok(ProposeOutcome::Refused(refusal)),
        Err(refusal) => {
            return match core.refuse(&mut state, request, &ctx, refusal)? {
                Outcome::Refused(r) => Ok(ProposeOutcome::Refused(r)),
                Outcome::Committed(_) => unreachable!("refuse never commits"),
            };
        }
    };
    // A failed maintenance preflight is not a new human task. Keep the original finding
    // visible, and let the provider correct its submission without notification or followups.
    if let Some(timer) = timer
        && let Some(refusal) =
            crate::audit::timer_refusal(core, &state, request, &ev, &after, timer)?
    {
        return Ok(ProposeOutcome::Refused(refusal));
    }
    if ev.gated.is_empty() {
        let mut refusal = Refusal::new(
            RefusalCode::ApprovalNotNeeded,
            "local governance gates nothing in this change set",
        );
        refusal.next_step = NOT_NEEDED_NEXT_STEP.to_owned();
        return Ok(ProposeOutcome::Refused(refusal));
    }
    let mut manifest = manifest_of(core, request, &ev)?;
    if let Some(owner) = purge {
        let members = purge_members(&ev.snap, owner);
        let deleted: Vec<String> = request
            .changes
            .iter()
            .filter(|c| matches!(c, Change::Delete { .. }))
            .map(|c| c.path().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if members != deleted {
            let drift: BTreeSet<String> = members
                .iter()
                .chain(deleted.iter())
                .filter(|p| !(members.contains(p) && deleted.contains(p)))
                .cloned()
                .collect();
            let mut refusal = Refusal::new(
                RefusalCode::Stale,
                format!("the files under {owner} changed while the purge was composed"),
            )
            .paths(drift);
            refusal.next_step = "Run the purge again.".into();
            return Ok(ProposeOutcome::Refused(refusal));
        }
        manifest.purge = Some(PurgeScope {
            owner: owner.to_owned(),
            members,
        });
    }
    manifest.manual_review = manual_review;
    manifest.audit_run_id = audit_run_id.map(str::to_owned);
    let receipt = proposed_receipt(&manifest, false);
    let change_set = request.to_json().to_string();
    let manifest_text = serde_json::to_string(&manifest).expect("a manifest serializes");
    let approvals = serde_json::to_string(&manifest.approvals).expect("approvals serialize");
    let followers = serde_json::to_string(&manifest.paths).expect("paths serialize");
    let at = session::now();
    let named = request.paths();
    let opts = core.options();
    let inserted = with_immediate_tx(&mut state, |tx| {
        let taken: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM proposals WHERE request_id = ?1) \
                     OR EXISTS(SELECT 1 FROM request_ledger WHERE request_id = ?1)",
                [&request.request_id],
                |r| r.get(0),
            )
            .map_err(StorageError::from)?;
        if taken {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO proposals(request_id, input_digest, session, change_set, diff_manifest, \
                 approvals, followers, state, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
            params![
                request.request_id,
                digest,
                who.session,
                change_set,
                manifest_text,
                approvals,
                followers,
                at
            ],
        )?;
        session::record(
            tx,
            who,
            &request.request_id,
            &named,
            RefusalCode::ApprovalRequired.as_str(),
            &receipt.next_step,
            at,
        )?;
        session::reap(tx, &opts.proc, opts.followup_ttl_days, at)?;
        Ok(true)
    })?;
    if !inserted {
        return Ok(ProposeOutcome::Refused(Refusal::new(
            RefusalCode::RequestConflict,
            format!(
                "request id {} was taken by a concurrent request",
                request.request_id
            ),
        )));
    }
    Ok(ProposeOutcome::Proposed(receipt))
}

/// Every proposal (or the pending ones) of the Vault.
pub fn list_proposals(core: &Core, pending_only: bool) -> Result<Vec<Proposal>, CoreError> {
    let state = core.storage()?.open(Db::State)?;
    Ok(list(&state, pending_only)?)
}

/// Paths already before the owner, including inbound rewrites.
pub(crate) fn pending_paths(state: &Connection) -> Result<BTreeSet<String>, StorageError> {
    let mut stmt = state.prepare(
        "SELECT value FROM proposals, json_each(proposals.followers) WHERE proposals.state = 'pending'",
    )?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Every proposal attributed to one audit run, in all states, oldest first.
pub fn proposals_for_audit_run(core: &Core, run_id: &str) -> Result<Vec<Proposal>, CoreError> {
    let state = core.storage()?.open(Db::State)?;
    let sql = format!(
        "SELECT {COLUMNS} FROM proposals \
        WHERE json_extract(diff_manifest, '$.audit_run_id') = ?1 ORDER BY created_at, rowid"
    );
    let mut stmt = state.prepare(&sql).map_err(StorageError::from)?;
    let rows = stmt
        .query_map([run_id], row_to_proposal)
        .map_err(StorageError::from)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::from)?;
    Ok(rows)
}

/// Request ids of proposals that carry an audit-run attribution.
pub fn audit_pending_request_ids(state: &Connection) -> Result<BTreeSet<String>, StorageError> {
    let mut stmt = state.prepare(
        "SELECT request_id FROM proposals WHERE json_extract(diff_manifest, '$.audit_run_id') IS NOT NULL",
    )?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// One proposal by full id or unique prefix.
pub fn get_proposal(core: &Core, id: &str) -> Result<Result<Proposal, Refusal>, CoreError> {
    let state = match open_state(core)? {
        Ok(conn) => conn,
        Err(refusal) => return Ok(Err(refusal)),
    };
    Ok(get(&state, id)?)
}

/// Whether an approval refusal leaves the proposal pending.
pub fn transient(code: RefusalCode) -> bool {
    matches!(
        code,
        RefusalCode::Busy
            | RefusalCode::ManualEdit
            | RefusalCode::UnsupportedFilesystem
            | RefusalCode::VaultMismatch
    )
}

fn not_pending(id: &str, state: &str) -> Refusal {
    let mut refusal = Refusal::new(
        RefusalCode::Stale,
        format!("proposal {id} is {state}, not pending"),
    );
    refusal.next_step = "Nothing is left to decide; list the pending proposals with \
                         `second-brain proposals list`."
        .into();
    refusal
}

struct Claimed {
    who: SessionIdentity,
    request: WriteRequest,
    manifest: DiffManifest,
}

/// Approves a pending proposal and executes it as one atomic write turn.
pub fn approve_proposal(core: &Core, id: &str, via: ApprovedVia) -> Result<Outcome, CoreError> {
    approve_proposal_with(core, id, via, crate::turn::Faults::default())
}

/// [`approve_proposal`] with fault injection (tests only).
#[doc(hidden)]
pub fn approve_proposal_with(
    core: &Core,
    id: &str,
    via: ApprovedVia,
    faults: crate::turn::Faults,
) -> Result<Outcome, CoreError> {
    // The writer lock first, then short state.sqlite transactions.
    let _lock = match core.acquire()? {
        Ok(lock) => lock,
        Err(refusal) => return Ok(Outcome::Refused(refusal)),
    };
    let mut state = match open_state(core)? {
        Ok(conn) => conn,
        Err(refusal) => return Ok(Outcome::Refused(refusal)),
    };
    let id = match resolve(&state, id)? {
        Ok(id) => id,
        Err(refusal) => return Ok(Outcome::Refused(refusal)),
    };
    let claimed = with_immediate_tx(&mut state, |tx| {
        let row: (String, String, Option<String>, String) = tx.query_row(
            "SELECT state, session, change_set, diff_manifest FROM proposals WHERE request_id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let (status, session, change_set, manifest) = row;
        if status != "pending" {
            return Ok(Err(not_pending(&id, &status)));
        }
        let request = change_set
            .as_deref()
            .and_then(|t| WriteRequest::from_json(t).ok());
        let manifest = serde_json::from_str::<DiffManifest>(&manifest).ok();
        let (Some(request), Some(manifest)) = (request, manifest) else {
            return Err(StorageError::Busy(format!(
                "proposal {id} holds an unreadable change set or manifest"
            )));
        };
        tx.execute(
            "UPDATE proposals SET approved_via = ?2 WHERE request_id = ?1 AND state = 'pending'",
            params![id, via.as_str()],
        )?;
        let who = tx
            .query_row(
                "SELECT boot_id, pid, process_start_time FROM followups \
                 WHERE session = ?1 ORDER BY created_at DESC LIMIT 1",
                [&session],
                |r| {
                    Ok(SessionIdentity {
                        session: session.clone(),
                        boot_id: r.get(0)?,
                        pid: r.get(1)?,
                        process_start_time: r.get(2)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_else(|| SessionIdentity::from_stored(&session));
        Ok(Ok(Claimed {
            who,
            request,
            manifest,
        }))
    })?;
    let claimed = match claimed {
        Ok(c) => c,
        Err(refusal) => return Ok(Outcome::Refused(refusal)),
    };
    let release = |state: &mut Connection| -> Result<(), CoreError> {
        with_immediate_tx(state, |tx| {
            tx.execute(
                "UPDATE proposals SET approved_via = NULL WHERE request_id = ?1 AND state = 'pending'",
                [&id],
            )?;
            Ok(())
        })?;
        Ok(())
    };
    let mut ctx = TurnContext::new(claimed.who);
    ctx.approval = Some(Approval {
        via,
        proposal_id: Some(id.clone()),
        kinds: claimed.manifest.approval_kinds(),
        rewritten: claimed.manifest.rewritten(),
    });
    ctx.reviewed = Some(claimed.manifest);
    ctx.faults = faults;
    let outcome = match core.write_locked(&claimed.request, &ctx) {
        Ok(outcome) => outcome,
        Err(e) => {
            let _ = release(&mut state);
            return Err(e);
        }
    };
    let at = session::now();
    match &outcome {
        // Step 11 settles the proposal in the same transaction as its ledger row and followups;
        // a settlement left pending is recovery's, never a second transaction that could fail
        // after the commit landed or mark the proposal apart from the ledger.
        Outcome::Committed(_) => {}
        Outcome::Refused(refusal) if transient(refusal.code) => release(&mut state)?,
        Outcome::Refused(refusal) => {
            let text = refusal.to_json().to_string();
            with_immediate_tx(&mut state, |tx| {
                tx.execute(
                    "UPDATE proposals SET state = 'refused', refusal = ?2, decided_at = ?3, \
                         change_set = NULL, approved_via = NULL \
                     WHERE request_id = ?1 AND state = 'pending'",
                    params![id, text, at],
                )?;
                tx.execute(
                    "UPDATE followups SET state = 'closed', reason = 'refused', closed_at = ?2 \
                     WHERE request_id = ?1 AND state = 'open' AND session = \
                         (SELECT session FROM proposals WHERE request_id = ?1)",
                    params![id, at],
                )?;
                Ok(())
            })?;
        }
    }
    Ok(outcome)
}

/// Who closes a proposal without committing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closer {
    /// `reject`: the principal.
    Owner,
    /// `withdraw`: the session that proposed it.
    Proposer,
}

impl Closer {
    pub fn as_str(self) -> &'static str {
        match self {
            Closer::Owner => "owner",
            Closer::Proposer => "proposer",
        }
    }

    fn followup_reason(self) -> &'static str {
        match self {
            Closer::Owner => "rejected",
            Closer::Proposer => "withdrawn",
        }
    }
}

/// Settles a pending proposal as `withdrawn` and closes its followups.
fn close(
    core: &Core,
    id: &str,
    reason: &str,
    by: Closer,
    caller: Option<&str>,
) -> Result<Result<Proposal, Refusal>, CoreError> {
    check_decision_reason(reason)?;
    let mut state = match open_state(core)? {
        Ok(conn) => conn,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let id = match resolve(&state, id)? {
        Ok(id) => id,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let claim: Option<String> = state
        .query_row(
            "SELECT approved_via FROM proposals WHERE request_id = ?1 AND state = 'pending'",
            [&id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StorageError::from)?
        .flatten();
    // An approval claims the row under the writer lock. While the lock is held the approval
    // decides; once it is free, a claim left behind is cleared, provided no Core commit waits
    // for settlement.
    let mut _lock = None;
    if claim.is_some() {
        match WriterLock::try_acquire(core.repo().common_dir())? {
            None => {
                return Ok(Err(Refusal::new(
                    RefusalCode::Busy,
                    format!("an approval of proposal {id} is in progress"),
                )));
            }
            Some(lock) => {
                let settled = core.repo().resolve_ref(SETTLED_REF)?;
                if settled.as_deref() != Some(core.repo().head()?.as_str()) {
                    let mut refusal = Refusal::new(
                        RefusalCode::Busy,
                        "an interrupted write must be recovered before this proposal is closed",
                    );
                    refusal.next_step = "Run `second-brain recover`, then try again.".into();
                    return Ok(Err(refusal));
                }
                _lock = Some(lock);
            }
        }
    }
    let at = session::now();
    let reason = reason.trim().to_owned();
    let closed = with_immediate_tx(&mut state, |tx| {
        let row: (String, String, Option<String>) = tx.query_row(
            "SELECT state, session, approved_via FROM proposals WHERE request_id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (status, session, claimed) = row;
        if status != "pending" {
            return Ok(Err(not_pending(&id, &status)));
        }
        if by == Closer::Proposer && caller != Some(session.as_str()) {
            let mut refusal = Refusal::new(
                RefusalCode::Stale,
                format!("proposal {id} was proposed by another session; only it can withdraw it"),
            );
            refusal.next_step = "Leave the proposal to its session, or let the principal reject \
                                 it with `second-brain reject <id> --reason \"...\"` from a \
                                 terminal."
                .into();
            return Ok(Err(refusal));
        }
        if claimed.is_some() && _lock.is_none() {
            return Ok(Err(Refusal::new(
                RefusalCode::Busy,
                format!("an approval of proposal {id} is in progress"),
            )));
        }
        tx.execute(
            "UPDATE proposals SET state = 'withdrawn', withdrawn_by = ?2, reason = ?3, \
                 decided_at = ?4, change_set = NULL, approved_via = NULL \
             WHERE request_id = ?1 AND state = 'pending'",
            params![id, by.as_str(), reason, at],
        )?;
        tx.execute(
            "UPDATE followups SET state = 'closed', reason = ?3, closed_at = ?4 \
             WHERE session = ?1 AND request_id = ?2 AND state = 'open'",
            params![session, id, by.followup_reason(), at],
        )?;
        Ok(Ok(()))
    })?;
    if let Err(refusal) = closed {
        return Ok(Err(refusal));
    }
    Ok(get(&state, &id)?)
}

/// The principal rejects a pending proposal (`withdrawn_by = 'owner'`).
pub fn reject_proposal(
    core: &Core,
    id: &str,
    reason: &str,
) -> Result<Result<Proposal, Refusal>, CoreError> {
    close(core, id, reason, Closer::Owner, None)
}

/// The proposing session withdraws a pending proposal (`withdrawn_by = 'proposer'`). `caller`
/// is the withdrawing session; any other session than the proposal's is refused inside the
/// deciding transaction.
pub fn withdraw_proposal(
    core: &Core,
    id: &str,
    reason: &str,
    caller: &str,
) -> Result<Result<Proposal, Refusal>, CoreError> {
    close(core, id, reason, Closer::Proposer, Some(caller))
}

/// Withdraws an exact refused-write request or a pending proposal (including by unique prefix).
pub fn withdraw_request(
    core: &Core,
    id: &str,
    reason: &str,
    caller: &str,
) -> Result<Result<Json, Refusal>, CoreError> {
    check_decision_reason(reason)?;
    let mut state = match open_state(core)? {
        Ok(conn) => conn,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let reason = reason.trim();
    let paths = with_immediate_tx(&mut state, |tx| {
        let mut stmt = tx.prepare(
            "UPDATE followups SET state = 'closed', reason = ?3, closed_at = ?4 \
             WHERE session = ?1 AND request_id = ?2 AND state = 'open' AND NOT EXISTS \
                 (SELECT 1 FROM proposals WHERE request_id = ?2 AND state = 'pending') \
             RETURNING path",
        )?;
        let rows = stmt.query_map(params![caller, id, reason, session::now()], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    })?;
    if !paths.is_empty() {
        let mut paths = paths;
        paths.sort();
        return Ok(Ok(json!({
            "status": "withdrawn", "request_id": id, "withdrawn_by": "proposer",
            "reason": reason, "paths": paths,
        })));
    }
    Ok(match withdraw_proposal(core, id, reason, caller)? {
        Ok(p) => Ok(decision_json(&p)),
        Err(mut refusal) => {
            if refusal.code == RefusalCode::SourceNotFound && refusal.candidates.is_empty() {
                refusal
                    .detail
                    .push_str(". No open followups of this session match the request.");
            }
            Err(refusal)
        }
    })
}

/// A closed proposal as the CLI and MCP report it.
pub fn decision_json(p: &Proposal) -> Json {
    json!({
        "status": p.state,
        "request_id": p.request_id,
        "withdrawn_by": p.withdrawn_by,
        "reason": p.reason,
        "paths": p.paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn presence_needs_a_terminal_and_no_agent_marker() {
        let clean = env_of(&[]);
        assert!(check_human_presence(&clean, true, true).is_ok());
        let r = check_human_presence(&clean, false, true).unwrap_err();
        assert_eq!(r.code, RefusalCode::HumanPresenceRequired);
        assert!(check_human_presence(&clean, true, false).is_err());
        for marker in AGENT_MARKERS {
            let env = move |k: &str| (k == marker).then(|| "1".to_owned());
            let r = check_human_presence(&env, true, true).unwrap_err();
            assert_eq!(r.code, RefusalCode::HumanPresenceRequired);
            assert!(r.detail.contains(marker));
        }
        let off = env_of(&[("CI", "false"), ("CLAUDECODE", "")]);
        assert!(check_human_presence(&off, true, true).is_ok());
    }

    #[test]
    fn manifests_without_manual_review_deserialize_as_unforced() {
        let manifest = DiffManifest {
            version: 1,
            request_id: "req".to_owned(),
            input_digest: "digest".to_owned(),
            reason: "reason".to_owned(),
            observed: None,
            sources: Vec::new(),
            changes: Vec::new(),
            rewrites: Vec::new(),
            paths: Vec::new(),
            approvals: BTreeMap::new(),
            purge: None,
            manual_review: false,
            audit_run_id: None,
        };
        let value = serde_json::to_value(&manifest).unwrap();
        assert!(value.get("manual_review").is_none());
        let back: DiffManifest = serde_json::from_value(value).unwrap();
        assert!(!back.manual_review);
        let forced = DiffManifest {
            manual_review: true,
            ..manifest
        };
        let value = serde_json::to_value(&forced).unwrap();
        assert_eq!(value["manual_review"], true);
        let back: DiffManifest = serde_json::from_value(value).unwrap();
        assert!(back.manual_review);
    }

    #[test]
    fn confirmation_takes_the_short_or_full_id() {
        let id = "req-01JABCDEFGHJK";
        assert_eq!(short_id(id), "req-01JABCDE");
        assert!(confirmation_matches("req-01JABCDE", id));
        assert!(confirmation_matches(" req-01JABCDEFGHJK\n", id));
        assert!(!confirmation_matches("req-01", id));
        assert!(!confirmation_matches("", id));
        assert!(!confirmation_matches("yes", id));
    }

    #[test]
    fn decision_reasons_are_one_line() {
        assert!(check_decision_reason("Not now").is_ok());
        assert!(check_decision_reason("").is_err());
        assert!(check_decision_reason("   ").is_err());
        assert!(check_decision_reason("two\nlines").is_err());
        assert!(check_decision_reason("bell\x07").is_err());
        assert!(check_decision_reason("esc\x1b[2J").is_err());
        assert!(check_decision_reason("c1\u{9b}").is_err());
        assert!(check_decision_reason(&"x".repeat(501)).is_err());
    }
}
