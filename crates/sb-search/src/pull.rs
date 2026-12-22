//! Stage 2, `pull_note` (`read` is its alias): one document from the live disk.
//!
//! - Full-note mode (no `section`, no lines): the document up to [`MAX_FULL_BYTES`], its
//!   `revision`, whether that revision is the committed one, and its resolved inbound and
//!   outbound links from the live index. A longer document is cut after its last whole line
//!   within the bound (`truncated: true`), and `end_line` names that line, so a line span from
//!   `end_line + 1` continues it; when a line longer than the bound is cut inside it,
//!   `partial_line` is true and continuation re-reads `end_line` instead.
//! - `section`: a heading breadcrumb (`Server > Setup`, or a trailing part of one such as
//!   `Setup`). The section runs from its heading to the next heading of the same or a higher
//!   level. Several matches refuse with `ambiguous_section` and every matching span. The
//!   breadcrumb `frontmatter`, which `search_vault` reports for the frontmatter chunk, names the
//!   frontmatter lines when no heading has that name.
//! - `start_line`/`end_line`: 1-based, inclusive. A span that runs past the end of the document
//!   returns the lines that exist, and `note` says where it ends; one that starts past the end is
//!   refused.
//! - `revision`: when the disk holds another revision, the pull refuses with `stale` and the
//!   refreshed section spans, so a line span never silently returns shifted lines.
//! - A missing document refuses with `source_not_found`, up to [`CANDIDATES`] nearest indexed
//!   paths (never one picked silently) and a next step.
//! - Map: a full pull of a document longer than [`MAP_MIN_CHARS`] characters carries a
//!   [`NoteMap`] ahead of its text: the lead and an overview section as bounded previews,
//!   and at most [`MAX_MAP_HEADINGS`] headings with their lines. The text itself is unchanged.
//!   [`PullRequest::map`] asks for the map alone (`mode: "map"`, empty `text`) of
//!   a document of any length; with `start_line`/`end_line` it lists the headings that start in
//!   those lines, which is how a long outline is continued or one section is opened.

use std::cell::OnceCell;
use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension};
use sb_core::documents::markdown::{Body, is_blank, parse_body};
use sb_core::documents::text::{read_text, split};
use sb_core::documents::time::Date;
use sb_core::documents::{FileKind, Role, load_header, place, slice_state};
use sb_core::evidence;
use sb_core::index::chunker::FRONTMATTER;
use sb_core::timeline::{self, State};
use sb_core::turn::CoreOptions;
use sb_core::vault::{ReadError, Vault, nearest_paths, revision};
use sb_core::view::{self, QueryError};
use serde::Serialize;

use crate::eligible::{self, IdSet};
use crate::evidence::effective_day;
use crate::search::{SearchError, Section};

/// The most bytes full-note mode returns.
pub const MAX_FULL_BYTES: usize = 64 * 1024;
/// The most pull requests one batch answers.
pub const MAX_BATCH_PULLS: usize = 16;
/// The most text bytes a whole batch returns.
pub const MAX_BATCH_BYTES: usize = MAX_FULL_BYTES;
/// The most candidate paths a missing document gets.
pub const CANDIDATES: usize = 3;
/// A full pull of a document with more characters (Unicode scalar values) than this carries a
/// [`NoteMap`].
pub const MAP_MIN_CHARS: usize = 8_000;
/// The most headings a map lists.
pub const MAX_MAP_HEADINGS: usize = 30;
/// The most characters of one breadcrumb in a map.
pub const MAX_MAP_BREADCRUMB_CHARS: usize = 120;
/// The most characters of one preview in a map.
pub const MAX_MAP_PREVIEW_CHARS: usize = 320;
/// A pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullRequest {
    pub path: String,
    pub revision: Option<String>,
    pub section: Option<String>,
    pub lines: Option<(usize, usize)>,
    pub map: bool,
    pub as_of: Option<Date>,
}

/// A pulled document or part of one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pulled {
    pub path: String,
    pub revision: String,
    /// The disk revision is the one at `HEAD`.
    pub committed: bool,
    /// `full`, `section`, `lines` or `map`.
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breadcrumb: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
    /// The document's map, ahead of the text: on a full pull of a document longer than
    /// [`MAP_MIN_CHARS`] characters, and on every map pull.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map: Option<NoteMap>,
    /// Empty in `map` mode.
    pub text: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// The returned text ends inside `end_line`, rather than at its end.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub partial_line: bool,
    /// How the answer differs from what was asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The links beside the text come from an index that lags the text or the Vault: one added or
    /// removed since is missing or wrong here.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub links_stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound_links: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_links: Option<Vec<String>>,
}

/// Where to read in a long document: bounded previews of its lead and its overview
/// section, and its headings with their lines. Every line number is 1-based and inclusive, and
/// holds for the `revision` the pull reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoteMap {
    /// The lines of the whole document.
    pub total_lines: usize,
    /// The characters (Unicode scalar values) of the whole document.
    pub total_chars: usize,
    /// Dated statements in this disk revision only, not a Vault-wide verdict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub within_note: Option<Box<Picture>>,
    /// The lead, then the overview section, each when the document has it. A map of a line
    /// span leaves them out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previews: Vec<MapPreview>,
    /// At most [`MAX_MAP_HEADINGS`] headings, in document order.
    pub headings: Vec<MapHeading>,
    /// The headings that start in the mapped lines, listed or not.
    pub total_headings: usize,
    /// `headings` leaves some of them out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// The deepest heading level listed, when deeper headings are left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_level: Option<usize>,
    /// The line of the first heading past the listed ones, when the list stopped at
    /// [`MAX_MAP_HEADINGS`]: a map from this line continues it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_line: Option<usize>,
    /// How to list what `headings` leaves out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Picture {
    pub as_of: String,
    pub total: usize,
    pub pending: usize,
    pub records: Vec<Statement>,
    pub next_step: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Statement {
    pub state: State,
    pub line: usize,
    #[serde(flatten)]
    pub record: evidence::Record,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// The start of the lead or overview section, copied from the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MapPreview {
    /// `lead`: the paragraph under the title. `section`: a navigation hint, not a dated claim.
    pub kind: &'static str,
    /// The section's breadcrumb; the lead has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breadcrumb: Option<String>,
    /// The whole lead paragraph or section, heading line included: pull these lines for the
    /// rest when `truncated`.
    pub start_line: usize,
    pub end_line: usize,
    /// At most [`MAX_MAP_PREVIEW_CHARS`] characters, cut after a whole line where one fits.
    pub text: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// One heading of a map. `start_line`/`end_line` are its section's span, as a `section` pull of
/// the breadcrumb returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MapHeading {
    pub breadcrumb: String,
    pub level: usize,
    pub start_line: usize,
    pub end_line: usize,
    /// The breadcrumb is longer than [`MAX_MAP_BREADCRUMB_CHARS`] characters and lost leading
    /// parts, or the end of the heading itself: pull the section by its lines.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shortened: bool,
}

/// A structured refusal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PullRefusal {
    pub code: &'static str,
    pub detail: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<Section>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<Section>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    pub next_step: String,
}

/// What a pull produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullOutcome {
    Pulled(Pulled),
    Refused(PullRefusal),
}

/// One item of a batch pull.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PullBatchItem {
    Ok(Pulled),
    Refused(PullRefusal),
}

/// What a batch pull produced. Item order follows request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PullBatch {
    pub results: Vec<PullBatchItem>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Every heading section of a text: breadcrumb and 1-based inclusive lines, trailing blank
/// lines dropped, in document order.
pub fn sections(text: &str) -> Vec<Section> {
    sections_of(text, &parse_body(text, split(text).body_start()))
}

/// The sections of a parsed body: one for each of its headings, in the same order.
fn sections_of(text: &str, body: &Body) -> Vec<Section> {
    let starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .filter(|&i| i < text.len())
        .collect();
    let line_of_end = |byte: usize| starts.partition_point(|&s| s < byte);
    let line_text = |n: usize| {
        let s = starts[n - 1];
        let e = starts.get(n).map_or(text.len(), |e| e - 1);
        &text[s..e]
    };
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut out = Vec::new();
    for h in &body.headings {
        while stack.last().is_some_and(|(level, _)| *level >= h.level) {
            stack.pop();
        }
        stack.push((h.level, h.text.clone()));
        let mut end = line_of_end(h.section_end).max(h.line);
        while end > h.line && line_text(end).trim().is_empty() {
            end -= 1;
        }
        out.push(Section {
            breadcrumb: stack
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" > "),
            start_line: h.line as i64,
            end_line: end as i64,
        });
    }
    out
}

fn norm_crumb(text: &str) -> String {
    text.split('>')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" > ")
}

/// The sections a breadcrumb names: exact matches, else those it ends, else the same
/// case-insensitively.
pub fn matching_sections(all: &[Section], wanted: &str) -> Vec<Section> {
    let wanted = norm_crumb(wanted);
    if wanted.is_empty() {
        return Vec::new();
    }
    let pass = |fold: bool| -> Vec<Section> {
        let w = if fold {
            wanted.to_lowercase()
        } else {
            wanted.clone()
        };
        let crumb = |s: &Section| {
            if fold {
                s.breadcrumb.to_lowercase()
            } else {
                s.breadcrumb.clone()
            }
        };
        let exact: Vec<Section> = all.iter().filter(|s| crumb(s) == w).cloned().collect();
        if !exact.is_empty() {
            return exact;
        }
        let suffix = format!(" > {w}");
        all.iter()
            .filter(|s| crumb(s).ends_with(&suffix))
            .cloned()
            .collect()
    };
    let found = pass(false);
    if found.is_empty() { pass(true) } else { found }
}

fn lines_of(text: &str, first: usize, last: usize) -> String {
    text.split('\n')
        .skip(first - 1)
        .take(last + 1 - first)
        .collect::<Vec<_>>()
        .join("\n")
}

fn line_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let n = text.split('\n').count();
    if text.ends_with('\n') { n - 1 } else { n }
}

/// At most the first `max` bytes of a text: through its last line break within them, or, when
/// the first line alone is longer, cut on a character boundary.
fn cap_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    match text[..cut].rfind('\n') {
        Some(at) => &text[..=at],
        None => &text[..cut],
    }
}

fn index_strings(conn: &Connection, sql: &str, path: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    stmt.query_map([path], |r| r.get(0))?.collect()
}

/// The candidates for a missing path: the nearest indexed documents, `System` included only
/// when the missing path lies in it.
pub fn candidates(conn: &Connection, missing: &str) -> rusqlite::Result<Vec<String>> {
    let pool: IdSet = eligible::readable(conn, missing.starts_with("System/"))?;
    let mut stmt =
        conn.prepare("SELECT path FROM notes WHERE id IN (SELECT value FROM json_each(?1))")?;
    let paths: Vec<String> = stmt
        .query_map([&pool.json], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(nearest_paths(
        missing,
        paths.iter().map(String::as_str),
        CANDIDATES,
    ))
}

/// The normalized Vault document path a pull names, or why it is not one.
pub fn normalize_path(input: &str) -> Result<String, SearchError> {
    let mut path = input.trim().trim_start_matches('/').to_owned();
    if !path.ends_with(".md") {
        path.push_str(".md");
    }
    match place(&path) {
        Ok(p) if p.kind == FileKind::Document => Ok(path),
        Ok(_) => Err(SearchError::Query(QueryError::InvalidPath(format!(
            "{path} is not a Vault document"
        )))),
        Err(e) => Err(SearchError::Query(QueryError::InvalidPath(format!(
            "{path}: {e}"
        )))),
    }
}

fn validate_selectors(req: &PullRequest) -> Result<(), SearchError> {
    if req.as_of.is_some() && (!req.map || req.lines.is_some()) {
        return Err(SearchError::InvalidRequest(
            "as_of requires a whole-note map".into(),
        ));
    }
    if req.section.is_some() && (req.lines.is_some() || req.map) {
        return Err(SearchError::InvalidRequest(
            "section cannot be combined with map or start_line/end_line".to_owned(),
        ));
    }
    if let Some((first, last)) = req.lines {
        if first == 0 {
            return Err(SearchError::InvalidRequest(
                "start_line must be at least 1".to_owned(),
            ));
        }
        if last < first {
            return Err(SearchError::InvalidRequest(
                "end_line must be at least start_line".to_owned(),
            ));
        }
    }
    Ok(())
}

/// The live repository and the one `HEAD` a batch pins on first use.
struct LiveHead<'a> {
    opts: &'a CoreOptions,
    repo: Option<sb_core::git::Repo>,
    head: Option<String>,
}

impl<'a> LiveHead<'a> {
    fn new(opts: &'a CoreOptions) -> LiveHead<'a> {
        LiveHead {
            opts,
            repo: None,
            head: None,
        }
    }

    fn blob_at(&mut self, path: &str) -> Result<Option<Vec<u8>>, SearchError> {
        if self.repo.is_none() {
            self.repo = Some(
                sb_core::git::Repo::open(&self.opts.vault_path, &self.opts.git_env)
                    .map_err(QueryError::from)?,
            );
        }
        let repo = self.repo.as_ref().expect("the repository opened");
        if self.head.is_none() {
            self.head = Some(repo.head().map_err(QueryError::from)?);
        }
        let head = self.head.as_ref().expect("HEAD was pinned");
        Ok(repo.blob_at(head, path).map_err(QueryError::from)?)
    }
}

/// Correct the committed flag when the live index cannot vouch for this row.
fn correct_committed(
    index: &view::IndexStatus,
    path: &str,
    document: &mut Document,
    head: &mut LiveHead<'_>,
) -> Result<(), SearchError> {
    let fresh_row =
        !index.index_stale && index.index_ready && document.indexed_head_revision.is_some();
    if fresh_row {
        return Ok(());
    }
    document.links_stale = true;
    document.indexed_finished = None;
    let committed = head.blob_at(path)?.map(|bytes| revision(&bytes));
    document.committed = committed.as_deref() == Some(document.revision.as_str());
    Ok(())
}

/// Pulls a document (or part of one) through the live view of the Vault.
pub fn pull_note(opts: &CoreOptions, req: &PullRequest) -> Result<PullOutcome, SearchError> {
    let path = normalize_path(&req.path)?;
    validate_selectors(req)?;
    let view = view::open_live(opts)?;
    let _snapshot = view.read_snapshot()?;
    let vault = Vault::open(&opts.vault_path).map_err(QueryError::from)?;
    let mut loaded = load_document(&vault, view.search.as_ref(), &path)?;
    if let DocumentLoad::Document(document) = &mut loaded {
        let index = view.observed_index()?;
        correct_committed(&index, &path, document, &mut LiveHead::new(opts))?;
    }
    outcome_of(view.search.as_ref(), &path, req, &loaded, false)
}

/// Pulls a batch of documents through one live view of the Vault.
pub fn pull_notes(opts: &CoreOptions, reqs: &[PullRequest]) -> Result<PullBatch, SearchError> {
    validate_batch_len(reqs)?;
    let view = view::open_live(opts)?;
    let _snapshot = view.read_snapshot()?;
    let index = view.observed_index()?;
    let vault = Vault::open(&opts.vault_path).map_err(QueryError::from)?;
    let mut head = LiveHead::new(opts);
    pull_notes_impl(&vault, view.search.as_ref(), reqs, |path, document| {
        correct_committed(&index, path, document, &mut head)
    })
}

fn refusal(code: &'static str, path: &str, detail: String, next_step: &str) -> PullRefusal {
    PullRefusal {
        code,
        detail,
        path: path.to_owned(),
        next_step: next_step.to_owned(),
        ..PullRefusal::default()
    }
}

/// A document's cached disk facts within one batch.
struct Document {
    revision: String,
    text: String,
    body: Box<Body>,
    /// One section for each heading of `body`, in the same order.
    sections: Vec<Section>,
    frontmatter: OnceCell<Option<Section>>,
    committed: bool,
    links_stale: bool,
    indexed_finished: Option<bool>,
    evidence: OnceCell<evidence::Reading>,
    /// The indexed row's `head_revision`; the outer `None` means no row (or no index).
    indexed_head_revision: Option<Option<String>>,
}

impl Document {
    fn historical_source(&self, path: &str) -> Option<bool> {
        // A raw pull can still show a rejected document for repair. It cannot vouch
        // for a dated claim that the document judge would not admit to the index.
        if !self.body.issues.is_empty() || read_text(self.text.as_bytes()).is_err() {
            return None;
        }
        let header = load_header(&self.text, split(&self.text)).ok()?;
        let role = place(path).ok()?.role?;
        let finished = match role {
            // A plan's standing depends on other documents. Never guess it from the plan.
            Role::Plan => self.indexed_finished?,
            Role::Slice => slice_state(&header)?.is_finished(),
            _ => false,
        };
        Some(evidence::historical_source(role.as_str(), finished))
    }

    /// The frontmatter span, chunked at most once for this cached document.
    fn frontmatter_section(&self) -> Option<Section> {
        self.frontmatter
            .get_or_init(|| {
                sb_core::index::chunk(&self.text)
                    .into_iter()
                    .find(|c| c.ord == 0 && c.breadcrumb == FRONTMATTER)
                    .map(|c| Section {
                        breadcrumb: c.breadcrumb,
                        start_line: c.start_line as i64,
                        end_line: c.end_line as i64,
                    })
            })
            .clone()
    }
}

/// What the disk read of one path produced.
enum DocumentLoad {
    Document(Document),
    Missing,
    Unreadable(String),
}

fn load_document(
    vault: &Vault,
    index: Option<&Connection>,
    path: &str,
) -> Result<DocumentLoad, SearchError> {
    let bytes = match vault.read(path) {
        Ok(found) => found.data,
        Err(ReadError::Absent) => return Ok(DocumentLoad::Missing),
        Err(e) => return Ok(DocumentLoad::Unreadable(e.detail(path))),
    };
    let rev = revision(&bytes);
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            return Ok(DocumentLoad::Unreadable(format!(
                "{path} is not valid UTF-8"
            )));
        }
    };
    let body = parse_body(&text, split(&text).body_start());
    let all = sections_of(&text, &body);
    let indexed: Option<(Option<String>, Option<bool>)> = match index {
        Some(conn) => conn
            .query_row(
                "SELECT head_revision, CASE WHEN revision = ?2 THEN standing = 'finished' END \
                 FROM notes WHERE path = ?1",
                [path, &rev],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
        None => None,
    };
    let indexed_finished = indexed.as_ref().and_then(|(_, finished)| *finished);
    let indexed_head_revision = indexed.map(|(head, _)| head);
    let committed = indexed_head_revision
        .as_ref()
        .and_then(|head| head.as_deref())
        == Some(rev.as_str());
    Ok(DocumentLoad::Document(Document {
        revision: rev,
        text,
        body: Box::new(body),
        sections: all,
        frontmatter: OnceCell::new(),
        committed,
        links_stale: false,
        indexed_finished,
        evidence: OnceCell::new(),
        indexed_head_revision,
    }))
}

fn missing(index: Option<&Connection>, path: &str) -> Result<PullOutcome, SearchError> {
    let found = match index {
        Some(conn) => candidates(conn, path)?,
        None => Vec::new(),
    };
    let mut r = refusal(
        "source_not_found",
        path,
        format!("{path} does not exist"),
        "Use search_vault to locate the document.",
    );
    r.candidates = Some(found);
    Ok(PullOutcome::Refused(r))
}

fn unreadable(path: &str, detail: &str) -> PullOutcome {
    PullOutcome::Refused(refusal(
        "unreadable",
        path,
        detail.to_owned(),
        "Inspect the file encoding or permissions before pulling it.",
    ))
}

fn outcome_of(
    index: Option<&Connection>,
    path: &str,
    req: &PullRequest,
    loaded: &DocumentLoad,
    batch: bool,
) -> Result<PullOutcome, SearchError> {
    match loaded {
        DocumentLoad::Document(document) => evaluate_document(index, path, req, document, batch),
        DocumentLoad::Missing => missing(index, path),
        DocumentLoad::Unreadable(detail) if batch => Ok(unreadable(path, detail)),
        DocumentLoad::Unreadable(detail) => Err(SearchError::Unreadable(detail.clone())),
    }
}

fn lines_outside(
    path: &str,
    revision: &str,
    first: usize,
    last: usize,
    total: usize,
) -> PullRefusal {
    let mut r = refusal(
        "lines_out_of_range",
        path,
        format!("lines {first}:{last} are outside 1:{total} of {path}"),
        "Pass a line span within the document's current line count.",
    );
    r.revision = Some(revision.to_owned());
    r
}

/// A line span that starts past the document: an item refusal in a batch, an invalid request
/// alone.
fn past_end(
    path: &str,
    revision: &str,
    (first, last): (usize, usize),
    total: usize,
    batch: bool,
) -> Result<PullRefusal, SearchError> {
    if batch {
        return Ok(lines_outside(path, revision, first, last, total));
    }
    Err(SearchError::InvalidRequest(format!(
        "lines {first}:{last} are outside 1:{total} of {path}"
    )))
}

fn longer_than_map_min(text: &str) -> bool {
    text.len() > MAP_MIN_CHARS && text.chars().nth(MAP_MIN_CHARS).is_some()
}

/// A text without its outer whitespace, cut to `max` characters: after its last whole line
/// within them, or inside its first line when that alone is longer. The flag says it was cut.
fn bounded(text: &str, max: usize) -> (String, bool) {
    let text = text.trim();
    let Some((cut, _)) = text.char_indices().nth(max) else {
        return (text.to_owned(), false);
    };
    let head = &text[..cut];
    let head = head.rfind('\n').map_or(head, |at| &head[..at]);
    (head.trim_end().to_owned(), true)
}

/// The heading above each heading, by its index in `body.headings`.
fn parents(body: &Body) -> Vec<Option<usize>> {
    let mut stack: Vec<usize> = Vec::new();
    body.headings
        .iter()
        .enumerate()
        .map(|(i, h)| {
            while stack
                .last()
                .is_some_and(|&above| body.headings[above].level >= h.level)
            {
                stack.pop();
            }
            let parent = stack.last().copied();
            stack.push(i);
            parent
        })
        .collect()
}

/// The breadcrumb of heading `i` within [`MAX_MAP_BREADCRUMB_CHARS`] characters: whole, else
/// the heading with as many of its nearest parents as fit, else the start of the heading. The
/// flag says it is not the whole breadcrumb.
fn map_breadcrumb(body: &Body, parents: &[Option<usize>], whole: &str, i: usize) -> (String, bool) {
    if whole.chars().count() <= MAX_MAP_BREADCRUMB_CHARS {
        return (whole.to_owned(), false);
    }
    let own = &body.headings[i].text;
    let mut used = own.chars().count();
    if used > MAX_MAP_BREADCRUMB_CHARS {
        return (own.chars().take(MAX_MAP_BREADCRUMB_CHARS).collect(), true);
    }
    let mut shown = own.clone();
    let mut above = parents[i];
    while let Some(parent) = above {
        let text = &body.headings[parent].text;
        let more = text.chars().count() + " > ".len();
        if used + more > MAX_MAP_BREADCRUMB_CHARS {
            break;
        }
        shown = format!("{text} > {shown}");
        used += more;
        above = parents[parent];
    }
    (shown, true)
}

/// The paragraph right under the title, as Core's judge reads the lead.
fn lead_preview(text: &str, body: &Body) -> Option<MapPreview> {
    let title = body.title()?;
    let first = body
        .lines
        .get(title.index + 1..)?
        .iter()
        .find(|l| !is_blank(l.text(text)))?;
    let paragraph = body.paragraphs.iter().find(|p| p.start == first.start)?;
    let whole = &text[paragraph.start..paragraph.end];
    let (shown, truncated) = bounded(whole, MAX_MAP_PREVIEW_CHARS);
    Some(MapPreview {
        kind: "lead",
        breadcrumb: None,
        start_line: paragraph.line,
        end_line: paragraph.line + line_count(whole).max(1) - 1,
        text: shown,
        truncated,
    })
}

fn section_preview(document: &Document, parents: &[Option<usize>]) -> Option<MapPreview> {
    let (text, body) = (&document.text, document.body.as_ref());
    let (i, content) = body.overview(text)?;
    let section = &document.sections[i];
    let (shown, truncated) = bounded(content, MAX_MAP_PREVIEW_CHARS);
    Some(MapPreview {
        kind: "section",
        breadcrumb: Some(map_breadcrumb(body, parents, &section.breadcrumb, i).0),
        start_line: section.start_line as usize,
        end_line: section.end_line as usize,
        text: shown,
        truncated,
    })
}

/// The map of a document, or of the headings that start within a line span of it.
///
/// More than [`MAX_MAP_HEADINGS`] headings are cut by depth first: every heading down to the
/// deepest level that fits, so the list still covers all the mapped lines. When that leaves
/// fewer than two, the list holds the first [`MAX_MAP_HEADINGS`] headings of the next level
/// down instead and `next_line` continues it. Either way a map of a listed span lists more.
fn note_map(document: &Document, path: &str, span: Option<(usize, usize)>, day: Date) -> NoteMap {
    let (text, body, sections) = (&document.text, document.body.as_ref(), &document.sections);
    let total_lines = line_count(text);
    let parents = parents(body);
    let previews = match span {
        Some(_) => Vec::new(),
        None => lead_preview(text, body)
            .into_iter()
            .chain(section_preview(document, &parents))
            .collect(),
    };
    let level = |i: usize| body.headings[i].level;
    let inside: Vec<usize> = (0..sections.len())
        .filter(|&i| {
            span.is_none_or(|(first, last)| {
                (first..=last).contains(&(sections[i].start_line as usize))
            })
        })
        .collect();
    let total_headings = inside.len();
    let mut levels: Vec<usize> = inside.iter().map(|&i| level(i)).collect();
    levels.sort_unstable();
    levels.dedup();
    let down_to = |l: usize| inside.iter().filter(|&&i| level(i) <= l).count();
    let mut max_level = None;
    let mut next_line = None;
    let listed: Vec<usize> = if total_headings <= MAX_MAP_HEADINGS {
        inside.clone()
    } else {
        let fits = levels
            .iter()
            .copied()
            .take_while(|&l| down_to(l) <= MAX_MAP_HEADINGS)
            .last()
            .filter(|&l| down_to(l) >= 2);
        let cut = fits.is_none();
        let deepest = fits.unwrap_or_else(|| {
            levels
                .iter()
                .copied()
                .find(|&l| down_to(l) > MAX_MAP_HEADINGS)
                .expect("more headings than a map lists")
        });
        max_level = (levels.last() != Some(&deepest)).then_some(deepest);
        let mut shallow = inside.iter().copied().filter(|&i| level(i) <= deepest);
        if cut {
            let listed: Vec<usize> = shallow.by_ref().take(MAX_MAP_HEADINGS).collect();
            next_line = shallow.next().map(|i| sections[i].start_line as usize);
            listed
        } else {
            shallow.collect()
        }
    };
    let last_line = span.map_or(total_lines, |(_, last)| last);
    let mut steps = Vec::new();
    if let Some(line) = next_line {
        steps.push(format!(
            "{} of {total_headings} headings are listed. Pull the map of lines \
             {line}:{last_line} to list the headings that follow, or pull those lines.",
            listed.len()
        ));
    }
    if let Some(l) = max_level {
        steps.push(format!(
            "Headings below level {l} are not listed. Pull the map of a listed heading's \
             start_line:end_line to list the headings inside it, or pull that section."
        ));
    }
    NoteMap {
        total_lines,
        total_chars: text.chars().count(),
        within_note: if span.is_none() {
            picture(document, path, day).map(Box::new)
        } else {
            None
        },
        previews,
        truncated: listed.len() < total_headings,
        headings: listed
            .into_iter()
            .map(|i| {
                let section = &sections[i];
                let (breadcrumb, shortened) =
                    map_breadcrumb(body, &parents, &section.breadcrumb, i);
                MapHeading {
                    breadcrumb,
                    level: level(i),
                    start_line: section.start_line as usize,
                    end_line: section.end_line as usize,
                    shortened,
                }
            })
            .collect(),
        total_headings,
        max_level,
        next_line,
        next_step: (!steps.is_empty()).then(|| steps.join(" ")),
    }
}

fn picture(document: &Document, path: &str, day: Date) -> Option<Picture> {
    let reading = document
        .evidence
        .get_or_init(|| evidence::read_body(&document.text, &document.body));
    if reading.records.is_empty() {
        return None;
    }
    let entries = timeline::within_note(
        reading.records.iter().cloned(),
        path,
        &document.revision,
        day,
        document.historical_source(path)?,
    );
    let pending = entries.iter().filter(|e| e.state.pending()).count();
    let total = entries.len();
    // Keep a place for gaps and past values even in a document full of current claims.
    let mut seen = std::collections::BTreeSet::new();
    let mut picks = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if seen.insert(e.state) {
            picks.push(i);
        }
    }
    for i in 0..total.min(8) {
        if picks.len() < 8 && !picks.contains(&i) {
            picks.push(i);
        }
    }
    let records = entries
        .into_iter()
        .enumerate()
        .filter(|(i, _)| picks.contains(i))
        .map(|(_, e)| {
            let mut record = e.record;
            let mut truncated = false;
            for text in [
                Some(&mut record.source),
                record.value.as_mut(),
                record.question.as_mut(),
                record.resolution.as_mut(),
                record.resolved_source.as_mut(),
            ]
            .into_iter()
            .flatten()
            {
                if let Some((cut, _)) = text.char_indices().nth(96) {
                    text.truncate(cut);
                    truncated = true;
                }
            }
            Statement {
                state: e.state,
                line: e.line,
                record,
                truncated,
            }
        })
        .collect();
    Some(Picture {
        as_of: day.to_string(),
        total,
        pending,
        records,
        next_step: "Read the lines before citing. Check evidence by key for other sources and conflicts.",
    })
}

fn evaluate_document(
    index: Option<&Connection>,
    path: &str,
    req: &PullRequest,
    document: &Document,
    batch: bool,
) -> Result<PullOutcome, SearchError> {
    let rev = &document.revision;
    let text = &document.text;
    let all = &document.sections;
    if let Some(wanted) = &req.revision
        && wanted != rev
    {
        let mut r = refusal(
            "stale",
            path,
            format!("{path} changed on disk since revision {wanted}"),
            "Pull again with the current revision, using the refreshed section spans.",
        );
        r.revision = Some(rev.clone());
        r.requested_revision = Some(wanted.clone());
        r.sections = all.clone();
        return Ok(PullOutcome::Refused(r));
    }
    let total = line_count(text);
    let mut pulled = Pulled {
        path: path.to_owned(),
        revision: rev.clone(),
        committed: document.committed,
        mode: "full",
        breadcrumb: None,
        start_line: 1,
        end_line: total.max(1),
        map: None,
        text: String::new(),
        truncated: false,
        partial_line: false,
        note: None,
        links_stale: false,
        outbound_links: None,
        inbound_links: None,
    };
    let span = match req.lines {
        Some((first, last)) if first > total => {
            return past_end(path, rev, (first, last), total, batch).map(PullOutcome::Refused);
        }
        Some((first, last)) => {
            if last > total {
                pulled.note = Some(format!(
                    "{path} ends at line {total}, before the line {last} asked for."
                ));
            }
            Some((first, last.min(total)))
        }
        None => None,
    };
    if req.map {
        pulled.mode = "map";
        if let Some((first, last)) = span {
            pulled.start_line = first;
            pulled.end_line = last;
        }
        pulled.map = Some(note_map(document, path, span, effective_day(req.as_of)));
    } else if let Some(wanted) = &req.section {
        let mut found = matching_sections(all, wanted);
        // `search_vault` names the frontmatter chunk (ord 0) `frontmatter`: resolve it to the
        // same span when no heading claims the name.
        if found.is_empty() && norm_crumb(wanted).eq_ignore_ascii_case(FRONTMATTER) {
            found.extend(document.frontmatter_section());
        }
        match found.len() {
            0 => {
                let mut r = refusal(
                    "section_not_found",
                    path,
                    format!("{path} has no section {wanted:?}"),
                    "Pass one of the listed breadcrumbs, or start_line/end_line.",
                );
                r.revision = Some(rev.clone());
                r.section = Some(wanted.clone());
                r.sections = all.clone();
                return Ok(PullOutcome::Refused(r));
            }
            1 => {
                let s = &found[0];
                pulled.mode = "section";
                pulled.breadcrumb = Some(s.breadcrumb.clone());
                pulled.start_line = s.start_line as usize;
                pulled.end_line = s.end_line as usize;
                pulled.text = lines_of(text, pulled.start_line, pulled.end_line);
            }
            _ => {
                let mut r = refusal(
                    "ambiguous_section",
                    path,
                    format!("{} sections of {path} match {wanted:?}", found.len()),
                    "Pass the full breadcrumb, or start_line/end_line, of one match.",
                );
                r.revision = Some(rev.clone());
                r.section = Some(wanted.clone());
                r.matches = found;
                return Ok(PullOutcome::Refused(r));
            }
        }
    } else if let Some((first, last)) = span {
        pulled.mode = "lines";
        pulled.start_line = first;
        pulled.end_line = last;
        pulled.text = lines_of(text, first, last);
    } else {
        let selected = if batch {
            text.as_str()
        } else {
            cap_bytes(text, MAX_FULL_BYTES)
        };
        pulled.truncated = selected.len() < text.len();
        if pulled.truncated {
            pulled.end_line = line_count(selected).max(1);
            pulled.partial_line = !selected.is_empty() && !selected.ends_with('\n');
        }
        pulled.text = selected.to_owned();
        if longer_than_map_min(text) {
            pulled.map = Some(note_map(document, path, None, effective_day(None)));
        }
        let (outbound, inbound) = match index {
            Some(conn) => (
                index_strings(
                    conn,
                    "SELECT resolved_path FROM edges WHERE source = ?1                      AND resolved_path IS NOT NULL AND resolved_path != source                      GROUP BY resolved_path ORDER BY min(ordinal)",
                    path,
                )?,
                index_strings(
                    conn,
                    "SELECT DISTINCT source FROM edges WHERE resolved_path = ?1                      AND source != resolved_path ORDER BY source",
                    path,
                )?,
            ),
            None => (Vec::new(), Vec::new()),
        };
        pulled.outbound_links = Some(outbound);
        pulled.inbound_links = Some(inbound);
        pulled.links_stale = document.links_stale;
    }
    Ok(PullOutcome::Pulled(pulled))
}

/// Pulls a document from a Vault, with an optional index for links and candidates.
pub fn pull_with(
    vault: &Vault,
    index: Option<&Connection>,
    req: &PullRequest,
) -> Result<PullOutcome, SearchError> {
    let path = normalize_path(&req.path)?;
    validate_selectors(req)?;
    let loaded = load_document(vault, index, &path)?;
    outcome_of(index, &path, req, &loaded, false)
}

fn validate_batch_len(reqs: &[PullRequest]) -> Result<(), SearchError> {
    if reqs.is_empty() || reqs.len() > MAX_BATCH_PULLS {
        return Err(SearchError::InvalidRequest(format!(
            "a batch needs between 1 and {MAX_BATCH_PULLS} pulls, not {}",
            reqs.len()
        )));
    }
    Ok(())
}

fn budget_refusal(pulled: &Pulled) -> PullRefusal {
    let mut r = refusal(
        "budget_exceeded",
        &pulled.path,
        "batch byte budget exhausted".to_owned(),
        "Pull the remaining items in a follow-up request.",
    );
    r.revision = Some(pulled.revision.clone());
    r
}

/// The item budget enforcement produces: either the pulled item, or a budget refusal.
fn budget_item(
    mut pulled: Pulled,
    remaining_bytes: &mut usize,
    batch_truncated: &mut bool,
) -> PullBatchItem {
    if pulled.text.len() <= *remaining_bytes {
        *remaining_bytes -= pulled.text.len();
        return PullBatchItem::Ok(pulled);
    }
    *batch_truncated = true;
    let capped = cap_bytes(&pulled.text, *remaining_bytes);
    if capped.is_empty() {
        return PullBatchItem::Refused(budget_refusal(&pulled));
    }
    let end_lines = line_count(capped);
    let partial_line = !capped.ends_with('\n');
    let capped_len = capped.len();
    let capped = capped.to_owned();
    pulled.end_line = pulled.start_line + end_lines.saturating_sub(1);
    pulled.partial_line = partial_line;
    pulled.text = capped;
    pulled.truncated = true;
    *remaining_bytes -= capped_len;
    PullBatchItem::Ok(pulled)
}

/// Shared batch implementation; `correct` runs once for every distinct readable document.
fn pull_notes_impl(
    vault: &Vault,
    index: Option<&Connection>,
    reqs: &[PullRequest],
    mut correct: impl FnMut(&str, &mut Document) -> Result<(), SearchError>,
) -> Result<PullBatch, SearchError> {
    validate_batch_len(reqs)?;
    let mut requests = Vec::with_capacity(reqs.len());
    for req in reqs {
        validate_selectors(req)?;
        requests.push((req, normalize_path(&req.path)?));
    }

    let mut documents: HashMap<String, DocumentLoad> = HashMap::new();
    let mut remaining_bytes = MAX_BATCH_BYTES;
    let mut batch = PullBatch {
        results: Vec::with_capacity(reqs.len()),
        truncated: false,
    };
    for (req, path) in requests {
        if !documents.contains_key(&path) {
            let mut loaded = load_document(vault, index, &path)?;
            if let DocumentLoad::Document(document) = &mut loaded {
                correct(&path, document)?;
            }
            documents.insert(path.clone(), loaded);
        }
        let outcome = outcome_of(
            index,
            &path,
            req,
            documents.get(&path).expect("the document load is cached"),
            true,
        )?;
        let item = match outcome {
            PullOutcome::Refused(r) => PullBatchItem::Refused(r),
            PullOutcome::Pulled(pulled) => {
                budget_item(pulled, &mut remaining_bytes, &mut batch.truncated)
            }
        };
        batch.results.push(item);
    }
    Ok(batch)
}

/// Pulls a batch from a Vault, with an optional index for links and candidates. Each document's
/// disk read, UTF-8 decoding, section parse and committed comparison happens once per batch.
pub fn pull_notes_with(
    vault: &Vault,
    index: Option<&Connection>,
    reqs: &[PullRequest],
) -> Result<PullBatch, SearchError> {
    pull_notes_impl(vault, index, reqs, |_, _| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "---\na: 1\n---\n# T\n\nLead.\n\n## Server\n\n### Setup\n\nOne.\n\n## Client\n\n### Setup\n\nTwo.\n\n";

    #[test]
    fn sections_span_to_the_next_peer_heading() {
        let s = sections(TEXT);
        let shown: Vec<(&str, i64, i64)> = s
            .iter()
            .map(|s| (s.breadcrumb.as_str(), s.start_line, s.end_line))
            .collect();
        assert_eq!(
            shown,
            [
                ("T", 4, 18),
                ("T > Server", 8, 12),
                ("T > Server > Setup", 10, 12),
                ("T > Client", 14, 18),
                ("T > Client > Setup", 16, 18),
            ]
        );
        assert_eq!(matching_sections(&s, "Setup").len(), 2);
        assert_eq!(matching_sections(&s, "server >setup").len(), 1);
        assert_eq!(matching_sections(&s, "T > Server")[0].start_line, 8);
        assert!(matching_sections(&s, "Nope").is_empty());
        assert_eq!(lines_of(TEXT, 10, 12), "### Setup\n\nOne.");
        assert_eq!(line_count(TEXT), 19);
        assert_eq!(cap_bytes("\u{ac00}\u{b098}", 4), "\u{ac00}");
        assert_eq!(cap_bytes("ab\ncd\nef", 7), "ab\ncd\n");
        assert_eq!(cap_bytes("abcdef\ng", 4), "abcd");
    }
    #[test]
    fn truncation_counts_lf_crlf_and_unterminated_lines() {
        for text in ["ab\ncd\nef", "ab\ncd\nef\n"] {
            assert_eq!(line_count(text), 3, "{text:?}");
            let capped = cap_bytes(text, 7);
            assert_eq!(line_count(capped), 2, "{capped:?}");
        }
        assert_eq!(line_count(cap_bytes("ab\r\ncd\r\nef", 7)), 1);
        assert_eq!(line_count(cap_bytes("ab\r\ncd\r\nef", 8)), 2);
        assert_eq!(line_count("ab\r\n"), 1);
        assert_eq!(line_count(""), 0);
        assert_eq!(cap_bytes("ab\r\ncd", 5), "ab\r\n");
        assert!(!cap_bytes("abcdef", 4).ends_with('\n'));
    }
}
