//! `/health`: every finding of `health`, filtered and paged, with a short context around each
//! copy of a shared paragraph.
//!
//! The page reads the index-only view: no Git call, no stat walk, no writer lock and no index
//! write, so the findings are as current as `search.sqlite` and the page says when that index
//! lags the Vault. The request chooses only filters: a severity, a finding kind, a search text
//! and a page number. It never names a document. The lines of context are read from the
//! index's chunks for the documents and lines a `shared_paragraph` finding of the same report
//! names, and only after the index confirms that paragraph at those lines. Document text is
//! rendered as escaped plain text, never as Markdown or HTML.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rusqlite::Connection;
use sb_core::config::Config;
use sb_core::health::{self, HealthReport};
use sb_core::proposals::escape_controls;
use sb_core::turn::CoreOptions;
use sb_core::view::{self, IndexStatus, QueryError, Settings};

use crate::dashboard::{IC_CARET, badge, doc_chars, num, split_path};
use crate::html::{count, encode_segment, escape};

/// How many findings one page lists.
pub const PAGE_LEN: usize = 50;
/// How many lines of context stand before and after a shared paragraph.
pub const CONTEXT_LINES: usize = 2;
/// The most lines of a shared paragraph the context shows.
pub const PARAGRAPH_LINES: usize = 12;
/// The most characters of one line the context shows.
pub const LINE_CHARS: usize = 240;
/// The most copies of one shared paragraph that get a context.
pub const COPIES: usize = 6;
/// The most characters of the search text.
pub const TEXT_CHARS: usize = 120;
/// The most characters of a kind filter.
pub const KIND_CHARS: usize = 64;
/// The kind the page gives an informational size notice, which `health` reports without one.
pub const SIZE_KIND: &str = "document_size";
/// A shared paragraph in more documents than this gets no context.
const SHARED_PATHS: usize = 32;

/// The three groups of a health report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Advisory,
    Information,
}

impl Severity {
    pub const ALL: [Severity; 3] = [Severity::Error, Severity::Advisory, Severity::Information];

    /// The value of the `severity` query parameter.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Advisory => "advisory",
            Self::Information => "info",
        }
    }

    fn parse(text: &str) -> Option<Severity> {
        Self::ALL.into_iter().find(|s| s.slug() == text)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Advisory => "Advisory",
            Self::Information => "Information",
        }
    }

    fn tab(self) -> &'static str {
        match self {
            Self::Error => "Errors",
            Self::Advisory => "Advisories",
            Self::Information => "Information",
        }
    }

    fn badge(self) -> &'static str {
        match self {
            Self::Error => "bad",
            Self::Advisory => "warn",
            Self::Information => "off",
        }
    }
}

/// The first `max` characters of `text`, never splitting one.
fn clip(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(at, _)| &text[..at])
}

/// What a request asks to see. Every field narrows the list; none names a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub severity: Option<Severity>,
    pub kind: Option<String>,
    /// The search text, trimmed and bounded; empty when there is none.
    pub text: String,
    /// The 1-based page.
    pub page: usize,
}

impl Filter {
    /// Reads the query parameters. An unknown severity or page means none was given; a kind is
    /// kept as it is, so an unknown one matches nothing.
    pub fn parse(
        severity: Option<&str>,
        kind: Option<&str>,
        text: Option<&str>,
        page: Option<&str>,
    ) -> Filter {
        let bounded = |value: Option<&str>, max: usize| {
            let value: String = value
                .unwrap_or_default()
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            clip(value.trim(), max).trim_end().to_owned()
        };
        Filter {
            severity: severity.and_then(Severity::parse),
            kind: Some(bounded(kind, KIND_CHARS)).filter(|k| !k.is_empty()),
            text: bounded(text, TEXT_CHARS),
            page: page
                .and_then(|n| n.parse().ok())
                .filter(|n| *n >= 1)
                .unwrap_or(1),
        }
    }

    fn narrowed(&self) -> bool {
        self.severity.is_some() || self.kind.is_some() || !self.text.is_empty()
    }

    /// The address of this selection, written for an HTML attribute: its values are
    /// percent-encoded and its parameters joined with `&amp;`.
    pub fn href(&self) -> String {
        let mut parts = Vec::new();
        if let Some(severity) = self.severity {
            parts.push(format!("severity={}", severity.slug()));
        }
        if let Some(kind) = &self.kind {
            parts.push(format!("kind={}", encode_segment(kind)));
        }
        if !self.text.is_empty() {
            parts.push(format!("q={}", encode_segment(&self.text)));
        }
        if self.page > 1 {
            parts.push(format!("page={}", self.page));
        }
        if parts.is_empty() {
            "/health".to_owned()
        } else {
            format!("/health?{}", parts.join("&amp;"))
        }
    }

    fn with_severity(&self, severity: Option<Severity>) -> Filter {
        // Kinds belong to a severity, so changing it starts from every kind.
        Filter {
            severity,
            kind: None,
            text: self.text.clone(),
            page: 1,
        }
    }

    fn with_kind(&self, kind: Option<&str>) -> Filter {
        Filter {
            kind: kind.map(str::to_owned),
            page: 1,
            ..self.clone()
        }
    }

    fn with_page(&self, page: usize) -> Filter {
        Filter {
            page,
            ..self.clone()
        }
    }
}

/// One finding as the page lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub severity: Severity,
    pub kind: String,
    pub paths: Vec<String>,
    pub detail: String,
    pub next_step: String,
    pub code: Option<String>,
    /// The document's size in characters, for the findings that measure one.
    pub chars: Option<usize>,
}

impl Entry {
    fn matches(&self, needle: &str) -> bool {
        let has = |text: &str| text.to_lowercase().contains(needle);
        has(&self.kind)
            || has(&title(&self.kind))
            || has(&self.detail)
            || has(&self.next_step)
            || self.code.as_deref().is_some_and(has)
            || self.paths.iter().any(|p| has(p))
    }
}

/// The report's findings in its own order: errors, advisories, then information.
pub fn entries(report: &HealthReport) -> Vec<Entry> {
    let finding = |severity: Severity, f: &health::Finding| Entry {
        severity,
        kind: f.kind.clone(),
        paths: f.paths.clone(),
        detail: f.detail.clone(),
        next_step: f.next_step.clone(),
        code: f.code.clone(),
        chars: (f.kind == "doc_soft_limit")
            .then(|| doc_chars(&f.detail))
            .flatten(),
    };
    let mut out: Vec<Entry> = report
        .errors
        .iter()
        .map(|f| finding(Severity::Error, f))
        .collect();
    out.extend(
        report
            .advisories
            .iter()
            .map(|f| finding(Severity::Advisory, f)),
    );
    out.extend(report.information.iter().map(|n| Entry {
        severity: Severity::Information,
        kind: SIZE_KIND.to_owned(),
        paths: vec![n.path.clone()],
        detail: n.measurement(),
        next_step: n.detail.clone(),
        code: None,
        chars: Some(n.chars),
    }));
    out
}

/// A plain-language title for a finding kind; an unknown kind reads as its own words.
pub fn title(kind: &str) -> String {
    let known = match kind {
        "shared_paragraph" => "Documents repeat the same paragraph",
        "unresolved_link" => "A link points to no document",
        "uncommitted" => "An edit is not committed",
        "held_save" => "A text is held outside its document",
        "unclean_hidden_entry" => "A hidden entry is not clean",
        "unreadable" => "An entry cannot be read",
        "outside_layout" => "A file is outside the Vault layout",
        "path_syntax" => "A file name is not a valid Vault path",
        "missing_lead" => "A document has no lead paragraph",
        "plan_gate" => "The Plan Gate blocks a document",
        "document_problem" => "A document breaks a rule",
        "index_not_ready" => "The index has not been built",
        "stale_verified" => "A verification date is old",
        "date_passed" => "A renewal or end date has passed",
        "refused_fix" => "An audit finding is not fixed",
        "stale_running_slice" => "A running slice has not moved",
        "stale_todo_plan" => "A TODO lists a finished plan",
        "doc_soft_limit" => "A document is over the soft size",
        "broken_anchor" => "A link names a heading that is gone",
        "orphan_note" => "A note has no links",
        "open_followups" => "A refused request is still open",
        "document_report" => "A document has a reported issue",
        "evidence_conflict" => "Sources disagree",
        "open_question" => "A question is open",
        SIZE_KIND => "A long document is kept whole",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    let words = kind.replace(['_', '-'], " ");
    let mut chars = words.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Finding".to_owned(),
    }
}

/// Which findings a filter shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// The kinds of the chosen severity with their counts, by name.
    pub kinds: Vec<(String, usize)>,
    /// How many findings the chosen severity holds.
    pub in_severity: usize,
    /// How many findings match every filter.
    pub matched: usize,
    /// The page shown, clamped to `1..=pages`.
    pub page: usize,
    pub pages: usize,
    /// The matching findings of this page, as indexes into the entries.
    pub visible: Vec<usize>,
}

impl Selection {
    pub fn new(entries: &[Entry], filter: &Filter) -> Selection {
        let needle = filter.text.to_lowercase();
        let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
        let mut in_severity = 0;
        let mut matched = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            if filter.severity.is_some_and(|s| s != entry.severity) {
                continue;
            }
            in_severity += 1;
            *kinds.entry(&entry.kind).or_default() += 1;
            if filter.kind.as_deref().is_none_or(|k| k == entry.kind)
                && (needle.is_empty() || entry.matches(&needle))
            {
                matched.push(i);
            }
        }
        let pages = matched.len().div_ceil(PAGE_LEN).max(1);
        let page = filter.page.clamp(1, pages);
        Selection {
            kinds: kinds.into_iter().map(|(k, n)| (k.to_owned(), n)).collect(),
            in_severity,
            matched: matched.len(),
            page,
            pages,
            visible: matched
                .into_iter()
                .skip((page - 1) * PAGE_LEN)
                .take(PAGE_LEN)
                .collect(),
        }
    }
}

/// One line of a document, as the index holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextLine {
    pub number: usize,
    /// At most [`LINE_CHARS`] characters.
    pub text: String,
    /// Whether the line belongs to the shared paragraph.
    pub shared: bool,
    /// Whether the line was longer than the text shown.
    pub clipped: bool,
}

/// One copy of a shared paragraph with the lines around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub path: String,
    /// The paragraph's 1-based first line.
    pub line: usize,
    /// Empty when the index holds no text for these lines.
    pub lines: Vec<ContextLine>,
    /// Whether the paragraph runs past the lines shown.
    pub longer: bool,
}

/// The copies of one shared paragraph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shared {
    /// At most [`COPIES`] copies.
    pub copies: Vec<Copy>,
    /// How many further copies have no context here.
    pub more: usize,
}

/// Everything `/health` renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthPage {
    pub entries: Vec<Entry>,
    pub index: IndexStatus,
    /// Current notes and account pages without a `verified` day, by area.
    pub never_checked: BTreeMap<String, usize>,
    pub filter: Filter,
    pub selection: Selection,
    /// The context of the visible `shared_paragraph` findings, by entry index.
    pub shared: BTreeMap<usize, Shared>,
}

impl HealthPage {
    /// The page of a report, without any context.
    pub fn new(report: &HealthReport, filter: Filter) -> HealthPage {
        let entries = entries(report);
        let selection = Selection::new(&entries, &filter);
        HealthPage {
            entries,
            index: report.index.clone(),
            never_checked: report.never_checked.clone(),
            filter,
            selection,
            shared: BTreeMap::new(),
        }
    }

    fn total(&self, severity: Severity) -> usize {
        self.entries
            .iter()
            .filter(|e| e.severity == severity)
            .count()
    }
}

/// Collects the page at `now` (UNIX seconds) from the index-only view.
pub fn collect(
    config: &Config,
    opts: &CoreOptions,
    filter: Filter,
    now: f64,
) -> Result<HealthPage, QueryError> {
    let view = view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone())?;
    let _snapshot = view.read_snapshot()?;
    let report = health::report(&view, &Settings::from_config(config), None, now)?;
    let mut page = HealthPage::new(&report, filter);
    if let Ok(search) = view.search() {
        for &i in &page.selection.visible {
            let entry = &page.entries[i];
            // A context is a convenience: a finding the index cannot place keeps its paths,
            // detail and advice without one.
            if entry.kind == "shared_paragraph"
                && let Ok(Some(shared)) = shared_context(search, entry)
            {
                page.shared.insert(i, shared);
            }
        }
    }
    Ok(page)
}

/// Where the index holds the paragraph a `shared_paragraph` finding names: the places of the
/// one paragraph hash that stands in every document of the finding, and in no other of them,
/// and that spell the end of the finding's detail.
fn shared_places(
    search: &Connection,
    entry: &Entry,
) -> rusqlite::Result<Option<Vec<(String, usize)>>> {
    if entry.paths.len() < 2 || entry.paths.len() > SHARED_PATHS {
        return Ok(None);
    }
    let mut stmt = search.prepare(
        "SELECT p.para_hash, p.start_line FROM note_paragraphs p \
         JOIN notes n ON n.id = p.note_id WHERE n.path = ?1",
    )?;
    let mut by_hash: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();
    let mut paths: Vec<&String> = entry.paths.iter().collect();
    paths.sort();
    paths.dedup();
    if paths.len() != entry.paths.len() {
        return Ok(None);
    }
    for path in paths {
        let rows = stmt.query_map([path], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (hash, line) = row?;
            if let Ok(line) = usize::try_from(line) {
                by_hash.entry(hash).or_default().push((path.clone(), line));
            }
        }
    }
    Ok(by_hash.into_values().find_map(|mut places| {
        places.sort();
        let mut paths: Vec<&str> = places.iter().map(|(p, _)| p.as_str()).collect();
        paths.dedup();
        let at: Vec<String> = places.iter().map(|(p, l)| format!("{p}:{l}")).collect();
        (paths.len() == entry.paths.len()
            && entry.detail.ends_with(&format!(" {}.", at.join(", "))))
        .then_some(places)
    }))
}

fn shared_context(search: &Connection, entry: &Entry) -> rusqlite::Result<Option<Shared>> {
    let Some(places) = shared_places(search, entry)? else {
        return Ok(None);
    };
    let more = places.len().saturating_sub(COPIES);
    let mut copies = Vec::new();
    for (path, line) in places.into_iter().take(COPIES) {
        let (lines, longer) = lines_around(search, &path, line)?;
        copies.push(Copy {
            path,
            line,
            lines,
            longer,
        });
    }
    Ok(Some(Shared { copies, more }))
}

/// The lines of `path` around the paragraph that starts on `line`, from the index's chunks, and
/// whether that paragraph runs past them. A chunk holds its lines verbatim, and the blank lines
/// between two chunks are not stored.
fn lines_around(
    search: &Connection,
    path: &str,
    line: usize,
) -> rusqlite::Result<(Vec<ContextLine>, bool)> {
    let low = line.saturating_sub(CONTEXT_LINES).max(1);
    let high = line + PARAGRAPH_LINES + CONTEXT_LINES;
    let mut stmt = search.prepare(
        "SELECT c.start_line, c.text FROM chunks c JOIN notes n ON n.id = c.note_id \
         WHERE n.path = ?1 AND c.end_line >= ?2 AND c.start_line <= ?3 ORDER BY c.ord",
    )?;
    let rows = stmt.query_map(rusqlite::params![path, low as i64, high as i64], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    // A line over the chunk size is stored in pieces that share its number.
    let mut found: BTreeMap<usize, String> = BTreeMap::new();
    for row in rows {
        let (start, text) = row?;
        let Ok(start) = usize::try_from(start) else {
            continue;
        };
        for (offset, piece) in text.split('\n').enumerate() {
            let number = start + offset;
            if (low..=high).contains(&number) {
                found
                    .entry(number)
                    .or_default()
                    .push_str(piece.trim_end_matches('\r'));
            }
        }
    }
    let blank = |n: usize| found.get(&n).is_none_or(|t| t.trim().is_empty());
    if blank(line) {
        return Ok((Vec::new(), false));
    }
    let mut end = line;
    while end + 1 < line + PARAGRAPH_LINES && !blank(end + 1) {
        end += 1;
    }
    let longer = !blank(end + 1);
    // Blank lines stand inside the context, never at its edges.
    let first = found.keys().next().copied().unwrap_or(line);
    let last = found.keys().next_back().copied().unwrap_or(line);
    let stop = if longer {
        end
    } else {
        (end + CONTEXT_LINES).min(last)
    };
    let lines = (low.max(first)..=stop)
        .map(|number| {
            let text = found.get(&number).map_or("", String::as_str);
            let shown = clip(text, LINE_CHARS);
            ContextLine {
                number,
                text: shown.to_owned(),
                shared: (line..=end).contains(&number),
                clipped: shown.len() < text.len(),
            }
        })
        .collect();
    Ok((lines, longer))
}

// ------------------------------------------------------------------ rendering

fn tabs(page: &HealthPage) -> String {
    let filter = &page.filter;
    let tab = |severity: Option<Severity>, label: &str, n: usize| {
        let here = if filter.severity == severity {
            " aria-current=\"true\""
        } else {
            ""
        };
        let class = severity.map_or("all", Severity::slug);
        let zero = if n == 0 { " zero" } else { "" };
        format!(
            r#"<a class="t-{class}{zero}" href="{}"{here}><span>{label}</span><b>{}</b></a>"#,
            filter.with_severity(severity).href(),
            num(n as i64),
        )
    };
    let mut out = String::from(r#"<nav class="hp-sev" aria-label="Severity">"#);
    out.push_str(&tab(None, "All", page.entries.len()));
    for severity in Severity::ALL {
        out.push_str(&tab(Some(severity), severity.tab(), page.total(severity)));
    }
    out.push_str("</nav>");
    out
}

fn kinds(page: &HealthPage) -> String {
    let filter = &page.filter;
    let known = |kind: &str| page.selection.kinds.iter().any(|(k, _)| k == kind);
    if page.selection.kinds.is_empty() && filter.kind.is_none() {
        return String::new();
    }
    let chip = |kind: Option<&str>, n: usize| {
        let here = if filter.kind.as_deref() == kind {
            " aria-current=\"true\""
        } else {
            ""
        };
        let (label, hint) = match kind {
            Some(kind) => (
                format!("<code>{}</code>", escape(kind)),
                format!(r#" title="{}""#, escape(&title(kind))),
            ),
            None => ("All kinds".to_owned(), String::new()),
        };
        format!(
            r#"<a class="chip" href="{}"{here}{hint}>{label} <b>{}</b></a>"#,
            filter.with_kind(kind).href(),
            num(n as i64),
        )
    };
    let mut out = String::from(r#"<nav class="hp-kinds" aria-label="Finding kind">"#);
    out.push_str(&chip(None, page.selection.in_severity));
    for (kind, n) in &page.selection.kinds {
        out.push_str(&chip(Some(kind), *n));
    }
    // A kind the report does not hold stays visible, so the reader sees what narrows the list.
    if let Some(kind) = filter.kind.as_deref().filter(|k| !known(k)) {
        out.push_str(&chip(Some(kind), 0));
    }
    out.push_str("</nav>");
    out
}

fn search_form(page: &HealthPage) -> String {
    let filter = &page.filter;
    let mut out = String::from(
        r#"<form class="hp-q" method="get" action="/health" role="search" aria-label="Findings">"#,
    );
    if let Some(severity) = filter.severity {
        let _ = write!(
            out,
            r#"<input type="hidden" name="severity" value="{}">"#,
            severity.slug()
        );
    }
    if let Some(kind) = &filter.kind {
        let _ = write!(
            out,
            r#"<input type="hidden" name="kind" value="{}">"#,
            escape(kind)
        );
    }
    let _ = write!(
        out,
        "<label for=\"hp-text\">Filter by path or text</label>\
         <input type=\"search\" id=\"hp-text\" name=\"q\" value=\"{}\" maxlength=\"{TEXT_CHARS}\" \
         autocomplete=\"off\" spellcheck=\"false\"><button type=\"submit\">Filter</button>",
        escape(&filter.text)
    );
    if filter.narrowed() {
        out.push_str(r#"<a class="cta" href="/health">Clear filters</a>"#);
    }
    out.push_str("</form>");
    out
}

fn context(shared: &Shared) -> String {
    let mut out = format!(
        "<h3>Copies in context</h3><p class=\"hf-note\">Up to {CONTEXT_LINES} lines before and \
         after each copy, as the index holds them. The marked lines are the shared paragraph.</p>\
         <div class=\"hp-copies\">"
    );
    for copy in &shared.copies {
        let _ = write!(
            out,
            "<figure class=\"hp-copy\"><figcaption><code>{}</code>\
             <span class=\"muted\">line {}</span></figcaption>",
            escape(&copy.path),
            copy.line
        );
        if copy.lines.is_empty() {
            out.push_str(
                "<p class=\"empty\">The index holds no text for these lines. Open the document \
                 at the line above.</p></figure>",
            );
            continue;
        }
        out.push_str(r#"<div class="hp-lines">"#);
        for line in &copy.lines {
            let _ = write!(
                out,
                r#"<div class="ln{}"><span class="no">{}</span><span class="lt">{}{}{}</span></div>"#,
                if line.shared { " same" } else { "" },
                line.number,
                if line.shared {
                    r#"<span class="vh">Shared: </span>"#
                } else {
                    ""
                },
                escape(&escape_controls(&line.text)),
                if line.clipped {
                    r#"<span class="cut" title="The line is longer than shown">&hellip;</span>"#
                } else {
                    ""
                },
            );
        }
        if copy.longer {
            out.push_str(
                "<div class=\"ln\"><span class=\"no\">&hellip;</span>\
                 <span class=\"lt muted\">The paragraph continues.</span></div>",
            );
        }
        out.push_str("</div></figure>");
    }
    out.push_str("</div>");
    if shared.more > 0 {
        let _ = write!(
            out,
            r#"<p class="hf-note">{} without a context here; the paths above list every one.</p>"#,
            count(shared.more, "more copy", "more copies")
        );
    }
    out
}

/// A wikilink to a document: its Vault path without the `.md` suffix.
fn link_target(path: &str) -> &str {
    path.strip_suffix(".md").unwrap_or(path)
}

fn example(entry: &Entry) -> String {
    let [owner, other, ..] = entry.paths.as_slice() else {
        return String::new();
    };
    format!(
        "<details class=\"hp-ex\"><summary>Show an example</summary>\
         <p>If <code>{}</code> owns the paragraph, the copy in <code>{}</code> becomes a link:</p>\
         <pre class=\"hp-code\">See [[{}]].</pre>\
         <p class=\"hf-note\">An illustration only. This page changes no file.</p></details>",
        escape(owner),
        escape(other),
        escape(link_target(owner)),
    )
}

fn finding(page: &HealthPage, index: usize, open: bool) -> String {
    let entry = &page.entries[index];
    let (name, folder) = entry.paths.first().map_or(("", ""), |p| split_path(p));
    let figure = match (entry.chars, entry.paths.len()) {
        (Some(chars), _) => format!("{} characters", num(chars as i64)),
        (None, n) if n > 1 => count(n, "document", "documents"),
        _ => String::new(),
    };
    let place = if entry.paths.is_empty() {
        r#"<span class="dir">No path</span>"#.to_owned()
    } else {
        format!(
            r#"<span class="fn">{}</span><span class="dir">{}</span>{}"#,
            escape(name),
            escape(folder),
            match entry.paths.len() {
                1 => String::new(),
                n => format!(r#"<span class="muted">+{} more</span>"#, n - 1),
            }
        )
    };
    let mut out = format!(
        "<details class=\"hf s-{}\" id=\"f-{index}\"{}><summary>\
         <span class=\"hf-head\">{IC_CARET}{}<code class=\"kind\">{}</code>\
         <span class=\"hf-fig\">{}</span></span>\
         <span class=\"hf-title\">{}</span><span class=\"hf-where\">{place}</span></summary>\
         <div class=\"hf-body\"><h3>What was found</h3><p>{}</p>",
        entry.severity.slug(),
        if open { " open" } else { "" },
        badge(entry.severity.badge(), entry.severity.label()),
        escape(&entry.kind),
        escape(&figure),
        escape(&title(&entry.kind)),
        escape(&entry.detail),
    );
    if let Some(code) = &entry.code {
        let _ = write!(
            out,
            r#"<p class="hf-note">Code <code>{}</code></p>"#,
            escape(code)
        );
    }
    if !entry.paths.is_empty() {
        let _ = write!(
            out,
            "<h3>{}</h3><ul class=\"hf-paths\">",
            if entry.paths.len() == 1 {
                "Path"
            } else {
                "Paths"
            }
        );
        for path in &entry.paths {
            let _ = write!(out, "<li><code>{}</code></li>", escape(path));
        }
        out.push_str("</ul>");
    }
    if let Some(shared) = page.shared.get(&index) {
        out.push_str(&context(shared));
    }
    let _ = write!(
        out,
        r#"<div class="hf-next"><h3>{}</h3><p>{}</p>{}</div></div></details>"#,
        if entry.severity == Severity::Information {
            "No action needed"
        } else {
            "Suggested fix"
        },
        escape(&entry.next_step),
        if entry.kind == "shared_paragraph" {
            example(entry)
        } else {
            String::new()
        },
    );
    out
}

fn pages(page: &HealthPage) -> String {
    let selection = &page.selection;
    if selection.pages <= 1 {
        return String::new();
    }
    let link = |label: &str, to: usize| {
        if (1..=selection.pages).contains(&to) {
            format!(
                r#"<a href="{}">{label}</a>"#,
                page.filter.with_page(to).href()
            )
        } else {
            format!(r#"<span aria-disabled="true">{label}</span>"#)
        }
    };
    format!(
        r#"<nav class="run-pages" aria-label="Finding pages">{}<span>Page {} of {}</span>{}</nav>"#,
        link("Previous", selection.page - 1),
        selection.page,
        selection.pages,
        link("Next", selection.page + 1),
    )
}

fn empty(page: &HealthPage) -> String {
    let filter = &page.filter;
    if page.entries.is_empty() {
        return "<p class=\"empty\">No findings. The index holds no error, advisory or size \
                notice.</p>"
            .to_owned();
    }
    if filter.kind.is_none() && filter.text.is_empty() {
        let what = match filter.severity {
            Some(Severity::Error) => "No errors.",
            Some(Severity::Advisory) => "No advisories.",
            Some(Severity::Information) => "No informational notices.",
            None => "No findings.",
        };
        return format!(r#"<p class="empty">{what}</p>"#);
    }
    "<p class=\"empty\">No finding matches these filters. \
     <a href=\"/health\">Clear filters</a></p>"
        .to_owned()
}

/// The page, without the frame.
pub(crate) fn render(page: &HealthPage) -> String {
    let selection = &page.selection;
    let errors = page.total(Severity::Error);
    let pill = if errors == 0 {
        r#"<span class="pill p-ok"><span class="dot"></span>No structural errors</span>"#.to_owned()
    } else {
        format!(
            r#"<span class="pill p-warn"><span class="dot"></span>{}</span>"#,
            count(errors, "error", "errors")
        )
    };
    let mut out = format!(
        "<div class=\"sb hp\"><header class=\"hd\"><h1>Health</h1>{pill}\
         <span class=\"muted\">{}</span><span class=\"when\">Read-only</span></header>",
        count(page.entries.len(), "finding", "findings"),
    );
    if page.index.index_ready && page.index.index_stale {
        out.push_str(
            "<p class=\"notice\" role=\"status\">The index lags the Vault, so this list may be \
             out of date. Open <a href=\"/status\">Status</a> or run \
             <code>second-brain index</code> to refresh it.</p>",
        );
    }
    out.push_str(&tabs(page));
    if !page.never_checked.is_empty() {
        let _ = write!(
            out,
            "<p class=\"cap\">Current notes and account pages without a <code>verified</code> day: \
             {}. Health reads structure and dates; it does not say whether a statement is true.</p>",
            escape(&crate::status::by_area(&page.never_checked)),
        );
    }
    out.push_str("<section class=\"card\"><div class=\"ch\"><h2>Findings</h2>");
    let first = (selection.page - 1) * PAGE_LEN;
    let _ = write!(
        out,
        r#"<span class="muted" role="status">{}</span>{}</div>"#,
        if selection.visible.is_empty() {
            "None shown".to_owned()
        } else if selection.matched == selection.visible.len() {
            format!("{} shown", count(selection.matched, "finding", "findings"))
        } else {
            format!(
                "{}&ndash;{} of {}",
                first + 1,
                first + selection.visible.len(),
                count(selection.matched, "finding", "findings")
            )
        },
        pages(page),
    );
    out.push_str(&search_form(page));
    out.push_str(&kinds(page));
    if selection.visible.is_empty() {
        out.push_str(&empty(page));
    } else {
        out.push_str(r#"<div class="hp-list">"#);
        let open = selection.visible.len() == 1;
        for &index in &selection.visible {
            out.push_str(&finding(page, index, open));
        }
        out.push_str("</div>");
    }
    out.push_str(
        "</section><p class=\"foot\"><a href=\"/status\">&larr; Back to Status</a> &middot; \
         This page only reads the index. It changes no document and opens none by address.</p>\
         </div>",
    );
    out
}

#[cfg(test)]
mod tests {
    use sb_core::documents::size::SizeNotice;
    use sb_core::health::Finding;
    use sb_core::storage::{Db, Storage};

    use super::*;

    const SHARED: &str = "Ask one question at a time and wait for the answer before any feedback.";

    fn finding(kind: &str, paths: &[&str], detail: &str) -> Finding {
        Finding {
            kind: kind.to_owned(),
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            detail: detail.to_owned(),
            next_step: health::next_step(kind).to_owned(),
            code: None,
        }
    }

    fn notice(path: &str, chars: usize) -> SizeNotice {
        SizeNotice {
            path: path.to_owned(),
            chars,
            soft_limit: 8_000,
            detail: "A hub lists its documents and is kept whole.".to_owned(),
        }
    }

    fn report(
        errors: Vec<Finding>,
        advisories: Vec<Finding>,
        information: Vec<SizeNotice>,
    ) -> HealthReport {
        HealthReport {
            owner: None,
            verdict: health::verdict(errors.len()),
            never_checked: BTreeMap::new(),
            error_count: errors.len(),
            advisory_count: advisories.len(),
            information_count: information.len(),
            errors,
            advisories,
            information,
            index: IndexStatus {
                index_ready: true,
                ..IndexStatus::default()
            },
        }
    }

    fn filter(severity: Option<&str>, kind: Option<&str>, text: Option<&str>) -> Filter {
        Filter::parse(severity, kind, text, None)
    }

    fn rendered(report: &HealthReport, filter: Filter) -> String {
        render(&HealthPage::new(report, filter))
    }

    fn mixed() -> HealthReport {
        report(
            vec![
                finding(
                    "shared_paragraph",
                    &["Notes/guide/part-one.md", "Notes/guide/part-two.md"],
                    "A paragraph of at least 40 characters stands verbatim at \
                     Notes/guide/part-one.md:8, Notes/guide/part-two.md:8.",
                ),
                Finding {
                    next_step: "Compare the dated sources and keep both claims.".to_owned(),
                    ..finding(
                        "evidence_conflict",
                        &["Notes/sources/report.md", "Notes/sources/survey.md"],
                        "site-count: 2 active claims disagree. 12 sites vs 14 sites",
                    )
                },
            ],
            vec![
                finding(
                    "doc_soft_limit",
                    &["Notes/long.md"],
                    "The document has 12681 characters, over the soft limit of 8000.",
                ),
                Finding {
                    next_step: "Check the cited source and keep the gap open.".to_owned(),
                    ..finding(
                        "open_question",
                        &["Projects/field-guide/plan.md"],
                        "edition: which edition does the second chapter follow?",
                    )
                },
            ],
            vec![notice("Projects/field-guide/README.md", 15_526)],
        )
    }

    #[test]
    fn a_filter_bounds_every_parameter_and_encodes_its_address() {
        assert_eq!(Filter::parse(None, None, None, None).href(), "/health");
        for unknown in ["", "errors", "ERROR", "<x>", "error "] {
            assert_eq!(
                filter(Some(unknown), None, None).severity,
                None,
                "{unknown}"
            );
        }
        for severity in Severity::ALL {
            assert_eq!(
                filter(Some(severity.slug()), None, None).severity,
                Some(severity)
            );
        }
        for page in ["0", "-1", "abc", "1.5", "99999999999999999999999999", ""] {
            assert_eq!(
                Filter::parse(None, None, None, Some(page)).page,
                1,
                "{page}"
            );
        }
        assert_eq!(Filter::parse(None, None, None, Some("3")).page, 3);
        let long = "k".repeat(KIND_CHARS + 40);
        let f = filter(None, Some(&long), Some(&"é".repeat(TEXT_CHARS + 40)));
        assert_eq!(f.kind.as_deref().map(str::len), Some(KIND_CHARS));
        assert_eq!(f.text.chars().count(), TEXT_CHARS);
        let f = filter(None, Some("  \n "), Some(" a\u{0}b\r\n\u{1b}[31m "));
        assert_eq!((f.kind.as_deref(), f.text.as_str()), (None, "ab[31m"));

        let f = Filter::parse(
            Some("advisory"),
            Some("a b&<x>'\""),
            Some("?q=1#/../é"),
            Some("2"),
        );
        assert_eq!(
            f.href(),
            "/health?severity=advisory&amp;kind=a%20b%26%3Cx%3E%27%22\
             &amp;q=%3Fq%3D1%23%2F..%2F%C3%A9&amp;page=2"
        );
        // Changing the severity or the kind starts from the first page.
        assert_eq!(
            f.with_severity(None).href(),
            "/health?q=%3Fq%3D1%23%2F..%2F%C3%A9"
        );
        assert_eq!(
            f.with_kind(Some("open_question")).href(),
            "/health?severity=advisory&amp;kind=open_question&amp;q=%3Fq%3D1%23%2F..%2F%C3%A9"
        );
    }

    #[test]
    fn entries_keep_the_report_order_and_measure_sizes() {
        let entries = entries(&mixed());
        let shape: Vec<(Severity, &str, Option<usize>)> = entries
            .iter()
            .map(|e| (e.severity, e.kind.as_str(), e.chars))
            .collect();
        assert_eq!(
            shape,
            [
                (Severity::Error, "shared_paragraph", None),
                (Severity::Error, "evidence_conflict", None),
                (Severity::Advisory, "doc_soft_limit", Some(12_681)),
                (Severity::Advisory, "open_question", None),
                (Severity::Information, SIZE_KIND, Some(15_526)),
            ]
        );
        let size = entries.last().unwrap();
        assert_eq!(size.paths, ["Projects/field-guide/README.md"]);
        assert_eq!(
            size.detail,
            "The document has 15526 characters, over the soft limit of 8000."
        );
        assert_eq!(
            size.next_step,
            "A hub lists its documents and is kept whole."
        );
    }

    #[test]
    fn a_selection_counts_filters_and_pages() {
        let advisories: Vec<Finding> = (0..120)
            .map(|i| {
                finding(
                    if i % 2 == 0 {
                        "orphan_note"
                    } else {
                        "stale_verified"
                    },
                    &[&format!("Notes/Topic-{i:03}.md")],
                    "A synthetic advisory.",
                )
            })
            .collect();
        let report = report(
            vec![
                finding(
                    "uncommitted",
                    &["Notes/a.md"],
                    "The current bytes differ from Git.",
                ),
                finding(
                    "uncommitted",
                    &["Notes/b.md"],
                    "The current bytes differ from Git.",
                ),
            ],
            advisories,
            vec![notice("Notes/hub.md", 9_000)],
        );
        let entries = entries(&report);
        let all = Selection::new(&entries, &Filter::default());
        assert_eq!(
            (all.in_severity, all.matched, all.pages, all.page),
            (123, 123, 3, 1)
        );
        assert_eq!(all.visible, (0..PAGE_LEN).collect::<Vec<_>>());
        assert_eq!(
            all.kinds,
            [
                (SIZE_KIND.to_owned(), 1),
                ("orphan_note".to_owned(), 60),
                ("stale_verified".to_owned(), 60),
                ("uncommitted".to_owned(), 2),
            ]
        );
        let last = Selection::new(&entries, &Filter::parse(None, None, None, Some("3")));
        assert_eq!((last.page, last.visible.len()), (3, 23));
        assert_eq!(
            last.visible.last(),
            Some(&122),
            "every finding is on some page"
        );
        let beyond = Selection::new(&entries, &Filter::parse(None, None, None, Some("99")));
        assert_eq!((beyond.page, beyond.visible.len()), (3, 23));

        let errors = Selection::new(&entries, &filter(Some("error"), None, None));
        assert_eq!(
            (errors.in_severity, errors.matched, errors.pages),
            (2, 2, 1)
        );
        assert_eq!(errors.kinds, [("uncommitted".to_owned(), 2)]);
        let kind = Selection::new(
            &entries,
            &filter(Some("advisory"), Some("orphan_note"), None),
        );
        assert_eq!((kind.in_severity, kind.matched, kind.pages), (120, 60, 2));
        // A kind of another severity matches nothing, and so does an unknown one.
        for (severity, name) in [(Some("error"), "orphan_note"), (None, "no_such_kind")] {
            let none = Selection::new(&entries, &filter(severity, Some(name), None));
            assert_eq!((none.matched, none.pages, none.page), (0, 1, 1));
            assert!(none.visible.is_empty());
        }
        // The text matches paths, kinds, titles and details, whatever the case.
        for (text, matched) in [
            ("topic-007", 1),
            ("NOTES/B.MD", 1),
            ("differ from git", 2),
            ("kept whole", 1),
            ("a note has no links", 60),
            ("nothing has this", 0),
        ] {
            let found = Selection::new(&entries, &filter(None, None, Some(text)));
            assert_eq!(found.matched, matched, "{text}");
        }
    }

    #[test]
    fn the_page_lists_counts_paths_details_and_advice() {
        let page = rendered(&mixed(), Filter::default());
        for needle in [
            r#"<div class="sb hp">"#,
            "<h1>Health</h1>",
            r#"<span class="pill p-warn"><span class="dot"></span>2 errors</span>"#,
            r#"<span class="muted">5 findings</span>"#,
            r#"<nav class="hp-sev" aria-label="Severity">"#,
            r#"<a class="t-all" href="/health" aria-current="true"><span>All</span><b>5</b></a>"#,
            r#"<a class="t-error" href="/health?severity=error"><span>Errors</span><b>2</b></a>"#,
            r#"<a class="t-advisory" href="/health?severity=advisory"><span>Advisories</span><b>2</b></a>"#,
            r#"<a class="t-info" href="/health?severity=info"><span>Information</span><b>1</b></a>"#,
            r#"<span class="muted" role="status">5 findings shown</span>"#,
            r#"<form class="hp-q" method="get" action="/health" role="search""#,
            r#"<label for="hp-text">Filter by path or text</label>"#,
            r#"<a class="chip" href="/health" aria-current="true">All kinds <b>5</b></a>"#,
            r#"href="/health?kind=shared_paragraph" title="Documents repeat the same paragraph"><code>shared_paragraph</code> <b>1</b></a>"#,
            r#"<details class="hf s-error" id="f-0"><summary>"#,
            r#"<span class="hf-fig">2 documents</span>"#,
            r#"<span class="hf-title">Documents repeat the same paragraph</span>"#,
            r#"<span class="fn">part-one.md</span><span class="dir">Notes/guide</span><span class="muted">+1 more</span>"#,
            "<h3>Paths</h3><ul class=\"hf-paths\"><li><code>Notes/guide/part-one.md</code></li>\
             <li><code>Notes/guide/part-two.md</code></li></ul>",
            "stands verbatim at Notes/guide/part-one.md:8, Notes/guide/part-two.md:8.",
            "<h3>Suggested fix</h3><p>Keep the paragraph in the document that owns its topic",
            "<pre class=\"hp-code\">See [[Notes/guide/part-one]].</pre>",
            r#"<span class="hf-fig">12,681 characters</span>"#,
            "<h3>Path</h3><ul class=\"hf-paths\"><li><code>Notes/long.md</code></li></ul>",
            r#"<details class="hf s-info" id="f-4"><summary>"#,
            r#"<span class="hf-title">A long document is kept whole</span>"#,
            "<h3>No action needed</h3><p>A hub lists its documents and is kept whole.</p>",
            r#"<a href="/status">&larr; Back to Status</a>"#,
        ] {
            assert!(page.contains(needle), "{needle}\n{page}");
        }
        assert_eq!(page.matches("<details class=\"hf ").count(), 5);
        assert!(
            !page.contains("<details class=\"hf s-error\" id=\"f-0\" open"),
            "{page}"
        );
        // No context was collected, so none is drawn, and nothing asks for a second page.
        assert!(!page.contains("Copies in context"), "{page}");
        assert!(!page.contains("run-pages"), "{page}");
        assert!(!page.contains("Clear filters"), "{page}");
        assert!(!page.contains("style="), "{page}");
        assert!(!page.contains("The index lags"), "{page}");
    }

    #[test]
    fn the_new_generic_kinds_are_titled_filterable_and_show_every_source() {
        let report = mixed();
        let all = rendered(&report, Filter::default());
        for needle in [
            r#"href="/health?kind=evidence_conflict" title="Sources disagree"><code>evidence_conflict</code> <b>1</b></a>"#,
            r#"href="/health?kind=open_question" title="A question is open"><code>open_question</code> <b>1</b></a>"#,
            r#"<code class="kind">evidence_conflict</code>"#,
            r#"<span class="hf-title">Sources disagree</span>"#,
            r#"<code class="kind">open_question</code>"#,
            r#"<span class="hf-title">A question is open</span>"#,
        ] {
            assert!(all.contains(needle), "{needle}\n{all}");
        }

        let conflict = rendered(&report, filter(None, Some("evidence_conflict"), None));
        assert_eq!(conflict.matches("<details class=\"hf ").count(), 1);
        for needle in [
            // The only match opens.
            r#"<details class="hf s-error" id="f-1" open><summary>"#,
            r#"<span class="badge b-bad">"#,
            "<p>site-count: 2 active claims disagree. 12 sites vs 14 sites</p>",
            "<li><code>Notes/sources/report.md</code></li><li><code>Notes/sources/survey.md</code></li>",
            "<h3>Suggested fix</h3><p>Compare the dated sources and keep both claims.</p>",
            r#"<input type="hidden" name="kind" value="evidence_conflict">"#,
            r#"href="/health?kind=evidence_conflict" aria-current="true""#,
            r#"<a class="cta" href="/health">Clear filters</a>"#,
            r#"<span class="muted" role="status">1 finding shown</span>"#,
        ] {
            assert!(conflict.contains(needle), "{needle}\n{conflict}");
        }
        assert!(!conflict.contains("which edition"), "{conflict}");
        // Only a shared paragraph gets a link example.
        assert!(!conflict.contains("hp-ex"), "{conflict}");

        let question = rendered(&report, filter(Some("advisory"), None, Some("EDITION")));
        assert_eq!(question.matches("<details class=\"hf ").count(), 1);
        for needle in [
            r#"<details class="hf s-advisory" id="f-3" open><summary>"#,
            "<p>edition: which edition does the second chapter follow?</p>",
            "<h3>Suggested fix</h3><p>Check the cited source and keep the gap open.</p>",
            "<li><code>Projects/field-guide/plan.md</code></li>",
            r#"<input type="hidden" name="severity" value="advisory">"#,
            r#"name="q" value="EDITION""#,
            r#"href="/health?severity=advisory&amp;kind=open_question&amp;q=EDITION""#,
        ] {
            assert!(question.contains(needle), "{needle}\n{question}");
        }

        assert_eq!(title("brand_new-kind"), "Brand new kind");
        assert_eq!(title(""), "Finding");
        let unknown = rendered(
            &self::report(
                vec![finding("brand_new_kind", &[], "Something new.")],
                Vec::new(),
                Vec::new(),
            ),
            Filter::default(),
        );
        for needle in [
            r#"<span class="hf-title">Brand new kind</span>"#,
            r#"<span class="dir">No path</span>"#,
            "<p>Something new.</p>",
        ] {
            assert!(unknown.contains(needle), "{needle}\n{unknown}");
        }
        assert!(!unknown.contains("<h3>Path"), "{unknown}");
    }

    #[test]
    fn the_page_escapes_every_dynamic_value() {
        let script = "<script>alert('x')</script>";
        let mut bad = finding(
            "<img src=x onerror=alert(1)>",
            &[
                "Notes/<script>alert('x')</script>.md",
                "Notes/\"><svg onload=alert(2)>/b.md",
            ],
            "\"><svg onload=alert(3)> & <b>bold</b> [x](javascript:alert(4))",
        );
        bad.next_step = format!("{script} then </details></div>");
        bad.code = Some("<i>code</i>".to_owned());
        let mut shared = finding(
            "shared_paragraph",
            &["Notes/<a>.md", "Notes/<b>.md"],
            "A paragraph stands verbatim at Notes/<a>.md:3, Notes/<b>.md:3.",
        );
        shared.next_step = "Keep one <copy>.".to_owned();
        let report = report(
            vec![bad, shared],
            Vec::new(),
            vec![notice("Notes/<hub>.md", 9_000)],
        );
        let mut page = HealthPage::new(
            &report,
            Filter::parse(
                Some("\"><script>"),
                Some("'\"><img src=x>"),
                Some("\"><script>alert(5)</script>"),
                Some("<1>"),
            ),
        );
        // Nothing matches that kind, so render once narrowed and once with every finding.
        let narrowed = render(&page);
        page.filter.kind = None;
        page.filter.text.clear();
        page.selection = Selection::new(&page.entries, &page.filter);
        page.shared.insert(
            1,
            Shared {
                copies: vec![
                    Copy {
                        path: "Notes/<a>.md".to_owned(),
                        line: 3,
                        lines: vec![
                            ContextLine {
                                number: 2,
                                text: "# <h1>Heading</h1> **bold** [x](javascript:alert(6))"
                                    .to_owned(),
                                shared: false,
                                clipped: false,
                            },
                            ContextLine {
                                number: 3,
                                text: format!("{script} &amp; \u{202e}reversed\u{1b}[31m"),
                                shared: true,
                                clipped: true,
                            },
                        ],
                        longer: true,
                    },
                    Copy {
                        path: "Notes/<b>.md".to_owned(),
                        line: 3,
                        lines: Vec::new(),
                        longer: false,
                    },
                ],
                more: 2,
            },
        );
        let full = render(&page);
        for page in [&narrowed, &full] {
            for raw in [
                "<script",
                "</script",
                "<img",
                "<svg onload",
                "<b>bold",
                "<i>",
                "<h1>Heading",
                "<a>",
                "<copy>",
                "<hub>",
                "href=\"javascript",
                "\u{202e}",
                "\u{1b}",
                "style=",
                " on",
            ] {
                // Attribute-shaped text survives only inside escaped markup.
                if raw == " on" {
                    for handler in [" onerror=\"", " onload=\"", " onclick="] {
                        assert!(!page.contains(handler), "{handler}\n{page}");
                    }
                    continue;
                }
                assert!(!page.contains(raw), "{raw}\n{page}");
            }
            assert_eq!(page.matches("<form").count(), 1, "{page}");
            assert_eq!(page.matches("</section>").count(), 1, "{page}");
        }
        for needle in [
            r#"name="kind" value="&#39;&quot;&gt;&lt;img src=x&gt;""#,
            r#"name="q" value="&quot;&gt;&lt;script&gt;alert(5)&lt;/script&gt;""#,
            "<code>&#39;&quot;&gt;&lt;img src=x&gt;</code> <b>0</b></a>",
            "No finding matches these filters.",
        ] {
            assert!(narrowed.contains(needle), "{needle}\n{narrowed}");
        }
        for needle in [
            r#"<code class="kind">&lt;img src=x onerror=alert(1)&gt;</code>"#,
            "kind=%3Cimg%20src%3Dx%20onerror%3Dalert%281%29%3E",
            "<li><code>Notes/&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;.md</code></li>",
            "<li><code>Notes/&quot;&gt;&lt;svg onload=alert(2)&gt;/b.md</code></li>",
            "<p>&quot;&gt;&lt;svg onload=alert(3)&gt; &amp; &lt;b&gt;bold&lt;/b&gt; [x](javascript:alert(4))</p>",
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; then &lt;/details&gt;&lt;/div&gt;",
            "<code>&lt;i&gt;code&lt;/i&gt;</code>",
            "<figcaption><code>Notes/&lt;a&gt;.md</code><span class=\"muted\">line 3</span></figcaption>",
            // Markdown and markup in a document's lines stay text.
            r#"<div class="ln"><span class="no">2</span><span class="lt"># &lt;h1&gt;Heading&lt;/h1&gt; **bold** [x](javascript:alert(6))</span></div>"#,
            "<div class=\"ln same\"><span class=\"no\">3</span><span class=\"lt\">\
             <span class=\"vh\">Shared: </span>&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; \
             &amp;amp; \\u{202e}reversed\\x1b[31m\
             <span class=\"cut\" title=\"The line is longer than shown\">&hellip;</span></span></div>",
            "The paragraph continues.",
            "The index holds no text for these lines.",
            "2 more copies without a context here",
            "<pre class=\"hp-code\">See [[Notes/&lt;a&gt;]].</pre>",
            "<p>Keep one &lt;copy&gt;.</p>",
            "<li><code>Notes/&lt;hub&gt;.md</code></li>",
        ] {
            assert!(full.contains(needle), "{needle}\n{full}");
        }
    }

    #[test]
    fn empty_filtered_and_stale_states_say_what_they_show() {
        let none = rendered(
            &report(Vec::new(), Vec::new(), Vec::new()),
            Filter::default(),
        );
        for needle in [
            r#"<span class="pill p-ok"><span class="dot"></span>No structural errors</span>"#,
            r#"<span class="muted">0 findings</span>"#,
            r#"<a class="t-error zero" href="/health?severity=error"><span>Errors</span><b>0</b></a>"#,
            r#"<span class="muted" role="status">None shown</span>"#,
            "No findings. The index holds no error, advisory or size notice.",
        ] {
            assert!(none.contains(needle), "{needle}\n{none}");
        }
        assert!(!none.contains("hp-kinds"), "{none}");
        assert!(!none.contains("<details"), "{none}");

        let only_advice = report(
            Vec::new(),
            vec![finding("orphan_note", &["Notes/alone.md"], "No body link.")],
            Vec::new(),
        );
        for (severity, message) in [
            ("error", "<p class=\"empty\">No errors.</p>"),
            ("info", "<p class=\"empty\">No informational notices.</p>"),
        ] {
            let page = rendered(&only_advice, filter(Some(severity), None, None));
            assert!(page.contains(message), "{page}");
            assert!(
                page.contains(r#"<a class="cta" href="/health">Clear filters</a>"#),
                "{page}"
            );
            assert!(!page.contains("<details"), "{page}");
        }
        let missed = rendered(&only_advice, filter(Some("advisory"), None, Some("zzz")));
        assert!(
            missed.contains("No finding matches these filters."),
            "{missed}"
        );
        assert!(
            missed.contains(r#"<a class="t-advisory" href="/health?severity=advisory&amp;q=zzz" aria-current="true">"#),
            "{missed}"
        );
        // The other severities keep the text, so the reader can look for it there.
        assert!(
            missed.contains(r#"href="/health?severity=error&amp;q=zzz""#),
            "{missed}"
        );

        let mut stale = only_advice.clone();
        stale.index.index_stale = true;
        let page = rendered(&stale, Filter::default());
        assert!(
            page.contains("<p class=\"notice\" role=\"status\">The index lags the Vault"),
            "{page}"
        );
    }

    #[test]
    fn paging_reaches_every_finding_and_keeps_the_filters() {
        let advisories: Vec<Finding> = (0..PAGE_LEN * 2 + 7)
            .map(|i| {
                finding(
                    "orphan_note",
                    &[&format!("Notes/n-{i:03}.md")],
                    "No body link.",
                )
            })
            .collect();
        let report = report(Vec::new(), advisories, Vec::new());
        let mut seen = 0;
        for (number, range, older, newer) in [
            (1, "1&ndash;50 of 107 findings", None, Some(2)),
            (2, "51&ndash;100 of 107 findings", Some(1), Some(3)),
            (3, "101&ndash;107 of 107 findings", Some(2), None),
        ] {
            let page = rendered(
                &report,
                Filter::parse(
                    Some("advisory"),
                    None,
                    Some("notes/"),
                    Some(&number.to_string()),
                ),
            );
            seen += page.matches("<details class=\"hf ").count();
            assert!(page.contains(range), "{range}\n{page}");
            assert!(
                page.contains(&format!("<span>Page {number} of 3</span>")),
                "{page}"
            );
            let link = |label: &str, to: Option<usize>| match to {
                Some(1) => {
                    format!(r#"<a href="/health?severity=advisory&amp;q=notes%2F">{label}</a>"#)
                }
                Some(to) => format!(
                    r#"<a href="/health?severity=advisory&amp;q=notes%2F&amp;page={to}">{label}</a>"#
                ),
                None => format!(r#"<span aria-disabled="true">{label}</span>"#),
            };
            assert!(page.contains(&link("Previous", older)), "{page}");
            assert!(page.contains(&link("Next", newer)), "{page}");
        }
        assert_eq!(seen, 107);
        let last = rendered(&report, Filter::parse(None, None, None, Some("400")));
        assert!(last.contains("<span>Page 3 of 3</span>"), "{last}");
        assert!(last.contains(r#"id="f-106""#), "{last}");
    }

    fn index() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let search = Storage {
            state_path: dir.path().to_owned(),
            vault_id: "00000000-0000-4000-8000-000000000001".to_owned(),
        }
        .open(Db::Search)
        .unwrap();
        (dir, search)
    }

    /// Indexes a note as the chunker stores it: one chunk per run of lines between blank lines,
    /// with a paragraph hash for every run in `shared`.
    fn note(search: &Connection, id: i64, path: &str, text: &str, shared: &[(usize, &str)]) {
        search
            .execute(
                "INSERT INTO notes(id, path, folder, stem, title, role, area, scope, standing, \
                 summary, char_count, signature, revision, mtime_ns, ctime_ns, size) \
                 VALUES (?1, ?2, 'Notes', 'n', 'N', 'note', 'Notes', 'Notes', 'active', \
                 'Summary.', 10, 'sig', 'rev', 0, 0, 10)",
                rusqlite::params![id, path],
            )
            .unwrap();
        let lines: Vec<&str> = text.split('\n').collect();
        let mut ord = 1;
        let mut start = 0;
        while start < lines.len() {
            if lines[start].trim().is_empty() {
                start += 1;
                continue;
            }
            let mut end = start;
            while end + 1 < lines.len() && !lines[end + 1].trim().is_empty() {
                end += 1;
            }
            search
                .execute(
                    "INSERT INTO chunks(note_id, ord, breadcrumb, level, start_line, end_line, \
                     chunk_hash, text) VALUES (?1, ?2, '', 0, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        id,
                        ord,
                        start as i64 + 1,
                        end as i64 + 1,
                        format!("{id}-{ord}"),
                        lines[start..=end].join("\n")
                    ],
                )
                .unwrap();
            ord += 1;
            start = end + 1;
        }
        for (ord, (line, hash)) in shared.iter().enumerate() {
            search
                .execute(
                    "INSERT INTO note_paragraphs(note_id, ord, para_hash, start_line) \
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![id, ord as i64, hash, *line as i64],
                )
                .unwrap();
        }
    }

    fn shared_entry(paths: &[&str], at: &str) -> Entry {
        Entry {
            severity: Severity::Error,
            kind: "shared_paragraph".to_owned(),
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            detail: format!("A paragraph of at least 40 characters stands verbatim at {at}."),
            next_step: health::next_step("shared_paragraph").to_owned(),
            code: None,
            chars: None,
        }
    }

    fn numbers(copy: &Copy) -> Vec<(usize, bool)> {
        copy.lines.iter().map(|l| (l.number, l.shared)).collect()
    }

    #[test]
    fn a_context_holds_only_the_lines_around_a_confirmed_copy() {
        let (_dir, search) = index();
        let one = format!(
            "# Part one\n\nStart a guided session.\n\n## Format\n\nIntroduce a topic.\n{SHARED}\nSummarize the answer.\n\n## Later\n\nA private line far below.\nAnother line.\n\nThe last section."
        );
        let two = format!(
            "{SHARED}\n\n## After\n\nReview corrections together.\n\nUnrelated closing text."
        );
        note(
            &search,
            1,
            "Notes/part-one.md",
            &one,
            &[(7, "hash-a"), (13, "hash-z")],
        );
        note(&search, 2, "Notes/part-two.md", &two, &[(1, "hash-a")]);
        note(
            &search,
            3,
            "Notes/unrelated.md",
            "A secret unrelated paragraph.",
            &[(1, "hash-u")],
        );

        let entry = shared_entry(
            &["Notes/part-one.md", "Notes/part-two.md"],
            "Notes/part-one.md:7, Notes/part-two.md:1",
        );
        let shared = shared_context(&search, &entry).unwrap().unwrap();
        assert_eq!(shared.more, 0);
        let [first, second] = shared.copies.as_slice() else {
            panic!("{shared:?}");
        };
        assert_eq!(
            (first.path.as_str(), first.line, first.longer),
            ("Notes/part-one.md", 7, false)
        );
        // Two lines before, the paragraph's three lines, and two after: the blank line the
        // index does not store, then the next heading. Nothing further of the document.
        assert_eq!(
            numbers(first),
            [
                (5, false),
                (6, false),
                (7, true),
                (8, true),
                (9, true),
                (10, false),
                (11, false)
            ]
        );
        let texts: Vec<&str> = first.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "## Format",
                "",
                "Introduce a topic.",
                SHARED,
                "Summarize the answer.",
                "",
                "## Later"
            ]
        );
        assert_eq!(
            (second.path.as_str(), second.line),
            ("Notes/part-two.md", 1)
        );
        assert_eq!(numbers(second), [(1, true), (2, false), (3, false)]);
        assert_eq!(second.lines[2].text, "## After");
        let all: String = shared
            .copies
            .iter()
            .flat_map(|c| &c.lines)
            .map(|l| l.text.as_str())
            .collect();
        for hidden in ["private line", "last section", "closing text", "secret"] {
            assert!(!all.contains(hidden), "{hidden}: {all}");
        }

        // A detail the index does not spell exactly gets no context: another line, another
        // document, a document outside the finding, or a path the index does not hold.
        for (paths, at) in [
            (
                vec!["Notes/part-one.md", "Notes/part-two.md"],
                "Notes/part-one.md:8, Notes/part-two.md:1",
            ),
            (
                vec!["Notes/part-one.md", "Notes/part-two.md"],
                "Notes/part-one.md:7, Notes/unrelated.md:1",
            ),
            (
                vec!["Notes/part-one.md", "Notes/unrelated.md"],
                "Notes/part-one.md:13, Notes/unrelated.md:1",
            ),
            (
                vec!["Notes/part-one.md", "../../etc/passwd"],
                "Notes/part-one.md:7, ../../etc/passwd:1",
            ),
            (vec!["Notes/part-one.md"], "Notes/part-one.md:7"),
        ] {
            let entry = shared_entry(&paths, at);
            assert_eq!(shared_context(&search, &entry).unwrap(), None, "{at}");
        }
        let many: Vec<String> = (0..=SHARED_PATHS)
            .map(|i| format!("Notes/m-{i}.md"))
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            shared_context(&search, &shared_entry(&many, "Notes/m-0.md:1")).unwrap(),
            None
        );
    }

    #[test]
    fn a_context_is_bounded_in_lines_characters_and_copies() {
        let (_dir, search) = index();
        let wide = "w".repeat(LINE_CHARS * 3);
        let tall: Vec<String> = (0..PARAGRAPH_LINES + 8)
            .map(|i| format!("Line {i}."))
            .collect();
        let text = format!(
            "Lead.\n\n{wide}é\ncrlf line\r\n\n{}\n\nTail.",
            tall.join("\n")
        );
        note(
            &search,
            1,
            "Notes/big.md",
            &text,
            &[(3, "wide"), (6, "tall")],
        );
        // A line the chunker stored in two pieces reads as one line.
        search
            .execute(
                "INSERT INTO chunks(note_id, ord, breadcrumb, level, start_line, end_line, \
                 chunk_hash, text) VALUES (1, 90, '', 0, 40, 40, 'p1', 'first half, '), \
                 (1, 91, '', 0, 40, 40, 'p2', 'second half')",
                [],
            )
            .unwrap();

        let (lines, longer) = lines_around(&search, "Notes/big.md", 3).unwrap();
        assert!(!longer);
        assert_eq!(
            lines
                .iter()
                .map(|l| (l.number, l.shared, l.clipped))
                .collect::<Vec<_>>(),
            [
                (1, false, false),
                (2, false, false),
                (3, true, true),
                (4, true, false),
                (5, false, false),
                (6, false, false),
            ]
        );
        assert_eq!(lines[2].text, "w".repeat(LINE_CHARS));
        assert_eq!(lines[3].text, "crlf line");

        let (lines, longer) = lines_around(&search, "Notes/big.md", 6).unwrap();
        assert!(longer, "the paragraph runs past the lines shown");
        assert_eq!(lines.len(), CONTEXT_LINES + PARAGRAPH_LINES);
        assert_eq!(lines.first().map(|l| l.number), Some(4));
        let last = lines.last().unwrap();
        assert_eq!((last.number, last.shared), (6 + PARAGRAPH_LINES - 1, true));
        assert_eq!(last.text, format!("Line {}.", PARAGRAPH_LINES - 1));

        let (lines, _) = lines_around(&search, "Notes/big.md", 40).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "first half, second half");

        // A blank or missing line is no paragraph: the copy keeps its place without text.
        for (path, line) in [
            ("Notes/big.md", 2),
            ("Notes/big.md", 900),
            ("Notes/none.md", 1),
        ] {
            assert_eq!(
                lines_around(&search, path, line).unwrap(),
                (Vec::new(), false),
                "{path}:{line}"
            );
        }

        let paths: Vec<String> = (0..COPIES + 3)
            .map(|i| format!("Notes/c-{i:02}.md"))
            .collect();
        for (i, path) in paths.iter().enumerate() {
            note(
                &search,
                10 + i as i64,
                path,
                &format!("# C\n\n{SHARED}"),
                &[(3, "copies")],
            );
        }
        let at: Vec<String> = paths.iter().map(|p| format!("{p}:3")).collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let shared = shared_context(&search, &shared_entry(&refs, &at.join(", ")))
            .unwrap()
            .unwrap();
        assert_eq!((shared.copies.len(), shared.more), (COPIES, 3));
        assert!(
            shared
                .copies
                .iter()
                .all(|c| c.lines.len() == 3 && c.line == 3)
        );
    }
}
