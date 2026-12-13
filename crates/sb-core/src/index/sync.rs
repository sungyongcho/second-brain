//! The synchronous `search.sqlite` projection: full in-place rebuild and incremental sync.
//!
//! Both write the same rows from the same [`Snapshot`] through one projection, inside one
//! `BEGIN IMMEDIATE` transaction, with `INSERT ... ON CONFLICT(path) DO UPDATE` (never
//! `INSERT OR REPLACE`) so the FTS triggers stay exact. An incremental sync updates the paths it
//! is given plus every row the change reaches: notes linking to a changed path (incoming edges,
//! so a link to a missing target resolves when the target appears), the parent plan of a changed
//! slice (its `standing` flips when its last slice finishes, with or without a link from the
//! plan), and any note whose persisted findings or standing no longer match the corpus. A note's
//! evidence records come from its own bytes alone, so they follow the note. After a
//! sync the index equals a rebuild of the same snapshot, row for row (ids aside). That holds
//! for rows one build projected: an index that holds rows another build projected is rebuilt
//! ([`PROJECTION_VERSION`]).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value as Json, json};

use super::chunker::{self, Chunk};
use super::snapshot::Snapshot;
use crate::documents::anchors;
use crate::documents::links::{self, Reason};
use crate::documents::lint;
use crate::documents::paragraphs::{ParagraphHash, paragraph_hashes};
use crate::documents::text::split;
use crate::documents::yaml::Value;
use crate::documents::{Code, Document, Effect, Problem, Twin};
use crate::evidence::{self, Record};
use crate::git::{GitError, Repo};
use crate::plan_gate::{order, states};
use crate::storage::{StorageError, vault_id, with_immediate_tx};

/// The most characters of a lead kept as a note's summary.
pub const SUMMARY_CHARS: usize = 300;

/// The version of the projection: of what [`project`] derives from a document's bytes. A sync
/// projects a path again only when its file, a link target, its findings or its standing
/// changed, so raise this whenever the same bytes project to other rows: an index would
/// otherwise keep the rows an earlier build wrote.
///
/// Every write stamps the index with this version and with the `index_generation` it wrote
/// (`meta.projection_version`, `meta.projection_generation`). An index whose stamp names
/// another version, or another generation than its own, holds rows another build projected,
/// and is rebuilt instead of synced ([`super::refresh`]). Release 1 stamps nothing and raises
/// `index_generation` on every write: an index it built, or wrote into since, is rebuilt.
pub const PROJECTION_VERSION: &str = "7";

/// Why the index was not updated.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Git(#[from] GitError),
}

impl From<rusqlite::Error> for IndexError {
    fn from(e: rusqlite::Error) -> IndexError {
        IndexError::Storage(e.into())
    }
}

/// What an index update did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexReport {
    pub generation: i64,
    pub indexed_commit: String,
    pub upserted: Vec<String>,
    pub removed: Vec<String>,
    pub rebuilt: bool,
}

/// One persisted finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindingRow {
    pub severity: &'static str,
    pub code: String,
    pub detail: String,
    pub next_step: String,
}

/// One persisted edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeRow {
    pub ordinal: usize,
    pub place: Option<String>,
    pub line: usize,
    pub target: String,
    pub anchor: Option<String>,
    pub embed: bool,
    pub target_path: Option<String>,
    pub resolved_path: Option<String>,
    pub reason: Option<&'static str>,
    pub anchor_valid: bool,
}

/// The `notes` row of a document.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteRow {
    pub path: String,
    pub folder: String,
    pub stem: String,
    pub title: String,
    pub role: &'static str,
    pub area: String,
    pub scope: String,
    pub standing: &'static str,
    pub summary: String,
    pub aliases_text: String,
    pub tags_text: String,
    pub frontmatter_json: String,
    pub verified_at: Option<String>,
    pub char_count: usize,
    pub signature: String,
    pub revision: String,
    pub head_revision: Option<String>,
    pub committed_at: Option<f64>,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub size: u64,
}

/// Every row one document projects to.
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    pub note: NoteRow,
    /// (Source line, Unicode scalar offset) for each heading, followed by the end of the source.
    pub heading_offsets: Vec<(usize, usize)>,
    pub chunks: Vec<Chunk>,
    pub tags: Vec<String>,
    pub edges: Vec<EdgeRow>,
    pub findings: Vec<FindingRow>,
    pub paragraphs: Vec<ParagraphHash>,
    /// The valid records of the document's `sb-evidence` blocks, each with its line.
    pub evidence: Vec<(usize, Record)>,
}

/// The next step persisted with a finding.
pub fn finding_next_step(problem: &Problem) -> &'static str {
    match problem.code {
        Code::Unreadable => {
            "Ask the principal to make the file a regular, readable file, then index again."
        }
        Code::LinkUnresolved => {
            "Point the link at an existing document with its full Vault path, or create the target."
        }
        Code::SizeExceeded => "Split the document by responsibility or move history into logs/.",
        Code::LeadMissing | Code::LeadTooLong => {
            "Write one lead paragraph of at most 300 characters right under the title."
        }
        Code::MarkdownLink => "Write the link as a full-path wikilink.",
        Code::BrokenAnchor => {
            "Point the anchor at a heading or ^block-id the target has, add it to the target, or \
             drop the anchor."
        }
        // What heals depends on where the two spellings are. Moving one onto the other with
        // Git is right for a rename that is not recorded, and drops a text when Git holds both.
        Code::PathCaseCollision => match Twin::of(&problem.detail) {
            Twin::BothListed => {
                "Rename one of the two with the principal, so that no two names differ only by \
                 case."
            }
            Twin::NotRecorded => {
                "The name was changed outside Core. Ask the principal to rename it back, or to \
                 record the change in Git: `git mv <old> <new>` and a commit for a file; for a \
                 folder, through another name (`git mv <old> <other>`, `git mv <other> <new>`, \
                 commit). A project's folder is its slug in lower case: rename that one back."
            }
            Twin::BothInGit => {
                "Ask the principal to give the first, the one the work tree lists, another name \
                 in Git and to check both out: `git mv <first> <another name>`, `git checkout -- \
                 <second> <another name>`, commit. Never `git mv` one onto the other here: that \
                 keeps one text and drops the other from the tree."
            }
        },
        c if c.is_gate() => "Repair the plan or slice as the plan rules say, then write it again.",
        _ => "Fix the problem the detail names and write the document again.",
    }
}

fn severity(effect: Effect) -> &'static str {
    match effect {
        Effect::Reject => "reject",
        Effect::Block => "block",
        Effect::Report => "advisory",
    }
}

fn finding_row(p: &Problem) -> FindingRow {
    FindingRow {
        severity: severity(p.effect()),
        code: p.code.as_str().to_owned(),
        detail: p.detail.clone(),
        next_step: finding_next_step(p).to_owned(),
    }
}

/// The standing plan-gate findings of the corpus, by path.
pub fn gate_findings(snap: &Snapshot) -> BTreeMap<String, Vec<Problem>> {
    let docs = states::inputs(&snap.corpus.readings);
    let mut found: BTreeMap<String, Vec<Problem>> = BTreeMap::new();
    for p in order::judge(&docs, &docs, &BTreeSet::new(), &BTreeMap::new()) {
        found.entry(p.path.clone()).or_default().push(p);
    }
    found
}

fn findings_of(
    snap: &Snapshot,
    gate: &BTreeMap<String, Vec<Problem>>,
    path: &str,
) -> Vec<FindingRow> {
    let mut rows: Vec<FindingRow> = Vec::new();
    for p in snap
        .corpus
        .problems
        .get(path)
        .into_iter()
        .flatten()
        .chain(gate.get(path).into_iter().flatten())
    {
        let row = finding_row(p);
        if !rows.contains(&row) {
            rows.push(row);
        }
    }
    rows
}

/// A note's standing: a plan is finished when it has slices and all are finished; a slice is
/// finished when completed or cancelled; anything else is active.
pub fn standing_of(snap: &Snapshot, doc: &Document) -> &'static str {
    snap.corpus.standing(doc).as_str()
}

fn items(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Str(s)) => s
            .split([',', ' '])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::Seq(values)) => values
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.trim().to_owned()),
                Value::Int(i) => Some(i.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn heading_offsets(doc: &Document) -> Vec<(usize, usize)> {
    let mut offsets = Vec::with_capacity(doc.body.headings.len() + 1);
    let (mut byte, mut chars) = (0, 0);
    for heading in &doc.body.headings {
        chars += doc.text[byte..heading.start].chars().count();
        offsets.push((heading.line, chars));
        byte = heading.start;
    }
    let end_line = doc.body.lines.last().map_or(1, |l| l.number + 1);
    offsets.push((end_line, chars + doc.text[byte..].chars().count()));
    offsets
}

/// The rows of one admitted document; `None` for anything else.
pub fn project(
    snap: &Snapshot,
    gate: &BTreeMap<String, Vec<Problem>>,
    path: &str,
    committed_at: Option<i64>,
) -> Option<Projection> {
    if !snap.corpus.admitted(path) {
        return None;
    }
    let doc = snap.corpus.reading(path)?.document()?;
    let file = snap.files.get(path)?;
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = name.strip_suffix(".md").unwrap_or(name).to_owned();
    let title = doc
        .body
        .title()
        .map(|h| h.text.clone())
        .unwrap_or_else(|| stem.clone());
    let summary: String = lint::lead(doc)
        .unwrap_or_default()
        .chars()
        .take(SUMMARY_CHARS)
        .collect();
    let mut tags: Vec<String> = items(doc.field("tags"))
        .into_iter()
        .map(|t| t.trim_start_matches('#').to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    tags.sort();
    tags.dedup();
    let aliases = items(doc.field("aliases"));
    let verified_at = match doc.field("verified") {
        Some(Value::Str(s)) => Some(s.clone()),
        Some(v @ (Value::Date(_) | Value::DateTime(_))) => match v.to_json() {
            Json::String(s) => Some(s),
            other => Some(other.to_string()),
        },
        _ => None,
    };
    let edges = links::edges(path, &doc.occurrences, snap.corpus.names())
        .into_iter()
        .map(|e| {
            let resolved = e.resolved().map(str::to_owned);
            let valid = e
                .anchor
                .as_deref()
                .is_none_or(|a| anchors::anchor_valid(&snap.corpus, doc, resolved.as_deref(), a));
            EdgeRow {
                ordinal: e.ordinal,
                place: e.place.clone(),
                line: e.line.max(1),
                target: e.target.clone().unwrap_or_default(),
                anchor: e.anchor.clone(),
                embed: e.embed,
                target_path: e.path.clone(),
                resolved_path: resolved,
                reason: e.reason.map(Reason::as_str),
                anchor_valid: valid,
            }
        })
        .collect();
    let at = split(&doc.text);
    Some(Projection {
        note: NoteRow {
            path: path.to_owned(),
            folder: folder.to_owned(),
            stem,
            title,
            role: doc.role().as_str(),
            area: doc
                .place
                .area()
                .map_or_else(|| "root".to_owned(), |a| a.as_str().to_owned()),
            scope: doc.place.scope(),
            standing: standing_of(snap, doc),
            summary,
            aliases_text: aliases.join(" "),
            tags_text: tags.join(" "),
            frontmatter_json: doc.header.to_json().to_string(),
            verified_at,
            char_count: doc.chars(),
            signature: file.stat.signature(),
            revision: file.revision.clone(),
            head_revision: file.head_revision.clone(),
            committed_at: committed_at.map(|t| t as f64),
            mtime_ns: file.stat.mtime_ns,
            ctime_ns: file.stat.ctime_ns,
            size: file.stat.size,
        },
        heading_offsets: heading_offsets(doc),
        chunks: chunker::chunk_with(&doc.text, at, &doc.body.headings),
        tags,
        edges,
        findings: findings_of(snap, gate, path),
        paragraphs: paragraph_hashes(doc),
        evidence: doc.evidence.records.clone(),
    })
}

/// The walk and corpus facts that are not notes: hidden entries, skipped entries, documents the
/// judge rejects, every file that is not a document (`others`: link targets such as `.base`
/// files and attachments) and every path outside the layout with its problem (`outside`:
/// `outside_layout` or `path_syntax`). A live read and an incremental index compare these
/// sets with the walk, so adding or removing any such file is a change.
/// The existing-document ceiling also triggers a refresh when configured size findings change.
pub fn survey_json(snap: &Snapshot) -> Json {
    let rejected: BTreeMap<&str, Vec<&str>> = snap
        .corpus
        .readings
        .keys()
        .filter(|p| !snap.corpus.admitted(p))
        .map(|p| {
            let codes: Vec<&str> = snap
                .corpus
                .problems
                .get(p)
                .into_iter()
                .flatten()
                .filter(|x| x.effect() == Effect::Reject)
                .map(|x| x.code.as_str())
                .collect();
            (p.as_str(), codes)
        })
        .collect();
    let skipped: BTreeMap<&str, &str> = snap
        .survey
        .skipped
        .iter()
        .map(|(p, w)| (p.as_str(), w.as_str()))
        .collect();
    // The stat signature of every document the index does not hold (rejected or unreadable),
    // so a live read notices the moment one is repaired.
    let unindexed: BTreeMap<&str, String> = snap
        .survey
        .files
        .iter()
        .filter(|(p, _)| {
            crate::documents::place(p)
                .is_ok_and(|pl| pl.kind == crate::documents::FileKind::Document)
                && !snap.corpus.admitted(p)
        })
        .map(|(p, stat)| (p.as_str(), stat.signature()))
        .collect();
    json!({
        "existing_doc_ceiling": snap.corpus.rules.size_limits().existing_max,
        "directories": snap.survey.directories,
        "hidden": snap.survey.hidden,
        "skipped": skipped,
        "rejected": rejected,
        "unindexed": unindexed,
        "others": snap.corpus.others.keys().collect::<Vec<_>>(),
        "outside": snap
            .corpus
            .outside
            .iter()
            .map(|(p, problem)| {
                (
                    p.as_str(),
                    json!({"code": problem.code.as_str(), "detail": problem.detail}),
                )
            })
            .collect::<BTreeMap<_, _>>(),
    })
}

fn set_meta(tx: &Transaction<'_>, key: &str, value: &str) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map(|_| ())
}

/// A meta value of `search.sqlite`.
pub fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
}

/// Whether this build's projection wrote every row of the index: its stamp names
/// [`PROJECTION_VERSION`] and the index's own generation (read in one statement, so a write
/// landing meanwhile never tears the answer).
pub fn projection_current(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM meta v, meta p, meta g \
             WHERE v.key = 'projection_version' AND v.value = ?1 \
               AND p.key = 'projection_generation' AND g.key = 'index_generation' \
               AND p.value = g.value)",
        [PROJECTION_VERSION],
        |r| r.get(0),
    )
}

/// Stamps the index: this build's projection wrote every row up to `generation`.
fn stamp(tx: &Transaction<'_>, generation: i64) -> rusqlite::Result<()> {
    set_meta(tx, "projection_version", PROJECTION_VERSION)?;
    set_meta(tx, "projection_generation", &generation.to_string())
}

fn write_projection(tx: &Transaction<'_>, p: &Projection) -> rusqlite::Result<()> {
    set_meta(
        tx,
        &format!("heading_offsets:{}", p.note.path),
        &json!(p.heading_offsets).to_string(),
    )?;
    let n = &p.note;
    tx.execute(
        "INSERT INTO notes(path, folder, stem, title, role, area, scope, standing, summary, \
             aliases_text, tags_text, frontmatter_json, verified_at, char_count, signature, \
             revision, head_revision, committed_at, mtime_ns, ctime_ns, size) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
             ?19, ?20, ?21) \
         ON CONFLICT(path) DO UPDATE SET folder = excluded.folder, stem = excluded.stem, \
             title = excluded.title, role = excluded.role, area = excluded.area, \
             scope = excluded.scope, standing = excluded.standing, summary = excluded.summary, \
             aliases_text = excluded.aliases_text, tags_text = excluded.tags_text, \
             frontmatter_json = excluded.frontmatter_json, verified_at = excluded.verified_at, \
             char_count = excluded.char_count, signature = excluded.signature, \
             revision = excluded.revision, head_revision = excluded.head_revision, \
             committed_at = excluded.committed_at, mtime_ns = excluded.mtime_ns, \
             ctime_ns = excluded.ctime_ns, size = excluded.size, \
             indexed_at = unixepoch('subsec')",
        params![
            n.path,
            n.folder,
            n.stem,
            n.title,
            n.role,
            n.area,
            n.scope,
            n.standing,
            n.summary,
            n.aliases_text,
            n.tags_text,
            n.frontmatter_json,
            n.verified_at,
            n.char_count as i64,
            n.signature,
            n.revision,
            n.head_revision,
            n.committed_at,
            n.mtime_ns,
            n.ctime_ns,
            n.size as i64,
        ],
    )?;
    let id: i64 = tx.query_row("SELECT id FROM notes WHERE path = ?1", [&n.path], |r| {
        r.get(0)
    })?;
    for table in ["chunks", "tags", "note_findings", "note_paragraphs"] {
        tx.execute(&format!("DELETE FROM {table} WHERE note_id = ?1"), [id])?;
    }
    tx.execute("DELETE FROM edges WHERE source = ?1", [&n.path])?;
    for c in &p.chunks {
        tx.execute(
            "INSERT INTO chunks(note_id, ord, breadcrumb, level, start_line, end_line, text, \
                 chunk_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                c.ord as i64,
                c.breadcrumb,
                c.level as i64,
                c.start_line as i64,
                c.end_line as i64,
                c.text,
                c.chunk_hash
            ],
        )?;
    }
    for t in &p.tags {
        tx.execute(
            "INSERT INTO tags(note_id, tag) VALUES (?1, ?2)",
            params![id, t],
        )?;
    }
    for e in &p.edges {
        tx.execute(
            "INSERT INTO edges(source, ordinal, place, line, target, anchor, embed, target_path, \
                 resolved_path, reason, anchor_valid) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                n.path,
                e.ordinal as i64,
                e.place,
                e.line as i64,
                e.target,
                e.anchor,
                e.embed as i64,
                e.target_path,
                e.resolved_path,
                e.reason,
                e.anchor_valid as i64
            ],
        )?;
    }
    for (ord, f) in p.findings.iter().enumerate() {
        tx.execute(
            "INSERT INTO note_findings(note_id, ord, severity, code, detail, next_step) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, ord as i64, f.severity, f.code, f.detail, f.next_step],
        )?;
    }
    for h in &p.paragraphs {
        tx.execute(
            "INSERT INTO note_paragraphs(note_id, ord, para_hash, start_line) \
             VALUES (?1, ?2, ?3, ?4)",
            params![id, h.ord as i64, h.hash, h.start_line as i64],
        )?;
    }
    evidence::store(tx, id, &p.evidence)?;
    Ok(())
}

fn finish(tx: &Transaction<'_>, snap: &Snapshot) -> rusqlite::Result<i64> {
    let generation: i64 = meta(tx, "index_generation")?
        .and_then(|g| g.parse().ok())
        .unwrap_or(0)
        + 1;
    set_meta(tx, "index_generation", &generation.to_string())?;
    set_meta(tx, "indexed_commit", &snap.head)?;
    set_meta(tx, "survey_json", &survey_json(snap).to_string())?;
    Ok(generation)
}

fn admitted_paths(snap: &Snapshot) -> BTreeSet<String> {
    snap.corpus
        .readings
        .keys()
        .filter(|p| snap.corpus.admitted(p) && snap.files.contains_key(*p))
        .cloned()
        .collect()
}

/// Rebuilds every row in place, inside one transaction, with a fresh `index_epoch` and this
/// build's projection stamp.
pub fn rebuild(
    conn: &mut Connection,
    snap: &Snapshot,
    repo: &Repo,
) -> Result<IndexReport, IndexError> {
    let paths = admitted_paths(snap);
    let committed = repo.committed_at(&snap.head, None)?;
    let gate = gate_findings(snap);
    let epoch = vault_id::new_uuid()?;
    let report = with_immediate_tx(conn, |tx| {
        tx.execute("DELETE FROM notes", [])?;
        tx.execute("DELETE FROM meta WHERE key GLOB 'heading_offsets:*'", [])?;
        let mut upserted = Vec::new();
        for path in &paths {
            if let Some(p) = project(snap, &gate, path, committed.get(path).copied()) {
                write_projection(tx, &p)?;
                upserted.push(path.clone());
            }
        }
        set_meta(tx, "index_epoch", &epoch)?;
        let generation = finish(tx, snap)?;
        stamp(tx, generation)?;
        Ok(IndexReport {
            generation,
            indexed_commit: snap.head.clone(),
            upserted,
            removed: Vec::new(),
            rebuilt: true,
        })
    })?;
    Ok(report)
}

struct Stored {
    signature: String,
    revision: String,
    head_revision: Option<String>,
    standing: String,
    findings: Vec<FindingRow>,
}

fn stored(conn: &Connection) -> rusqlite::Result<BTreeMap<String, Stored>> {
    let mut found: BTreeMap<String, Stored> = BTreeMap::new();
    let mut stmt =
        conn.prepare("SELECT path, signature, revision, head_revision, standing FROM notes")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            Stored {
                signature: r.get(1)?,
                revision: r.get(2)?,
                head_revision: r.get(3)?,
                standing: r.get(4)?,
                findings: Vec::new(),
            },
        ))
    })?;
    for row in rows {
        let (path, s) = row?;
        found.insert(path, s);
    }
    let mut stmt = conn.prepare(
        "SELECT n.path, f.severity, f.code, f.detail, f.next_step FROM note_findings f \
         JOIN notes n ON n.id = f.note_id ORDER BY n.path, f.ord",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    for row in rows {
        let (path, sev, code, detail, next_step) = row?;
        if let Some(s) = found.get_mut(&path) {
            s.findings.push(FindingRow {
                severity: match sev.as_str() {
                    "reject" => "reject",
                    "block" => "block",
                    _ => "advisory",
                },
                code,
                detail,
                next_step,
            });
        }
    }
    Ok(found)
}

/// The paths whose working-tree state differs from the index: new, removed, or with another
/// stat signature, revision or `head_revision`.
pub fn dirty_paths(conn: &Connection, snap: &Snapshot) -> Result<BTreeSet<String>, IndexError> {
    let stored = stored(conn)?;
    let admitted = admitted_paths(snap);
    let mut dirty: BTreeSet<String> = stored
        .keys()
        .filter(|p| !admitted.contains(*p))
        .cloned()
        .collect();
    for path in &admitted {
        let file = &snap.files[path];
        match stored.get(path) {
            Some(s)
                if s.signature == file.stat.signature()
                    && s.revision == file.revision
                    && s.head_revision == file.head_revision => {}
            _ => {
                dirty.insert(path.clone());
            }
        }
    }
    Ok(dirty)
}

/// Updates the given paths and every row they reach, in one transaction. The projection stamp
/// moves on with the generation only on an index this build's projection wrote.
pub fn sync_paths(
    conn: &mut Connection,
    snap: &Snapshot,
    repo: &Repo,
    changed: &BTreeSet<String>,
) -> Result<IndexReport, IndexError> {
    let gate = gate_findings(snap);
    let stored = stored(conn)?;
    let admitted = admitted_paths(snap);
    let mut affected: BTreeSet<String> = changed.clone();
    // Notes whose links reach a changed path, as indexed and as the corpus now reads them.
    {
        let mut stmt = conn.prepare("SELECT DISTINCT source FROM edges WHERE target_path = ?1")?;
        for path in changed {
            for source in stmt.query_map([path], |r| r.get::<_, String>(0))? {
                affected.insert(source?);
            }
        }
    }
    for path in &admitted {
        if let Some(doc) = snap.corpus.reading(path).and_then(|r| r.document())
            && links::targets(&doc.occurrences)
                .iter()
                .any(|t| changed.contains(t))
        {
            affected.insert(path.clone());
        }
    }
    // The parent plan of each changed slice.
    affected.extend(changed.iter().filter_map(|path| states::parent_plan(path)));
    // Rows that no longer match the corpus: new, gone, or with other findings or standing.
    for path in stored.keys() {
        if !admitted.contains(path) {
            affected.insert(path.clone());
        }
    }
    for path in &admitted {
        match stored.get(path) {
            None => {
                affected.insert(path.clone());
            }
            Some(s) => {
                let doc = snap.corpus.reading(path).and_then(|r| r.document());
                let standing = doc.map(|d| standing_of(snap, d)).unwrap_or("active");
                if s.standing != standing || s.findings != findings_of(snap, &gate, path) {
                    affected.insert(path.clone());
                }
            }
        }
    }
    let present: BTreeSet<String> = affected.intersection(&admitted).cloned().collect();
    let committed = repo.committed_at(&snap.head, Some(&present))?;
    let report = with_immediate_tx(conn, |tx| {
        let projected = projection_current(tx)?;
        let mut upserted = Vec::new();
        let mut removed = Vec::new();
        for path in &affected {
            match project(snap, &gate, path, committed.get(path).copied()) {
                Some(p) => {
                    write_projection(tx, &p)?;
                    upserted.push(path.clone());
                }
                None => {
                    if tx.execute("DELETE FROM notes WHERE path = ?1", [path])? > 0 {
                        tx.execute(
                            "DELETE FROM meta WHERE key = ?1",
                            [format!("heading_offsets:{path}")],
                        )?;
                        removed.push(path.clone());
                    }
                }
            }
        }
        let generation = finish(tx, snap)?;
        if projected {
            stamp(tx, generation)?;
        }
        Ok(IndexReport {
            generation,
            indexed_commit: snap.head.clone(),
            upserted,
            removed,
            rebuilt: false,
        })
    })?;
    Ok(report)
}

fn rows(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Json>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
    let found = stmt.query_map([], |r| {
        let mut row = serde_json::Map::new();
        for (i, name) in names.iter().enumerate() {
            let value = match r.get_ref(i)? {
                rusqlite::types::ValueRef::Null => Json::Null,
                rusqlite::types::ValueRef::Integer(n) => json!(n),
                rusqlite::types::ValueRef::Real(f) => json!(f),
                rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                rusqlite::types::ValueRef::Blob(b) => json!(b),
            };
            row.insert(name.clone(), value);
        }
        Ok(Json::Object(row))
    })?;
    found.collect()
}

/// Every logical row of the index, keyed by path rather than row id, for comparing an
/// incremental sync with a rebuild.
pub fn logical_dump(conn: &Connection) -> Result<Json, IndexError> {
    // An index an earlier build created has no evidence table until it is opened for writing.
    let evidence = if evidence::has_table(conn)? {
        rows(
            conn,
            "SELECT n.path, e.ord, e.line, e.key, e.value, e.question, e.kind, e.source, \
            e.valid_from, e.valid_to, e.observed_at, e.resolution, e.resolved_source \
            FROM note_evidence e JOIN notes n ON n.id = e.note_id ORDER BY n.path, e.ord",
        )?
    } else {
        Vec::new()
    };
    Ok(json!({
        "notes": rows(conn, "SELECT path, folder, stem, title, role, area, scope, standing, \
            summary, aliases_text, tags_text, frontmatter_json, verified_at, char_count, \
            signature, revision, head_revision, committed_at, mtime_ns, ctime_ns, size \
            FROM notes ORDER BY path")?,
        "chunks": rows(conn, "SELECT n.path, c.ord, c.breadcrumb, c.level, c.start_line, \
            c.end_line, c.text, c.chunk_hash FROM chunks c JOIN notes n ON n.id = c.note_id \
            ORDER BY n.path, c.ord")?,
        "tags": rows(conn, "SELECT n.path, t.tag FROM tags t JOIN notes n ON n.id = t.note_id \
            ORDER BY n.path, t.tag")?,
        "edges": rows(conn, "SELECT source, ordinal, place, line, target, anchor, embed, \
            target_path, resolved_path, reason, anchor_valid FROM edges \
            ORDER BY source, ordinal")?,
        "findings": rows(conn, "SELECT n.path, f.ord, f.severity, f.code, f.detail, f.next_step \
            FROM note_findings f JOIN notes n ON n.id = f.note_id ORDER BY n.path, f.ord")?,
        "paragraphs": rows(conn, "SELECT n.path, p.ord, p.para_hash, p.start_line \
            FROM note_paragraphs p JOIN notes n ON n.id = p.note_id ORDER BY n.path, p.ord")?,
        "evidence": evidence,
        "fts": rows(conn, "SELECT n.path FROM notes_fts f JOIN notes n ON n.id = f.rowid \
            ORDER BY n.path")?,
        "meta": rows(conn, "SELECT key, value FROM meta WHERE key IN \
            ('indexed_commit', 'survey_json', 'vault_id') OR key GLOB 'heading_offsets:*' ORDER BY key")?,
    }))
}
