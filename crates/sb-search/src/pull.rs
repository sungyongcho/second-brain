//! Stage 2, `pull_note` (`read` is its alias): one document from the live disk.
//!
//! - Full-note mode (no `section`, no lines): the document up to [`MAX_FULL_BYTES`], its
//!   `revision`, whether that revision is the committed one, and its resolved inbound and
//!   outbound links from the live index. A longer document is cut after its last whole line
//!   within the bound (`truncated: true`), and `end_line` names that line, so a line span from
//!   `end_line + 1` continues it; only a single line longer than the bound is cut inside it.
//! - `section`: a heading breadcrumb (`Server > Setup`, or a trailing part of one such as
//!   `Setup`). The section runs from its heading to the next heading of the same or a higher
//!   level. Several matches refuse with `ambiguous_section` and every matching span. The
//!   breadcrumb `frontmatter`, which `search_vault` reports for the frontmatter chunk, names the
//!   frontmatter lines when no heading has that name.
//! - `start_line`/`end_line`: 1-based, inclusive.
//! - `revision`: when the disk holds another revision, the pull refuses with `stale` and the
//!   refreshed section spans, so a line span never silently returns shifted lines.
//! - A missing document refuses with `source_not_found`, up to [`CANDIDATES`] nearest indexed
//!   paths (never one picked silently) and a next step.

use rusqlite::{Connection, OptionalExtension};
use sb_core::documents::markdown::parse_body;
use sb_core::documents::text::split;
use sb_core::documents::{FileKind, place};
use sb_core::index::chunker::FRONTMATTER;
use sb_core::turn::CoreOptions;
use sb_core::vault::{ReadError, Vault, nearest_paths, revision};
use sb_core::view::{self, QueryError};
use serde::Serialize;

use crate::eligible::{self, IdSet};
use crate::search::{SearchError, Section};

/// The most bytes full-note mode returns.
pub const MAX_FULL_BYTES: usize = 64 * 1024;
/// The most candidate paths a missing document gets.
pub const CANDIDATES: usize = 3;

/// A pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullRequest {
    pub path: String,
    pub revision: Option<String>,
    pub section: Option<String>,
    pub lines: Option<(usize, usize)>,
}

/// A pulled document or part of one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pulled {
    pub path: String,
    pub revision: String,
    /// The disk revision is the one at `HEAD`.
    pub committed: bool,
    /// `full`, `section` or `lines`.
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breadcrumb: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound_links: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_links: Option<Vec<String>>,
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

/// Every heading section of a text: breadcrumb and 1-based inclusive lines, trailing blank
/// lines dropped, in document order.
pub fn sections(text: &str) -> Vec<Section> {
    let at = split(text);
    let body = parse_body(text, at.body_start());
    let starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .filter(|&i| i < text.len())
        .collect();
    let line_of_end = |byte: usize| starts.iter().filter(|&&s| s < byte).count();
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

/// Pulls a document (or part of one) through the live view of the Vault.
pub fn pull_note(opts: &CoreOptions, req: &PullRequest) -> Result<PullOutcome, SearchError> {
    let view = view::open_live(opts)?;
    let vault = Vault::open(&opts.vault_path).map_err(QueryError::from)?;
    let mut outcome = pull_with(&vault, view.search.as_ref(), req)?;
    // When the index is missing, stale, or has no row for this path (for example a committed note
    // rejected by the judge), compare with the live `HEAD` blob instead of trusting the default.
    if let PullOutcome::Pulled(p) = &mut outcome {
        let indexed_row = !view.index.index_stale
            && view.index.index_ready
            && view
                .search
                .as_ref()
                .and_then(|c| {
                    c.query_row("SELECT 1 FROM notes WHERE path = ?1", [&p.path], |_| Ok(()))
                        .optional()
                        .ok()
                        .flatten()
                })
                .is_some();
        if !indexed_row {
            let repo = sb_core::git::Repo::open(&opts.vault_path, &opts.git_env)
                .map_err(QueryError::from)?;
            let head = repo
                .blob_at("HEAD", &p.path)
                .map_err(QueryError::from)?
                .map(|b| revision(&b));
            p.committed = head.as_deref() == Some(p.revision.as_str());
        }
    }
    Ok(outcome)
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

/// Pulls a document from a Vault, with an optional index for links and candidates.
pub fn pull_with(
    vault: &Vault,
    index: Option<&Connection>,
    req: &PullRequest,
) -> Result<PullOutcome, SearchError> {
    let mut path = req.path.trim().trim_start_matches('/').to_owned();
    if !path.ends_with(".md") {
        path.push_str(".md");
    }
    match place(&path) {
        Ok(p) if p.kind == FileKind::Document => {}
        Ok(_) => {
            return Err(SearchError::Query(QueryError::InvalidPath(format!(
                "{path} is not a Vault document"
            ))));
        }
        Err(e) => {
            return Err(SearchError::Query(QueryError::InvalidPath(format!(
                "{path}: {e}"
            ))));
        }
    }
    if req.section.is_some() && req.lines.is_some() {
        return Err(SearchError::InvalidRequest(
            "pass either section or start_line/end_line, not both".to_owned(),
        ));
    }
    let bytes = match vault.read(&path) {
        Ok(found) => found.data,
        Err(ReadError::Absent) => {
            let found = match index {
                Some(conn) => candidates(conn, &path)?,
                None => Vec::new(),
            };
            let mut r = refusal(
                "source_not_found",
                &path,
                format!("{path} does not exist"),
                "Use search_vault to locate the document.",
            );
            r.candidates = Some(found);
            return Ok(PullOutcome::Refused(r));
        }
        Err(e) => return Err(SearchError::Unreadable(e.detail(&path))),
    };
    let rev = revision(&bytes);
    let text = String::from_utf8(bytes)
        .map_err(|_| SearchError::Unreadable(format!("{path} is not valid UTF-8")))?;
    let all = sections(&text);
    if let Some(wanted) = &req.revision
        && wanted != &rev
    {
        let mut r = refusal(
            "stale",
            &path,
            format!("{path} changed on disk since revision {wanted}"),
            "Pull again with the current revision, using the refreshed section spans.",
        );
        r.revision = Some(rev);
        r.requested_revision = Some(wanted.clone());
        r.sections = all;
        return Ok(PullOutcome::Refused(r));
    }
    let head: Option<Option<String>> = match index {
        Some(conn) => conn
            .query_row(
                "SELECT head_revision FROM notes WHERE path = ?1",
                [&path],
                |r| r.get(0),
            )
            .optional()?,
        None => None,
    };
    let committed = head.flatten().as_deref() == Some(rev.as_str());
    let total = line_count(&text);
    let mut pulled = Pulled {
        path: path.clone(),
        revision: rev.clone(),
        committed,
        mode: "full",
        breadcrumb: None,
        start_line: 1,
        end_line: total.max(1),
        text: String::new(),
        truncated: false,
        outbound_links: None,
        inbound_links: None,
    };
    if let Some(wanted) = &req.section {
        let mut found = matching_sections(&all, wanted);
        // `search_vault` names the frontmatter chunk (ord 0) `frontmatter`: resolve it to the
        // same span when no heading claims the name.
        if found.is_empty() && norm_crumb(wanted).eq_ignore_ascii_case(FRONTMATTER) {
            found.extend(
                sb_core::index::chunk(&text)
                    .into_iter()
                    .filter(|c| c.ord == 0 && c.breadcrumb == FRONTMATTER)
                    .map(|c| Section {
                        breadcrumb: c.breadcrumb,
                        start_line: c.start_line as i64,
                        end_line: c.end_line as i64,
                    }),
            );
        }
        match found.len() {
            0 => {
                let mut r = refusal(
                    "section_not_found",
                    &path,
                    format!("{path} has no section {wanted:?}"),
                    "Pass one of the listed breadcrumbs, or start_line/end_line.",
                );
                r.revision = Some(rev);
                r.section = Some(wanted.clone());
                r.sections = all;
                return Ok(PullOutcome::Refused(r));
            }
            1 => {
                let s = &found[0];
                pulled.mode = "section";
                pulled.breadcrumb = Some(s.breadcrumb.clone());
                pulled.start_line = s.start_line as usize;
                pulled.end_line = s.end_line as usize;
                pulled.text = lines_of(&text, pulled.start_line, pulled.end_line);
            }
            _ => {
                let mut r = refusal(
                    "ambiguous_section",
                    &path,
                    format!("{} sections of {path} match {wanted:?}", found.len()),
                    "Pass the full breadcrumb, or start_line/end_line, of one match.",
                );
                r.revision = Some(rev);
                r.section = Some(wanted.clone());
                r.matches = found;
                return Ok(PullOutcome::Refused(r));
            }
        }
    } else if let Some((first, last)) = req.lines {
        if first == 0 || last < first || last > total {
            return Err(SearchError::InvalidRequest(format!(
                "lines {first}:{last} are outside 1:{total} of {path}"
            )));
        }
        pulled.mode = "lines";
        pulled.start_line = first;
        pulled.end_line = last;
        pulled.text = lines_of(&text, first, last);
    } else {
        let capped = cap_bytes(&text, MAX_FULL_BYTES);
        pulled.truncated = capped.len() < text.len();
        if pulled.truncated {
            pulled.end_line = line_count(capped).max(1);
        }
        pulled.text = capped.to_owned();
        let (outbound, inbound) = match index {
            Some(conn) => (
                index_strings(
                    conn,
                    "SELECT resolved_path FROM edges WHERE source = ?1 \
                     AND resolved_path IS NOT NULL AND resolved_path != source \
                     GROUP BY resolved_path ORDER BY min(ordinal)",
                    &path,
                )?,
                index_strings(
                    conn,
                    "SELECT DISTINCT source FROM edges WHERE resolved_path = ?1 \
                     AND source != resolved_path ORDER BY source",
                    &path,
                )?,
            ),
            None => (Vec::new(), Vec::new()),
        };
        pulled.outbound_links = Some(outbound);
        pulled.inbound_links = Some(inbound);
    }
    Ok(PullOutcome::Pulled(pulled))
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
}
