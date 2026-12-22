//! The normative write request, its refusals, its committed receipt and the trailers of a Core
//! commit.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

pub use crate::digest::{Change, Passage};
use crate::digest::{ChangeRequest, input_digest};
use crate::documents::time::parse_date;
use crate::documents::{ApprovalKind, Problem};
use crate::record::{ACKNOWLEDGED, Acknowledgement, RECORD_SKIP};

/// The longest request id.
pub const MAX_REQUEST_ID: usize = 128;
/// Every request id: 1 to 128 of `A-Z a-z 0-9 . _ : -`, except `.` and `..`. A dot segment
/// cannot be a URL path segment (`/proposals/<id>/approve`): every URL parser collapses it,
/// encoded or not. The MCP schema publishes this pattern and [`WriteRequest::validate`]
/// enforces it.
pub const REQUEST_ID_PATTERN: &str = r"^([A-Za-z0-9_:-][A-Za-z0-9._:-]{0,127}|\.[A-Za-z0-9_:-][A-Za-z0-9._:-]{0,126}|\.\.[A-Za-z0-9._:-]{1,126})$";

static REQUEST_ID: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(REQUEST_ID_PATTERN).expect("a valid pattern"));
/// The longest reason, in Unicode scalar values.
pub const MAX_REASON_CHARS: usize = 500;
/// The most sources and the longest one.
pub const MAX_SOURCES: usize = 32;
pub const MAX_SOURCE_CHARS: usize = 1_000;
/// The most changes in one request.
pub const MAX_CHANGES: usize = 100;
/// The most passages one change replaces.
pub const MAX_PASSAGES: usize = 50;

/// A write (or propose) request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WriteRequest {
    pub request_id: String,
    pub reason: String,
    #[serde(default)]
    pub observed: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    pub changes: Vec<Change>,
}

/// A request that breaks the schema; it is an input error, never a refusal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid request: {0}")]
pub struct InvalidRequest(pub String);

fn bad(detail: impl Into<String>) -> InvalidRequest {
    InvalidRequest(detail.into())
}

impl Change {
    /// The path the change names first (`path`).
    pub fn path(&self) -> &str {
        match self {
            Change::Put { path, .. }
            | Change::Replace { path, .. }
            | Change::Delete { path, .. }
            | Change::Move { path, .. } => path,
        }
    }

    /// Every path the change names (a move names two).
    pub fn paths(&self) -> Vec<&str> {
        match self {
            Change::Move { path, to, .. } => vec![path, to],
            other => vec![other.path()],
        }
    }

    /// The revision the caller read, `None` for a new file.
    pub fn revision(&self) -> Option<&str> {
        match self {
            Change::Put { revision, .. } => revision.as_deref(),
            Change::Replace { revision, .. }
            | Change::Delete { revision, .. }
            | Change::Move { revision, .. } => Some(revision),
        }
    }
}

/// `text` with each passage replaced, or what is wrong with the passages: one that stands
/// nowhere or more than once in `text`, or two that overlap. Every passage is looked for in the
/// text as it was read, so their order does not matter.
pub fn replace_passages(text: &str, passages: &[Passage]) -> Result<String, Vec<String>> {
    let line_of = |at: usize| text[..at].matches('\n').count() + 1;
    let mut faults = Vec::new();
    let mut places: Vec<(usize, usize, &str)> = Vec::new();
    for (i, passage) in passages.iter().enumerate() {
        let old = passage.old.as_str();
        // Overlapping occurrences count: `aa` stands twice in `aaa`.
        let mut found = Vec::new();
        let mut from = 0;
        while let Some(at) = text[from..].find(old).map(|at| from + at) {
            found.push(at);
            from = at + text[at..].chars().next().map_or(1, char::len_utf8);
        }
        let head: String = old.chars().take(60).collect();
        let shown = crate::wording::quoted(&head);
        let more = if head.len() < old.len() { "…" } else { "" };
        match found[..] {
            [at] => places.push((at, at + old.len(), &passage.new)),
            [] => {
                let line = old.lines().find(|l| !l.trim().is_empty()).unwrap_or(old);
                let near = text.lines().position(|l| l.contains(line.trim()));
                let near = near.map_or(String::new(), |n| {
                    format!(
                        "; its first line stands on line {}, so compare what follows",
                        n + 1
                    )
                });
                faults.push(format!(
                    "passage {} ({shown}{more}) stands nowhere{near}",
                    i + 1
                ));
            }
            _ => {
                let lines: Vec<String> = found
                    .iter()
                    .take(5)
                    .map(|at| line_of(*at).to_string())
                    .collect();
                faults.push(format!(
                    "passage {} ({shown}{more}) stands {} times, on lines {}",
                    i + 1,
                    found.len(),
                    lines.join(", ")
                ));
            }
        }
    }
    places.sort_unstable();
    if places.windows(2).any(|w| w[1].0 < w[0].1) {
        faults.push("two passages overlap; send them as one".to_owned());
    }
    if !faults.is_empty() {
        return Err(faults);
    }
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (from, to, new) in places {
        out.push_str(&text[done..from]);
        out.push_str(new);
        done = to;
    }
    out.push_str(&text[done..]);
    Ok(out)
}

fn hex64(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl WriteRequest {
    /// The request as JSON (it parses back to an equal request).
    pub fn to_json(&self) -> Json {
        serde_json::to_value(self).expect("a request serializes")
    }

    /// Parses a request from JSON.
    pub fn from_json(text: &str) -> Result<WriteRequest, InvalidRequest> {
        serde_json::from_str(text).map_err(|e| bad(e.to_string()))
    }

    /// Checks the request schema.
    pub fn validate(&self) -> Result<(), InvalidRequest> {
        self.validate_head()?;
        self.validate_changes()
    }

    /// Checks everything but the changes: the request id, the reason, the observation date
    /// and the sources.
    pub(crate) fn validate_head(&self) -> Result<(), InvalidRequest> {
        let id = &self.request_id;
        if !REQUEST_ID.is_match(id) {
            return Err(bad(if id == "." || id == ".." {
                "request_id must not be `.` or `..`".to_owned()
            } else {
                format!("request_id must hold 1 to {MAX_REQUEST_ID} of A-Z a-z 0-9 . _ : -")
            }));
        }
        let reason_chars = self.reason.chars().count();
        if reason_chars == 0 || reason_chars > MAX_REASON_CHARS {
            return Err(bad("reason must hold 1 to 500 characters"));
        }
        if self.reason.chars().any(char::is_control) {
            return Err(bad("reason must be one line without control characters"));
        }
        if let Some(observed) = &self.observed
            && (observed.len() != 10 || parse_date(observed).is_none())
        {
            return Err(bad("observed must be a valid YYYY-MM-DD date"));
        }
        if self.sources.len() > MAX_SOURCES {
            return Err(bad("at most 32 sources"));
        }
        if self
            .sources
            .iter()
            .any(|s| s.chars().count() > MAX_SOURCE_CHARS || s.chars().any(char::is_control))
        {
            return Err(bad(
                "each source holds at most 1000 characters on one line without control characters",
            ));
        }
        Ok(())
    }

    fn validate_changes(&self) -> Result<(), InvalidRequest> {
        if self.changes.is_empty() || self.changes.len() > MAX_CHANGES {
            return Err(bad("changes must hold 1 to 100 items"));
        }
        let mut seen = BTreeSet::new();
        let removed: BTreeSet<&str> = self
            .changes
            .iter()
            .filter(|c| !matches!(c, Change::Put { .. } | Change::Replace { .. }))
            .map(Change::path)
            .collect();
        for change in &self.changes {
            for path in change.paths() {
                if path.is_empty() || path.contains('\0') {
                    return Err(bad("a path is empty or holds NUL"));
                }
                if !seen.insert(path) {
                    return Err(bad(format!("{path} is named by more than one change")));
                }
            }
            if let Some(rev) = change.revision()
                && !hex64(rev)
            {
                return Err(bad(format!(
                    "the revision of {} is not 64 lower-case hex digits",
                    change.path()
                )));
            }
            match change {
                Change::Move { path, to, .. } if path == to => {
                    return Err(bad(format!("the move of {path} names one path twice")));
                }
                Change::Delete {
                    path,
                    successor: Some(successor),
                    ..
                } if successor == path || removed.contains(successor.as_str()) => {
                    return Err(bad(format!(
                        "the successor of {path} is its own path or a removed one"
                    )));
                }
                Change::Put { text, .. } if text.contains('\0') => {
                    return Err(bad("a body holds NUL"));
                }
                Change::Replace { path, passages, .. } => {
                    if passages.is_empty() || passages.len() > MAX_PASSAGES {
                        return Err(bad(format!(
                            "a replacement in {path} holds 1 to {MAX_PASSAGES} passages"
                        )));
                    }
                    if passages.iter().any(|p| p.old.is_empty()) {
                        return Err(bad(format!(
                            "a passage of {path} is empty: `old` holds the text to replace, copied \
                             from the document"
                        )));
                    }
                    if passages.iter().any(|p| p.old == p.new) {
                        return Err(bad(format!("a passage of {path} replaces itself")));
                    }
                    if passages.iter().any(|p| p.new.contains('\0')) {
                        return Err(bad("a body holds NUL"));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The digested part.
    pub fn change_request(&self) -> ChangeRequest {
        ChangeRequest {
            reason: self.reason.clone(),
            sources: self.sources.clone(),
            observed: self.observed.clone(),
            changes: self.changes.clone(),
        }
    }

    /// The canonical `input_digest`.
    pub fn input_digest(&self) -> String {
        input_digest(&self.change_request())
    }

    /// Every path the request names, in order, once.
    pub fn paths(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.changes
            .iter()
            .flat_map(Change::paths)
            .filter(|p| seen.insert(*p))
            .map(str::to_owned)
            .collect()
    }
}

/// Every refusal code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    Stale,
    ManualEdit,
    Judged,
    ApprovalRequired,
    ApprovalNotNeeded,
    RequestConflict,
    Busy,
    LinkUnrewritable,
    PassageMismatch,
    SourceNotFound,
    AmbiguousSection,
    Unreadable,
    VaultMismatch,
    UnsupportedFilesystem,
    HumanPresenceRequired,
}

impl RefusalCode {
    pub const ALL: [RefusalCode; 15] = [
        RefusalCode::Stale,
        RefusalCode::ManualEdit,
        RefusalCode::Judged,
        RefusalCode::ApprovalRequired,
        RefusalCode::ApprovalNotNeeded,
        RefusalCode::RequestConflict,
        RefusalCode::Busy,
        RefusalCode::LinkUnrewritable,
        RefusalCode::PassageMismatch,
        RefusalCode::SourceNotFound,
        RefusalCode::AmbiguousSection,
        RefusalCode::Unreadable,
        RefusalCode::VaultMismatch,
        RefusalCode::UnsupportedFilesystem,
        RefusalCode::HumanPresenceRequired,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RefusalCode::Stale => "stale",
            RefusalCode::ManualEdit => "manual_edit",
            RefusalCode::Judged => "judged",
            RefusalCode::ApprovalRequired => "approval_required",
            RefusalCode::ApprovalNotNeeded => "approval_not_needed",
            RefusalCode::RequestConflict => "request_conflict",
            RefusalCode::Busy => "busy",
            RefusalCode::LinkUnrewritable => "link_unrewritable",
            RefusalCode::PassageMismatch => "passage_mismatch",
            RefusalCode::SourceNotFound => "source_not_found",
            RefusalCode::AmbiguousSection => "ambiguous_section",
            RefusalCode::Unreadable => "unreadable",
            RefusalCode::VaultMismatch => "vault_mismatch",
            RefusalCode::UnsupportedFilesystem => "unsupported_filesystem",
            RefusalCode::HumanPresenceRequired => "human_presence_required",
        }
    }

    /// What the caller does next.
    pub fn next_step(self) -> &'static str {
        match self {
            RefusalCode::Stale => {
                "Read each named path again at its current revision, build the change set on what \
                 you read, and send it with write again."
            }
            RefusalCode::ManualEdit => {
                "The person changed these paths and has not committed them; ask the principal to \
                 commit or discard the edits, then read the paths again and send a change set built \
                 on them."
            }
            RefusalCode::Judged => "Fix the named problems in the change set and use write again.",
            RefusalCode::ApprovalRequired => {
                "Use propose so the principal can review and approve the change, or withdraw it."
            }
            RefusalCode::ApprovalNotNeeded => {
                "Nothing in the change needs approval; send it with write instead."
            }
            RefusalCode::RequestConflict => {
                "This request id already names another commit or a proposal; send the change set \
                 under a new request id."
            }
            RefusalCode::Busy => {
                "Nothing was written or queued; send the same request with write again in a moment."
            }
            RefusalCode::LinkUnrewritable => {
                "Write each named link on one line without an escape, then send the change again."
            }
            RefusalCode::PassageMismatch => {
                "Nothing was written. Pull the lines you mean at this revision and copy each \
                 passage exactly as it stands, with enough text around it to stand once."
            }
            RefusalCode::SourceNotFound => "Use search_vault to locate the document.",
            RefusalCode::AmbiguousSection => {
                "Pull the section again by one of the listed line spans."
            }
            RefusalCode::Unreadable => {
                "Ask the principal to make the path a regular, readable file inside the Vault (no \
                 symlink, hard link, mount or file over 1 MiB), then try again."
            }
            RefusalCode::VaultMismatch => {
                "The state directory belongs to another Vault; point state_path at this Vault's \
                 state or rebuild it."
            }
            RefusalCode::UnsupportedFilesystem => {
                "Move the Vault to a filesystem with atomic exchange, or set \
                 allow_non_exchange_rename = true in config.toml to accept the residual window."
            }
            RefusalCode::HumanPresenceRequired => {
                "Ask the principal to approve from an interactive terminal or the local viewer."
            }
        }
    }
}

/// The next step of a write refused `busy` because recovery cannot finish an earlier commit.
pub const UNFINISHED_NEXT_STEP: &str = "Nothing was written. Sending the request again does not help \
     while the cause in `detail` stands: have it removed (ask the principal when it is not yours to \
     change), run `second-brain recover`, then send the same request again.";

/// The next step of a write at a path that Core could not publish.
pub const UNPUBLISHED_NEXT_STEP: &str = "Nothing was written. Nobody should commit the file as it \
     is: that would undo the write in Git. Have the cause in `detail` removed (ask the principal \
     when it is not yours to change), run `second-brain recover`, which puts the file in place, \
     then read the path again and send a change set built on it.";

/// A refusal.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub code: RefusalCode,
    pub detail: String,
    pub next_step: String,
    /// The paths the refusal is about.
    pub paths: Vec<String>,
    /// For `stale`: each path's current revision (`None` when absent).
    pub current: BTreeMap<String, Option<String>>,
    /// For `judged` and `link_unrewritable`: the problems.
    pub problems: Vec<Problem>,
    /// For `approval_required`: the approvals each path needs.
    pub approvals: BTreeMap<String, BTreeSet<ApprovalKind>>,
    /// For `source_not_found`: nearest candidates.
    pub candidates: Vec<String>,
}

impl Refusal {
    pub fn new(code: RefusalCode, detail: impl Into<String>) -> Refusal {
        Refusal {
            code,
            detail: detail.into(),
            next_step: code.next_step().to_owned(),
            paths: Vec::new(),
            current: BTreeMap::new(),
            problems: Vec::new(),
            approvals: BTreeMap::new(),
            candidates: Vec::new(),
        }
    }

    /// `busy` over an earlier commit that recovery cannot finish. The next step of a held lock,
    /// to send the request again in a moment, would have the caller loop.
    pub fn unfinished(report: &crate::turn::RecoveryReport) -> Refusal {
        let mut refusal = Refusal::new(
            RefusalCode::Busy,
            format!(
                "an earlier Core commit is not finished: {}",
                report.unfinished.join("; ")
            ),
        )
        .paths(report.unfinished_paths.iter().cloned());
        refusal.next_step = UNFINISHED_NEXT_STEP.to_owned();
        refusal
    }

    pub fn paths(mut self, paths: impl IntoIterator<Item = String>) -> Refusal {
        self.paths = paths.into_iter().collect();
        self
    }

    pub fn to_json(&self) -> Json {
        json!({
            "status": "refused",
            "code": self.code.as_str(),
            "detail": self.detail,
            "next_step": self.next_step,
            "paths": self.paths,
            "current": self.current.iter().map(|(p, r)| json!({"path": p, "revision": r})).collect::<Vec<_>>(),
            "problems": self.problems.iter().map(problem_json).collect::<Vec<_>>(),
            "approvals": self.approvals.iter().map(|(p, k)| json!({
                "path": p, "kinds": k.iter().map(|k| k.as_str()).collect::<Vec<_>>()
            })).collect::<Vec<_>>(),
            "candidates": self.candidates,
        })
    }
}

/// A problem as JSON.
pub fn problem_json(p: &Problem) -> Json {
    json!({
        "code": p.code.as_str(),
        "effect": p.effect().as_str(),
        "path": p.path,
        "line": p.line,
        "field": p.field,
        "detail": p.detail,
    })
}

/// A non-blocking note on a committed write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Advisory {
    pub code: String,
    pub path: String,
    pub detail: String,
}

/// An inbound-link rewrite Core added to a change.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Rewritten {
    pub path: String,
    pub before: String,
    pub after: String,
}

/// A save Core held instead of overwriting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct HeldSave {
    pub path: String,
    pub commit: String,
    /// Where the held bytes are, under `<git-common-dir>/second-brain-held/`: the record of the
    /// save when Core wanted the path gone, and so holds no bytes.
    pub held: String,
    pub detail: String,
    /// Whether the path could not be published: `second-brain recover` publishes it once the
    /// cause is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unpublished: bool,
    /// The source of a move whose destination could not be published: the document stands there
    /// until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl HeldSave {
    /// Whether the file at `path` differs from Git because Core could not publish its commit, and
    /// not because a person changed it.
    pub fn explains(&self, path: &str) -> bool {
        self.unpublished && (self.path == path || self.source.as_deref() == Some(path))
    }

    /// The save as a note on the receipt of its write.
    pub fn advisory(&self) -> Advisory {
        Advisory {
            code: "held_save".into(),
            path: self.path.clone(),
            detail: self.detail.clone(),
        }
    }
}

/// The receipt of a committed write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommittedReceipt {
    pub status: &'static str,
    pub request_id: String,
    pub input_digest: String,
    pub commit_sha: String,
    pub changed_paths: Vec<String>,
    /// The new revision of each document the request wrote: what its next change builds on.
    pub revisions: BTreeMap<String, String>,
    pub advisories: Vec<Advisory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub split_hints: Vec<crate::organize::SplitPlan>,
    pub information: Vec<crate::documents::size::SizeNotice>,
    pub replayed: bool,
    pub rewritten: Vec<Rewritten>,
    pub held_saves: Vec<HeldSave>,
    /// Steps 9–11 that did not finish after the commit landed; the next turn or `recover`
    /// finishes them.
    pub pending: Vec<String>,
    /// The repository states the commit acknowledges (its `Acknowledged` trailers); absent
    /// when it acknowledges none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub acknowledged: Vec<Acknowledgement>,
}

impl CommittedReceipt {
    pub fn to_json(&self) -> Json {
        serde_json::to_value(self).expect("a receipt serializes")
    }
}

/// What a write turn returned.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Committed(CommittedReceipt),
    Refused(Refusal),
}

impl Outcome {
    pub fn committed(&self) -> Option<&CommittedReceipt> {
        match self {
            Outcome::Committed(r) => Some(r),
            Outcome::Refused(_) => None,
        }
    }

    pub fn refused(&self) -> Option<&Refusal> {
        match self {
            Outcome::Refused(r) => Some(r),
            Outcome::Committed(_) => None,
        }
    }

    pub fn to_json(&self) -> Json {
        match self {
            Outcome::Committed(r) => r.to_json(),
            Outcome::Refused(r) => r.to_json(),
        }
    }
}

/// How an approved proposal was approved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovedVia {
    Tty,
    Ui,
}

impl ApprovedVia {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovedVia::Tty => "tty",
            ApprovedVia::Ui => "ui",
        }
    }
}

/// The approval a write executes under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    pub via: ApprovedVia,
    pub proposal_id: Option<String>,
    /// The approvals granted per path.
    pub kinds: BTreeMap<String, BTreeSet<ApprovalKind>>,
    /// The inbound rewrites the reviewed manifest showed (empty = none).
    pub rewritten: Vec<Rewritten>,
}

impl Approval {
    /// Whether the approval grants every wanted kind.
    pub fn covers(&self, wanted: &BTreeMap<String, BTreeSet<ApprovalKind>>) -> bool {
        wanted.iter().all(|(path, kinds)| {
            self.kinds
                .get(path)
                .is_some_and(|granted| kinds.is_subset(granted))
        })
    }
}

/// The trailer keys every Core commit may carry.
pub const TRAILER_KEYS: [&str; 13] = [
    "Request-Id",
    "Input-Digest",
    "Session",
    "Reason",
    "Observed",
    "Sources",
    "Moved",
    "Retired",
    "Approved",
    "Proposal-Id",
    "Audit-Run-Id",
    RECORD_SKIP,
    ACKNOWLEDGED,
];

/// The trailers that acknowledge repository states: `Record-Skip: <owner>` on the commit of a
/// reason, then one `Acknowledged` line for each state.
pub fn acknowledgement_trailers(
    skip_owner: Option<&str>,
    acknowledged: &[Acknowledgement],
) -> Vec<(String, String)> {
    let mut t: Vec<(String, String)> = Vec::new();
    if let Some(owner) = skip_owner {
        t.push((RECORD_SKIP.to_owned(), owner.to_owned()));
    }
    for a in acknowledged {
        t.push((ACKNOWLEDGED.to_owned(), a.value()));
    }
    t
}

/// The trailers of a Core commit for a request.
pub fn commit_trailers(
    request: &WriteRequest,
    digest: &str,
    session: &str,
    approval: Option<&Approval>,
    audit_run_id: Option<&str>,
) -> Vec<(String, String)> {
    let mut t: Vec<(String, String)> = vec![
        ("Request-Id".into(), request.request_id.clone()),
        ("Input-Digest".into(), format!("sha256:{digest}")),
        ("Session".into(), session.to_owned()),
        ("Reason".into(), request.reason.clone()),
    ];
    if let Some(observed) = &request.observed {
        t.push(("Observed".into(), observed.clone()));
    }
    if !request.sources.is_empty() {
        t.push((
            "Sources".into(),
            serde_json::to_string(&request.sources).expect("strings serialize"),
        ));
    }
    for change in &request.changes {
        match change {
            Change::Move { path, to, .. } => {
                t.push(("Moved".into(), crate::git::pair_value(path, to)));
            }
            Change::Delete {
                path,
                successor: Some(successor),
                ..
            } => t.push(("Retired".into(), crate::git::pair_value(path, successor))),
            _ => {}
        }
    }
    if let Some(approval) = approval {
        t.push(("Approved".into(), approval.via.as_str().to_owned()));
        if let Some(id) = &approval.proposal_id {
            t.push(("Proposal-Id".into(), id.clone()));
        }
    }
    if let Some(id) = audit_run_id {
        t.push(("Audit-Run-Id".into(), id.to_owned()));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(changes: Vec<Change>) -> WriteRequest {
        WriteRequest {
            request_id: "req-1".into(),
            reason: "Record a fact".into(),
            observed: None,
            sources: vec![],
            changes,
        }
    }

    fn put(path: &str) -> Change {
        Change::Put {
            path: path.into(),
            revision: None,
            text: "x".into(),
        }
    }

    #[test]
    fn schema_checks() {
        assert!(request(vec![put("Notes/a.md")]).validate().is_ok());
        let mut r = request(vec![put("Notes/a.md")]);
        r.request_id = "bad id".into();
        assert!(r.validate().is_err());
        let mut r = request(vec![put("Notes/a.md")]);
        r.reason = "two\nlines".into();
        assert!(r.validate().is_err());
        for control in ["\x1b[2J", "bell\x07", "back\x08", "del\x7f", "csi\u{9b}"] {
            let mut r = request(vec![put("Notes/a.md")]);
            r.reason = format!("Record {control}");
            assert!(r.validate().is_err(), "{control:?}");
            let mut r = request(vec![put("Notes/a.md")]);
            r.sources = vec![format!("source {control}")];
            assert!(r.validate().is_err(), "{control:?}");
        }
        let mut r = request(vec![put("Notes/a.md")]);
        r.observed = Some("2026-02-31".into());
        assert!(r.validate().is_err());
        assert!(request(vec![]).validate().is_err());
        assert!(
            request(vec![put("Notes/a.md"), put("Notes/a.md")])
                .validate()
                .is_err()
        );
        let mv = Change::Move {
            path: "Notes/a.md".into(),
            to: "Notes/a.md".into(),
            revision: "0".repeat(64),
        };
        assert!(request(vec![mv]).validate().is_err());
        let json = r#"{"request_id":"r","reason":"x","changes":[{"kind":"delete","path":"Notes/a.md","revision":"0000000000000000000000000000000000000000000000000000000000000000","successor":null}]}"#;
        assert!(WriteRequest::from_json(json).unwrap().validate().is_ok());
    }

    #[test]
    fn trailers_cover_the_catalog() {
        let mut r = request(vec![
            Change::Move {
                path: "Notes/a.md".into(),
                to: "Notes/b.md".into(),
                revision: "0".repeat(64),
            },
            Change::Delete {
                path: "Notes/c.md".into(),
                revision: "0".repeat(64),
                successor: Some("Notes/b.md".into()),
            },
        ]);
        r.observed = Some("2026-11-28".into());
        r.sources = vec!["Notes/s.md".into()];
        let approval = Approval {
            via: ApprovedVia::Tty,
            proposal_id: Some("prop-1".into()),
            kinds: BTreeMap::new(),
            rewritten: vec![],
        };
        let mut t = commit_trailers(&r, &"a".repeat(64), "s", Some(&approval), Some("run-1"));
        let acknowledged = Acknowledgement {
            repository: "/srv/my projects/acme".into(),
            commit: "c".repeat(40),
            digest: crate::record::Digest::Clean,
        };
        t.extend(acknowledgement_trailers(
            Some("Projects/acme"),
            std::slice::from_ref(&acknowledged),
        ));
        let keys: BTreeSet<&str> = t.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, TRAILER_KEYS.into_iter().collect());
        assert_eq!(RefusalCode::ALL.len(), 15);
        // The acknowledging trailers close the message, and read back from it.
        assert_eq!(
            t[t.len() - 2..],
            [
                ("Record-Skip".to_owned(), "Projects/acme".to_owned()),
                (
                    "Acknowledged".to_owned(),
                    format!("{} clean /srv/my projects/acme", "c".repeat(40))
                ),
            ]
        );
        let message = crate::git::format_message(&r.reason, &t);
        let read: Vec<Acknowledgement> = crate::git::trailers(&message)
            .iter()
            .filter(|(k, _)| k == ACKNOWLEDGED)
            .filter_map(|(_, v)| Acknowledgement::parse(v))
            .collect();
        assert_eq!(read, [acknowledged]);
        assert!(acknowledgement_trailers(None, &[]).is_empty());
    }
}
