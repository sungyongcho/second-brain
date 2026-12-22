//! The `status` report shared by `second-brain status` and the viewer's `/status` page.
//!
//! It asks Git for the version, `HEAD`, the settled ref and the recent commits, and reads
//! `state.sqlite` and `metrics.sqlite` read-only. Everything about the index comes from one
//! live view and one read snapshot of `search.sqlite`: the view may first refresh a lagging
//! index under the non-blocking writer lock, as `health` does, and the index identity, the
//! graph, the vector coverage and the `health` findings then describe that same index.

use std::collections::{BTreeMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use sb_core::audit::{self, Schedule};
use sb_core::config::Config;
use sb_core::documents::ApprovalKind;
use sb_core::documents::size::SizeLimits;
use sb_core::git::{CORE_EMAIL, SETTLED_REF, trailers};
use sb_core::health::{self, Finding};
use sb_core::metrics::{self, Metrics, UsageSummary};
use sb_core::proposals::{self, Proposal};
use sb_core::record::marks;
use sb_core::storage::{Db, Storage};
use sb_core::turn::{Core, CoreOptions};
use sb_core::view::{self, IndexStatus, QueryError, Settings};
use sb_search::GraphSummary;
use serde::Serialize;

/// How many recent commits, top-read and coldest notes the report lists.
pub const LIST_LEN: usize = 10;
/// How many days of commits the report searches for approval anomalies.
pub const APPROVAL_DAYS: i64 = 90;
/// How many days back the report lists the reasons given instead of a record.
pub const REASON_DAYS: i64 = 7;
/// How many of those reasons it lists.
pub const REASON_LEN: usize = 20;
const NOTE_LEN: usize = 5;

/// The release number of this build and the versions of the runtime pieces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Versions {
    pub release: String,
    pub sqlite: String,
    pub git: String,
    pub vectors_in_build: bool,
}

/// Where the Vault stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VaultState {
    pub path: String,
    pub state_path: String,
    pub branch: String,
    pub head: String,
    pub settled: Option<String>,
    /// `refs/second-brain/settled == HEAD`. The next write settles commits of the owner's own.
    pub settled_at_head: bool,
    /// A write turn was interrupted and waits for `second-brain recover`.
    pub interrupted: bool,
}

/// How much of the index has a vector the active model can score.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct VectorCoverage {
    pub present: bool,
    pub model: Option<String>,
    /// The body chunks with a vector of the active model in its recorded dimension.
    pub embedded_chunks: usize,
    pub total_chunks: usize,
    pub coverage: f64,
}

/// A recent commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitLine {
    pub commit: String,
    pub short: String,
    pub time: i64,
    /// `core` for Core commits, `human` otherwise.
    pub author: String,
    pub subject: String,
    pub approved: Option<String>,
    pub proposal_id: Option<String>,
}

/// A reason that acknowledged a repository's work without a record
/// (`second-brain record skip`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReasonLine {
    /// When it was given, `YYYY-MM-DDTHH:MM:SSZ`.
    pub when: String,
    pub repository: String,
    pub reason: String,
    /// The repository commit it acknowledged.
    pub commit: String,
    /// The Vault commit that holds it.
    pub vault_commit: String,
}

/// A note no session has read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ColdNote {
    pub path: String,
    pub committed_at: Option<f64>,
}

/// The health finding counts and the first findings of each severity.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct HealthCounts {
    pub available: bool,
    pub verdict: String,
    pub errors: usize,
    pub advisories: usize,
    pub information: usize,
    /// The `uncommitted` findings of the whole report: documents whose bytes Git does not hold.
    pub uncommitted_documents: usize,
    /// Current notes and account pages without a `verified` day, by area.
    pub never_checked: BTreeMap<String, usize>,
    pub top_errors: Vec<Finding>,
    pub top_advisories: Vec<Finding>,
    pub unavailable_reason: Option<String>,
}

/// The document size limits the configuration sets, in Unicode characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DocLimits {
    /// The size over which `health` advises a responsibility review.
    pub soft: usize,
    /// The most a new document may hold (`max_doc_chars`).
    pub max: usize,
    /// The most an existing document may grow to: `max` plus the grace band.
    pub existing_max: usize,
}

impl DocLimits {
    pub fn from_config(config: &Config) -> Self {
        let limits = SizeLimits::new(
            config.soft_doc_chars,
            config.max_doc_chars,
            config.grace_doc_chars,
        );
        Self {
            soft: limits.soft,
            max: limits.max,
            existing_max: limits.existing_max,
        }
    }
}

/// The whole report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusReport {
    pub status: &'static str,
    /// What keeps the Vault from being called operational, one sentence each; empty when nothing
    /// does.
    pub attention: Vec<String>,
    pub versions: Versions,
    pub vault: VaultState,
    pub index: IndexStatus,
    pub graph: Option<GraphSummary>,
    pub vectors: VectorCoverage,
    pub pending_proposals: Vec<Proposal>,
    pub open_followups: i64,
    pub usage: UsageSummary,
    pub coldest_notes: Vec<ColdNote>,
    pub recent_commits: Vec<CommitLine>,
    /// Core commits of the last [`APPROVAL_DAYS`] days whose trailers do not say how the owner
    /// approved them: `Approved` without `Proposal-Id`, or the reverse.
    pub approval_anomalies: Vec<String>,
    /// The reasons of the last [`REASON_DAYS`] days, newest first: what was passed with one
    /// line instead of a record. From the cache, so as settled as the last write or recovery.
    pub recent_reasons: Vec<ReasonLine>,
    pub health: HealthCounts,
    pub audits: Schedule,
    /// Why the records of the scheduled audits could not be read, when they could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audits_unread: Option<String>,
    pub doc_limits: DocLimits,
}

/// The commits of `HEAD` that `args` select, newest first.
fn commits(core: &Core, args: &[&str]) -> Result<Vec<CommitLine>, QueryError> {
    let mut command = vec!["log", "--format=%x1e%H%x1f%ae%x1f%ct%x1f%B"];
    command.extend(args);
    command.push("HEAD");
    let out = core.repo().run(&command)?;
    let text = String::from_utf8_lossy(&out);
    let mut lines = Vec::new();
    for record in text.split('\x1e').filter(|r| !r.trim().is_empty()) {
        let fields: Vec<&str> = record.splitn(4, '\x1f').collect();
        let [commit, email, time, body] = fields[..] else {
            continue;
        };
        let commit = commit.trim().to_owned();
        let found = trailers(body);
        let get = |key: &str| found.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        lines.push(CommitLine {
            short: commit.chars().take(12).collect(),
            commit,
            time: time.trim().parse().unwrap_or(0),
            author: if email == CORE_EMAIL { "core" } else { "human" }.to_owned(),
            subject: body.lines().next().unwrap_or_default().to_owned(),
            approved: get("Approved"),
            proposal_id: get("Proposal-Id"),
        });
    }
    Ok(lines)
}

/// Whether a Core commit's trailers leave open how the owner approved it. Builds before the first
/// release wrote the gate itself, `Approved: <path>:<kind>`, and no proposal id.
fn unexplained_approval(commit: &CommitLine) -> bool {
    let earlier_form = commit.approved.as_deref().is_some_and(|via| {
        via.rsplit_once(':').is_some_and(|(path, kind)| {
            path.ends_with(".md") && ApprovalKind::parse(kind).is_some()
        })
    });
    commit.author == "core"
        && !earlier_form
        && commit.approved.is_some() != commit.proposal_id.is_some()
}

fn approval_anomalies(core: &Core) -> Result<Vec<String>, QueryError> {
    let since = format!("--since={APPROVAL_DAYS}.days");
    let found = commits(
        core,
        &[
            &since,
            "--fixed-strings",
            "--grep=Approved: ",
            "--grep=Proposal-Id: ",
        ],
    )?;
    Ok(found
        .iter()
        .filter(|c| unexplained_approval(c))
        .map(|c| c.commit.clone())
        .collect())
}

/// What the owner should know before trusting the page, the most pressing first.
pub(crate) fn attention(r: &StatusReport, now: f64) -> Vec<String> {
    let mut out = Vec::new();
    let count =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    if r.vault.interrupted {
        out.push(
            "A write was interrupted before it settled. Run `second-brain recover`.".to_owned(),
        );
    }
    if !r.index.index_ready {
        out.push("The index has not been built. Run `second-brain index`.".to_owned());
    } else if r.index.index_stale && !r.vault.interrupted {
        out.push("The index lags the Vault, so search and Health may be out of date.".to_owned());
    }
    if !r.health.available {
        out.push("Health could not be read.".to_owned());
    } else if r.health.errors > 0 {
        out.push(format!(
            "Health has {}.",
            count(r.health.errors, "error", "errors")
        ));
    }
    if !r.approval_anomalies.is_empty() {
        out.push(format!(
            "{} not say how the owner approved it.",
            count(r.approval_anomalies.len(), "commit does", "commits do")
        ));
    }
    if let Some(error) = &r.audits_unread {
        out.push(format!(
            "The records of the scheduled audits could not be read: {error}."
        ));
    }
    if r.audits.overdue(now) {
        out.push(match &r.audits.last_finished {
            Some(at) => format!(
                "No scheduled audit has finished since {}.",
                prefix(at, "YYYY-MM-DD".len())
            ),
            None => "No scheduled audit has finished yet.".to_owned(),
        });
    }
    out
}

fn vector_coverage(storage: &Storage, search: Option<&Connection>) -> VectorCoverage {
    if !storage.state_path.join(Db::Vectors.file_name()).is_file() {
        return VectorCoverage::default();
    }
    let Ok(vectors) = storage.open_read_only(Db::Vectors) else {
        return VectorCoverage {
            present: true,
            ..VectorCoverage::default()
        };
    };
    let meta = |key: &str| -> Option<String> {
        vectors
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    };
    let model = meta("active_model");
    // A query vector has the active dimension, so only a stored vector of that dimension can
    // be scored against it.
    let dim: Option<i64> = meta("active_dim").and_then(|d| d.parse().ok());
    let mut have: HashSet<String> = HashSet::new();
    if let (Some(model), Some(dim)) = (&model, dim)
        && let Ok(mut stmt) = vectors
            .prepare("SELECT chunk_hash FROM vec_chunks WHERE embed_model = ?1 AND embed_dim = ?2")
        && let Ok(rows) = stmt.query_map(params![model, dim], |r| r.get::<_, String>(0))
    {
        have.extend(rows.flatten());
    }
    let mut total = 0;
    let mut embedded = 0;
    if let Some(search) = search
        && let Ok(mut stmt) = search.prepare("SELECT DISTINCT chunk_hash FROM chunks WHERE ord > 0")
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for hash in rows.flatten() {
            total += 1;
            if have.contains(&hash) {
                embedded += 1;
            }
        }
    }
    VectorCoverage {
        present: true,
        model,
        embedded_chunks: embedded,
        total_chunks: total,
        coverage: if total == 0 {
            0.0
        } else {
            embedded as f64 / total as f64
        },
    }
}

fn coldest(search: &Connection, read: &HashSet<String>) -> rusqlite::Result<Vec<ColdNote>> {
    let mut stmt = search.prepare(
        "SELECT path, committed_at FROM notes WHERE role NOT IN ('rules', 'hub') \
         ORDER BY committed_at IS NOT NULL, committed_at, path",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ColdNote {
            path: r.get(0)?,
            committed_at: r.get(1)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        let row = row?;
        if !read.contains(&row.path) {
            out.push(row);
            if out.len() == NOTE_LEN {
                break;
            }
        }
    }
    Ok(out)
}

/// Collects the report.
pub fn collect(config: &Config, opts: &CoreOptions, now: f64) -> Result<StatusReport, QueryError> {
    let core = Core::open(opts.clone())?;
    let git = sb_core::git::git_version()?;
    let (_, sqlite) = sb_core::sqlite::sqlite_version();
    let head = core.repo().head()?;
    let settled = core.repo().resolve_ref(SETTLED_REF)?;
    // A live view that cannot open leaves `health` unavailable; the rest reads the index as
    // it is.
    let (view, live_error) = match view::open_live(opts) {
        Ok(view) => (view, None),
        Err(e) => (
            view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone())?,
            Some(e),
        ),
    };
    let _snapshot = view.read_snapshot()?;
    let index = view.observed_index()?;
    let graph = match view.search() {
        Ok(conn) => Some(sb_search::graph::summary(conn)?),
        Err(_) => None,
    };
    let storage = view::stored_vault_id(core.repo().common_dir()).map(|vault_id| Storage {
        state_path: opts.state_path.clone(),
        vault_id,
    });
    let vectors = storage
        .as_ref()
        .map(|s| vector_coverage(s, view.search.as_ref()))
        .unwrap_or_default();
    // Followups count by the liveness rule `health` and `context` use: a row whose session or
    // process is gone, or that outlived the TTL, is not open work.
    let (pending_proposals, open_followups) = match &view.state {
        Some(state) => (
            proposals::list(state, true)?,
            view::live_followups(Some(state), &view.proc, config.followup_ttl_days, now)?.len()
                as i64,
        ),
        None => (Vec::new(), 0),
    };
    let metrics = Metrics::for_vault(&opts.state_path, &opts.vault_path);
    let metrics_conn = metrics.as_ref().and_then(Metrics::open_read_only);
    let usage = match &metrics_conn {
        Some(conn) => metrics::summary(conn, now, NOTE_LEN)?,
        None => UsageSummary::default(),
    };
    let read: HashSet<String> = match &metrics_conn {
        Some(conn) => metrics::read_paths(conn)?.into_iter().collect(),
        None => HashSet::new(),
    };
    let coldest_notes = match view.search() {
        Ok(conn) => coldest(conn, &read)?,
        Err(_) => Vec::new(),
    };
    let recent_reasons = match &view.state {
        Some(state) => marks::cached_reasons(state, now as i64 - REASON_DAYS * 86_400)?
            .into_iter()
            .rev()
            .take(REASON_LEN)
            .map(|m| ReasonLine {
                when: sb_core::record::utc(m.at),
                repository: m.repository,
                reason: m.subject,
                commit: m.commit,
                vault_commit: m.vault_commit,
            })
            .collect(),
        None => Vec::new(),
    };
    let recent_commits = commits(&core, &["-n", &LIST_LEN.to_string()])?;
    let approval_anomalies = approval_anomalies(&core)?;
    // Without its records nobody can say that a scheduled audit finished in time.
    let (audits, audits_unread) = match audit::schedule(&opts.state_path) {
        Ok(audits) => (audits, None),
        Err(e) => (Schedule::default(), Some(e.to_string())),
    };
    let report = match live_error {
        Some(e) => Err(e),
        None => health::report(&view, &Settings::from_config(config), None, now),
    };
    let health = match report {
        Ok(report) => HealthCounts {
            available: true,
            verdict: report.verdict,
            errors: report.error_count,
            advisories: report.advisory_count,
            information: report.information_count,
            uncommitted_documents: report
                .errors
                .iter()
                .filter(|f| f.kind == "uncommitted")
                .count(),
            never_checked: report.never_checked,
            top_errors: report.errors.into_iter().take(NOTE_LEN).collect(),
            top_advisories: report.advisories.into_iter().take(NOTE_LEN).collect(),
            unavailable_reason: None,
        },
        Err(e) => HealthCounts {
            unavailable_reason: Some(e.to_string()),
            ..HealthCounts::default()
        },
    };
    let mut report = StatusReport {
        status: "ok",
        attention: Vec::new(),
        versions: Versions {
            release: env!("CARGO_PKG_VERSION_MAJOR").to_owned(),
            sqlite: sqlite.to_owned(),
            git: format!("{}.{}.{}", git.0, git.1, git.2),
            vectors_in_build: sb_search::vectors_enabled(),
        },
        vault: VaultState {
            path: opts.vault_path.display().to_string(),
            state_path: opts.state_path.display().to_string(),
            branch: core.repo().branch().to_owned(),
            settled_at_head: settled.as_deref() == Some(head.as_str()),
            interrupted: view.interrupted,
            head,
            settled,
        },
        index,
        graph,
        vectors,
        pending_proposals,
        open_followups,
        usage,
        coldest_notes,
        recent_commits,
        approval_anomalies,
        recent_reasons,
        health,
        audits,
        audits_unread,
        doc_limits: DocLimits::from_config(config),
    };
    report.attention = attention(&report, now);
    Ok(report)
}

/// The first `n` characters of `text`, never splitting one.
fn prefix(text: &str, n: usize) -> &str {
    text.char_indices()
        .nth(n)
        .map_or(text, |(at, _)| &text[..at])
}

fn short(text: &str) -> &str {
    prefix(text, 12)
}

/// Documents by area, `Projects 117, Devices 64`: the largest area first.
pub fn by_area(documents: &BTreeMap<String, usize>) -> String {
    let mut areas: Vec<(&String, &usize)> = documents.iter().collect();
    areas.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let areas: Vec<String> = areas
        .iter()
        .map(|(area, n)| format!("{area} {n}"))
        .collect();
    areas.join(", ")
}

/// The report as a short human-readable summary.
pub fn render_text(r: &StatusReport) -> String {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    line(format!(
        "second-brain release {}  (SQLite {}, Git {}, vectors {})",
        r.versions.release,
        r.versions.sqlite,
        r.versions.git,
        if r.versions.vectors_in_build {
            "built in"
        } else {
            "not built"
        }
    ));
    line(format!(
        "Vault   {} on {} at {}{}",
        r.vault.path,
        r.vault.branch,
        short(&r.vault.head),
        if r.vault.interrupted {
            "  (unsettled: run `second-brain recover`)"
        } else {
            ""
        }
    ));
    for reason in &r.attention {
        line(format!("Attention {reason}"));
    }
    line(format!(
        "Index   {}",
        if !r.index.index_ready {
            "not built (run `second-brain index`)".to_owned()
        } else {
            format!(
                "generation {} at {}{}",
                r.index.index_generation,
                short(&r.index.indexed_commit),
                if r.index.index_stale { "  (stale)" } else { "" }
            )
        }
    ));
    if let Some(g) = &r.graph {
        line(format!(
            "Graph   {} nodes, {} edges, {} orphan notes, {} broken links",
            g.nodes, g.edges, g.orphan_notes, g.broken_links
        ));
    }
    if r.vectors.present {
        line(format!(
            "Vectors {}/{} chunks ({:.0}%) for {}",
            r.vectors.embedded_chunks,
            r.vectors.total_chunks,
            r.vectors.coverage * 100.0,
            r.vectors.model.as_deref().unwrap_or("no active model")
        ));
    }
    line(format!(
        "Governance {} pending proposals, {} open followups",
        r.pending_proposals.len(),
        r.open_followups
    ));
    for p in &r.pending_proposals {
        line(format!(
            "  {}  {}",
            proposals::escape_controls(&p.request_id),
            proposals::escape_controls(&p.paths.join(", "))
        ));
    }
    if r.health.available {
        line(format!(
            "Health  {}, {} advisories, {} informational",
            r.health.verdict, r.health.advisories, r.health.information
        ));
        if !r.health.never_checked.is_empty() {
            line(format!(
                "  never checked: {}",
                by_area(&r.health.never_checked)
            ));
        }
    } else {
        line(format!(
            "Health  unavailable: {}",
            r.health.unavailable_reason.as_deref().unwrap_or("unknown")
        ));
    }
    line(format!(
        "Usage   {} calls in 7 days, {} in 30 days{}",
        r.usage.calls_7d,
        r.usage.calls_30d,
        if r.usage.dropped_events > 0 {
            format!(", {} dropped events", r.usage.dropped_events)
        } else {
            String::new()
        }
    ));
    for u in r.usage.last_7d.iter().take(8) {
        line(format!(
            "  {:<12} {:<10} {:<14} {} ok, {} refused, {} errors",
            u.client, u.transport, u.tool, u.ok, u.refused, u.errors
        ));
    }
    for o in r.usage.outcomes_7d.iter().take(8) {
        line(format!(
            "  {:<12} {:<10} {}{}{}",
            o.tool,
            o.outcome,
            o.calls,
            if o.code.is_empty() { "" } else { "  " },
            o.code
        ));
    }
    if let Some(started) = &r.audits.last_started {
        line(format!(
            "Audits  last scheduled {} ({}), last finished {}",
            prefix(started, 10),
            r.audits.last_status.map_or("unknown", |s| s.as_str()),
            r.audits
                .last_finished
                .as_deref()
                .map_or("never", |at| prefix(at, 10))
        ));
    }
    if !r.usage.top_read.is_empty() {
        line("Top read".to_owned());
        for n in &r.usage.top_read {
            line(format!("  {:>4}  {}", n.reads, n.path));
        }
    }
    if !r.coldest_notes.is_empty() {
        line("Never read".to_owned());
        for n in &r.coldest_notes {
            line(format!("  {}", n.path));
        }
    }
    line("Recent commits".to_owned());
    for c in &r.recent_commits {
        let approved = c
            .approved
            .as_deref()
            .map(|a| format!("  [approved: {a}]"))
            .unwrap_or_default();
        line(format!(
            "  {}  {:<5}  {}{}",
            c.short,
            proposals::escape_controls(&c.author),
            proposals::escape_controls(&c.subject),
            proposals::escape_controls(&approved)
        ));
    }
    if !r.approval_anomalies.is_empty() {
        line(format!(
            "Approval anomalies: {}",
            r.approval_anomalies.join(", ")
        ));
    }
    if !r.recent_reasons.is_empty() {
        line(format!(
            "Reasons given instead of a record ({REASON_DAYS} days)"
        ));
        for reason in &r.recent_reasons {
            line(format!(
                "  {}  {}  {}",
                prefix(&reason.when, 10),
                proposals::escape_controls(&reason.repository),
                proposals::escape_controls(&reason.reason)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a Core commit whose trailers leave the approval open is an anomaly; the form earlier
    /// builds wrote is not one.
    #[test]
    fn an_approval_is_explained_by_its_trailers() {
        let commit = |author: &str, approved: Option<&str>, id: Option<&str>| CommitLine {
            commit: "c".repeat(40),
            short: "cccccccccccc".into(),
            time: 0,
            author: author.into(),
            subject: "Change a rule".into(),
            approved: approved.map(Into::into),
            proposal_id: id.map(Into::into),
        };
        for (author, approved, id, anomaly) in [
            ("core", None, None, false),
            ("core", Some("ui"), Some("req"), false),
            ("core", Some("tty"), None, true),
            ("core", None, Some("req"), true),
            (
                "core",
                Some("System/rules/shared.md:rule_change"),
                None,
                false,
            ),
            ("core", Some("System/rules/shared.md:nonsense"), None, true),
            ("human", Some("tty"), None, false),
        ] {
            assert_eq!(
                unexplained_approval(&commit(author, approved, id)),
                anomaly,
                "{author} {approved:?} {id:?}"
            );
        }
    }

    #[test]
    fn vector_coverage_counts_only_body_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage {
            state_path: dir.path().to_owned(),
            vault_id: "00000000-0000-4000-8000-000000000001".to_owned(),
        };
        let search = storage.open(Db::Search).unwrap();
        search
            .execute(
                "INSERT INTO notes(id, path, folder, stem, title, role, area, scope, standing, \
                 summary, char_count, signature, revision, mtime_ns, ctime_ns, size) \
                 VALUES (1, 'Notes/a.md', 'Notes', 'a', 'A', 'note', 'Notes', 'Notes', 'active', \
                 'Summary.', 10, 'sig', 'rev', 0, 0, 10)",
                [],
            )
            .unwrap();
        search
            .execute(
                "INSERT INTO chunks(note_id, ord, breadcrumb, level, start_line, end_line, chunk_hash, text) \
                 VALUES (1, 0, 'frontmatter', 0, 1, 3, 'fm-hash', 'status: active'), \
                        (1, 1, 'A', 1, 4, 8, 'body-hash', 'Body text.')",
                [],
            )
            .unwrap();
        let vectors = storage.open(Db::Vectors).unwrap();
        vectors
            .execute(
                "INSERT INTO meta(key, value) VALUES ('active_model', 'synthetic-384'), \
                 ('active_dim', '1')",
                [],
            )
            .unwrap();
        vectors
            .execute(
                "INSERT INTO vec_chunks(chunk_hash, embed_model, embed_dim, embedding) \
                 VALUES ('body-hash', 'synthetic-384', 1, X'00000000')",
                [],
            )
            .unwrap();
        let cov = vector_coverage(&storage, Some(&search));
        assert!(cov.present);
        assert_eq!((cov.embedded_chunks, cov.total_chunks), (1, 1));
        assert!((cov.coverage - 1.0).abs() < f64::EPSILON);

        // The same row is no coverage once the active model has another dimension, or none
        // on record: no query vector could be scored against it.
        vectors
            .execute("UPDATE meta SET value = '2' WHERE key = 'active_dim'", [])
            .unwrap();
        let cov = vector_coverage(&storage, Some(&search));
        assert_eq!((cov.embedded_chunks, cov.total_chunks), (0, 1));
        assert_eq!(cov.model.as_deref(), Some("synthetic-384"));
        vectors
            .execute("DELETE FROM meta WHERE key = 'active_dim'", [])
            .unwrap();
        let cov = vector_coverage(&storage, Some(&search));
        assert_eq!((cov.embedded_chunks, cov.total_chunks), (0, 1));
    }
}
