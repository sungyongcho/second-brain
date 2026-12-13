//! Markdown body reading.
//!
//! Core reads the body's structure itself, line by line (ATX headings, backtick and tilde fences,
//! pipe tables), and cross-checks that reading against CommonMark (`pulldown-cmark` with tables):
//! wherever the two disagree, or wherever the body uses a form Core does not admit (an HTML block
//! other than a one-line comment, a table inside a container, a link reference definition, a
//! setext heading, an indented code block at the top level), the document is refused with
//! `structure_form`. Wikilinks and Markdown links are scanned on the raw lines of every
//! paragraph, heading and table cell, with byte offsets into the whole text so links can be
//! rewritten in place.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::LazyLock;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use super::text::line_number;
use super::types::Code;
use super::yaml::Style;

/// Blockquotes and list items nested deeper than this refuse the document.
pub const MAX_CONTAINERS: usize = 10;

const SPACE: [char; 2] = [' ', '\t'];

/// Presentation conventions shared by navigation and split planning, never by the timeline.
pub const OVERVIEW_HEADINGS: &[&str] = &[
    "Current Picture",
    "Current State",
    "Current Status",
    "Current Configuration",
    "Observed State",
    "Status",
    "Summary",
    "Overview",
    "Outcome",
];

/// The first nonblank line opts a section in only if a preview follows it.
pub fn marked_overview(content: &str) -> Option<&str> {
    let (first, rest) = content.trim().split_once('\n')?;
    (first.trim_end() == "<!-- sb-overview -->").then(|| rest.trim_start())
}

/// Whether a line holds nothing but spaces and tabs.
pub fn is_blank(line: &str) -> bool {
    line.trim_matches(SPACE).is_empty()
}

/// One body line. Offsets are bytes into the whole text; `end` is past the line terminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub index: usize,
    pub number: usize,
    pub start: usize,
    /// Past the line's content, before its terminator.
    pub stop: usize,
    pub end: usize,
}

impl Line {
    /// The line's content in `text`.
    pub fn text<'a>(&self, text: &'a str) -> &'a str {
        &text[self.start..self.stop]
    }
}

/// A top-level fence and the body line indices of its contents, excluding both delimiters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FencedBlock {
    pub info: String,
    pub lines: Range<usize>,
}

/// An ATX heading. `start` is its line's start, `content_start` past its line, and
/// `section_end` the start of the next heading of the same or a higher level (or the text's end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub level: usize,
    pub text: String,
    pub line: usize,
    pub index: usize,
    pub start: usize,
    pub content_start: usize,
    pub section_end: usize,
}

/// A top-level pipe table: lines `index..stop`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub start: usize,
    pub line: usize,
    pub index: usize,
    pub stop: usize,
    pub header: String,
}

/// A wikilink occurrence. `start`/`end` cover the whole `[[...]]` (with a leading `!` for an
/// embed); `span` covers the target as written, and is `None` where the target cannot be
/// rewritten in place (a frontmatter link folded across lines or written with an escape that
/// does not decode to the target). `place` names the frontmatter key, `None` for the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub target: Option<String>,
    pub anchor: Option<String>,
    pub embed: bool,
    pub line: usize,
    pub start: Option<usize>,
    pub end: Option<usize>,
    pub span: Option<(usize, usize)>,
    pub place: Option<String>,
    pub style: Option<Style>,
}

/// An inline Markdown link `[text](destination)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownLink {
    pub written: String,
    pub destination: String,
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub destination_start: usize,
    pub destination_end: usize,
}

/// A top-level paragraph: `start..end` cover its lines, terminators included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Paragraph {
    pub start: usize,
    pub end: usize,
    pub line: usize,
}

/// A structural refusal found while reading the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyIssue {
    pub code: Code,
    pub detail: String,
    pub line: usize,
}

/// The body as Core reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Body {
    pub body_start: usize,
    pub lines: Vec<Line>,
    /// Index into `headings` of the title: the only H1, on the first non-blank line.
    pub title: Option<usize>,
    pub headings: Vec<Heading>,
    pub tables: Vec<Table>,
    pub code: BTreeSet<usize>,
    pub fences: Vec<FencedBlock>,
    pub links: Vec<Link>,
    pub markdown_links: Vec<MarkdownLink>,
    pub paragraphs: Vec<Paragraph>,
    pub issues: Vec<BodyIssue>,
}

impl Body {
    /// The title heading.
    pub fn title(&self) -> Option<&Heading> {
        self.title.map(|i| &self.headings[i])
    }

    /// The level-2 headings.
    pub fn sections(&self) -> impl Iterator<Item = &Heading> {
        self.headings.iter().filter(|h| h.level == 2)
    }

    /// Any top-level section can opt in, independently of the heading's language.
    /// Unmarked documents keep the conventional overview headings as navigation hints.
    pub fn overview<'t>(&self, text: &'t str) -> Option<(usize, &'t str)> {
        let mut fallback = None;
        let mut best = OVERVIEW_HEADINGS.len();
        for (i, h) in self
            .headings
            .iter()
            .enumerate()
            .filter(|(_, h)| h.level == 2)
        {
            let content = text[h.content_start..h.section_end].trim();
            if content.is_empty() {
                continue;
            }
            if let Some(preview) = marked_overview(content) {
                return Some((i, preview));
            }
            if let Some(rank) = OVERVIEW_HEADINGS[..best]
                .iter()
                .position(|name| h.text.eq_ignore_ascii_case(name))
            {
                best = rank;
                fallback = Some((i, content));
            }
        }
        fallback
    }

    /// The first level-2 heading named `name`.
    pub fn section_named(&self, name: &str) -> Option<&Heading> {
        self.sections().find(|h| h.text == name)
    }

    /// Every level-2 heading named `name`.
    pub fn sections_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Heading> {
        self.sections().filter(move |h| h.text == name)
    }

    /// The top-level paragraphs inside a heading's section.
    pub fn paragraphs_in(&self, heading: &Heading) -> Vec<Paragraph> {
        self.paragraphs
            .iter()
            .filter(|p| heading.content_start <= p.start && p.start < heading.section_end)
            .copied()
            .collect()
    }

    /// The text of every section named `name`, joined and whitespace-folded.
    pub fn joined_sections_folded(&self, text: &str, name: &str) -> String {
        let joined = self
            .sections_named(name)
            .map(|h| &text[h.content_start..h.section_end])
            .collect::<Vec<_>>()
            .join(" ");
        crate::wording::fold_whitespace(&joined)
    }

    /// Headings matching an anchor `A#B`: `B` under `A`, both at level 2 or deeper.
    pub fn anchored(&self, anchor: &str) -> Vec<&Heading> {
        let mut found: Option<&Heading> = None;
        let mut candidates: Vec<&Heading> = self.headings.iter().filter(|h| h.level >= 2).collect();
        let mut matches: Vec<&Heading> = Vec::new();
        for part in anchor.split('#') {
            if let Some(parent) = found {
                candidates.retain(|h| {
                    parent.start < h.start && h.start < parent.section_end && h.level > parent.level
                });
            }
            matches = candidates
                .iter()
                .copied()
                .filter(|h| h.text == part)
                .collect();
            if matches.is_empty() {
                return Vec::new();
            }
            found = Some(matches[0]);
        }
        matches
    }
}

fn split_lines(text: &str, body_start: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut position = body_start;
    let mut number = line_number(text, body_start);
    while position < text.len() {
        let mut stop = position;
        while stop < bytes.len() && bytes[stop] != b'\n' && bytes[stop] != b'\r' {
            stop += 1;
        }
        let end = if stop >= bytes.len() {
            stop
        } else if bytes[stop] == b'\r' && bytes.get(stop + 1) == Some(&b'\n') {
            stop + 2
        } else {
            stop + 1
        };
        lines.push(Line {
            index: lines.len(),
            number,
            start: position,
            stop,
            end,
        });
        position = end;
        number += 1;
    }
    lines
}

/// The level and name of an ATX heading line as Core admits it: one to six `#`, one space, a
/// name that neither starts nor ends with a blank, and no closing `#` sequence.
pub fn read_heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&hashes) || line.as_bytes().get(hashes) != Some(&b' ') {
        return None;
    }
    let name = &line[hashes + 1..];
    let first = name.chars().next()?;
    let last = name.chars().last()?;
    if SPACE.contains(&first) || SPACE.contains(&last) {
        return None;
    }
    let trailing = name.bytes().rev().take_while(|b| *b == b'#').count();
    if trailing > 0 {
        let before = &name[..name.len() - trailing];
        if before.is_empty() || before.ends_with(SPACE) {
            return None;
        }
    }
    Some((hashes, name))
}

/// The cells of a table line with their byte offsets in the line: split on unescaped `|`, the
/// empty cell before a leading pipe and a blank cell after a trailing pipe dropped.
pub fn cell_spans(line: &str) -> Vec<(usize, &str)> {
    let mut parts = Vec::new();
    let (mut start, mut backslashes) = (0usize, 0usize);
    for (position, c) in line.char_indices() {
        if c == '|' && backslashes % 2 == 0 {
            parts.push((start, &line[start..position]));
            start = position + 1;
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
    }
    parts.push((start, &line[start..]));
    if parts.first().is_some_and(|(_, c)| c.is_empty()) {
        parts.remove(0);
    }
    if parts.last().is_some_and(|(_, c)| is_blank(c)) {
        parts.pop();
    }
    parts
}

fn is_delimiter_cell(cell: &str) -> bool {
    let inner = cell.trim_matches(SPACE);
    let inner = inner.strip_prefix(':').unwrap_or(inner);
    let inner = inner.strip_suffix(':').unwrap_or(inner);
    !inner.is_empty() && inner.bytes().all(|b| b == b'-')
}

fn strip_prefix_chars(line: &str) -> &str {
    line.trim_start_matches(|c: char| " \t>*+-0123456789.)".contains(c))
}

/// A line that is one HTML comment and nothing else (after container markers).
pub fn is_comment_line(line: &str) -> bool {
    let Some(rest) = strip_prefix_chars(line).strip_prefix("<!--") else {
        return false;
    };
    match rest.find("-->") {
        Some(at) => rest[at + 3..].chars().all(|c| SPACE.contains(&c)),
        None => false,
    }
}

fn can_open_html(line: &str) -> bool {
    let rest = strip_prefix_chars(line).as_bytes();
    rest.first() == Some(&b'<')
        && rest
            .get(1)
            .is_some_and(|c| matches!(c, b'!' | b'?' | b'/') || c.is_ascii_alphabetic())
}

fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let first = *line.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let run = line.bytes().take_while(|b| *b == first).count();
    (run >= 3).then(|| (first, run, &line[run..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Blank,
    Text,
    Code,
    Heading,
    Table,
    Row,
}

struct Outline {
    kinds: Vec<Kind>,
    headings: Vec<(usize, usize, String)>,
    tables: Vec<(usize, usize)>,
    fences: Vec<FencedBlock>,
    openers: Vec<usize>,
}

fn is_table_start(text: &str, lines: &[Line], index: usize) -> bool {
    let line = lines[index].text(text);
    if !line.starts_with('|') || index + 1 >= lines.len() {
        return false;
    }
    let header = cell_spans(line);
    let delimiter = cell_spans(lines[index + 1].text(text));
    !delimiter.is_empty()
        && header.len() == delimiter.len()
        && delimiter.iter().all(|(_, c)| is_delimiter_cell(c))
}

fn classify(text: &str, lines: &[Line]) -> Outline {
    let mut kinds = Vec::with_capacity(lines.len());
    let (mut headings, mut tables, mut openers) = (Vec::new(), Vec::new(), Vec::new());
    let mut fences: Vec<FencedBlock> = Vec::new();
    let mut open_fence: Option<(u8, usize)> = None;
    let mut table: Option<usize> = None;
    for line in lines {
        let (content, index) = (line.text(text), line.index);
        if let Some((c, len)) = open_fence {
            kinds.push(Kind::Code);
            if let Some((rc, rlen, rest)) = fence(content)
                && rc == c
                && rlen >= len
                && is_blank(rest)
            {
                fences.last_mut().expect("open fence").lines.end = index;
                open_fence = None;
            }
            continue;
        }
        if let Some(start) = table {
            if content.starts_with('|') {
                kinds.push(Kind::Row);
                continue;
            }
            tables.push((start, index));
            table = None;
        }
        if let Some((c, len, rest)) = fence(content)
            && !(c == b'`' && rest.contains('`'))
        {
            kinds.push(Kind::Code);
            open_fence = Some((c, len));
            fences.push(FencedBlock {
                info: rest.trim_matches(SPACE).to_owned(),
                lines: index + 1..lines.len(),
            });
            continue;
        }
        if can_open_html(content) && !is_comment_line(content) {
            openers.push(index);
        }
        if is_blank(content) {
            kinds.push(Kind::Blank);
        } else if let Some((level, name)) = read_heading(content) {
            kinds.push(Kind::Heading);
            headings.push((index, level, name.to_owned()));
        } else if is_table_start(text, lines, index) {
            kinds.push(Kind::Table);
            table = Some(index);
        } else {
            kinds.push(Kind::Text);
        }
    }
    if let Some(start) = table {
        tables.push((start, lines.len()));
    }
    Outline {
        kinds,
        headings,
        tables,
        fences,
        openers,
    }
}

/// A block as CommonMark reads it, by body line indices `first..stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibKind {
    Heading(usize),
    Paragraph,
    Code,
    Html,
    Table,
    Container,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct LibBlock {
    kind: LibKind,
    top: bool,
    first: usize,
    stop: usize,
    /// Blockquotes open around the block.
    quotes: usize,
}

struct LibReading {
    blocks: Vec<LibBlock>,
    /// Inline-bearing blocks (paragraphs, headings, tight list item text) outside tables.
    inline: Vec<LibBlock>,
    /// Lines of reference definitions.
    definitions: Vec<usize>,
    /// The line of the container that first passes [`MAX_CONTAINERS`].
    too_deep: Option<usize>,
}

fn read_commonmark(body: &str, lines: &[Line], body_start: usize) -> LibReading {
    let starts: Vec<usize> = lines.iter().map(|l| l.start - body_start).collect();
    let line_of = |offset: usize| -> usize {
        match starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    };
    let span = |range: &std::ops::Range<usize>| -> (usize, usize) {
        let first = line_of(range.start);
        let stop = if range.end > range.start {
            line_of(range.end - 1) + 1
        } else {
            first + 1
        };
        (first, stop.max(first + 1))
    };
    let parser = Parser::new_ext(body, Options::ENABLE_TABLES);
    let definitions: Vec<usize> = parser
        .reference_definitions()
        .iter()
        .map(|(_, def)| line_of(def.span.start))
        .collect();
    let mut reading = LibReading {
        blocks: Vec::new(),
        inline: Vec::new(),
        definitions,
        too_deep: None,
    };
    let (mut depth, mut quotes, mut containers) = (0usize, 0usize, 0usize);
    // Inside a paragraph, heading, code block, HTML block or table: inline events belong to it.
    let mut leaf = 0usize;
    let mut implicit: Option<(usize, usize)> = None;
    let flush = |implicit: &mut Option<(usize, usize)>, reading: &mut LibReading, quotes: usize| {
        if let Some((s, e)) = implicit.take() {
            let (first, stop) = span(&(s..e));
            reading.inline.push(LibBlock {
                kind: LibKind::Paragraph,
                top: false,
                first,
                stop,
                quotes,
            });
        }
    };
    for (event, range) in parser.into_offset_iter() {
        let (first, stop) = span(&range);
        let top = depth == 0;
        let open_quotes = quotes;
        let block = move |kind| LibBlock {
            kind,
            top,
            first,
            stop,
            quotes: open_quotes,
        };
        match event {
            Event::Start(tag) => {
                let inline_tag = matches!(
                    tag,
                    Tag::Emphasis
                        | Tag::Strong
                        | Tag::Strikethrough
                        | Tag::Superscript
                        | Tag::Subscript
                        | Tag::Link { .. }
                        | Tag::Image { .. }
                );
                if inline_tag {
                    if leaf == 0 {
                        let e = implicit.get_or_insert((range.start, range.end));
                        e.1 = e.1.max(range.end);
                    }
                    continue;
                }
                flush(&mut implicit, &mut reading, quotes);
                match tag {
                    Tag::Paragraph => {
                        let b = block(LibKind::Paragraph);
                        reading.blocks.push(b);
                        if leaf == 0 {
                            reading.inline.push(b);
                        }
                        leaf += 1;
                    }
                    Tag::Heading { level, .. } => {
                        let b = block(LibKind::Heading(level as usize));
                        reading.blocks.push(b);
                        reading.inline.push(b);
                        leaf += 1;
                    }
                    Tag::CodeBlock(kind) => {
                        let mut b = block(LibKind::Code);
                        if matches!(kind, CodeBlockKind::Indented) {
                            // An indented block ends at its last non-blank line.
                            while b.stop > b.first + 1
                                && is_blank(body[starts[b.stop - 1]..].lines().next().unwrap_or(""))
                            {
                                b.stop -= 1;
                            }
                        }
                        reading.blocks.push(b);
                        leaf += 1;
                    }
                    Tag::HtmlBlock => {
                        reading.blocks.push(block(LibKind::Html));
                        leaf += 1;
                    }
                    Tag::Table(_) => {
                        reading.blocks.push(block(LibKind::Table));
                        leaf += 1;
                        depth += 1;
                    }
                    Tag::BlockQuote(_) | Tag::Item => {
                        if matches!(tag, Tag::BlockQuote(_)) {
                            quotes += 1;
                        }
                        containers += 1;
                        if containers > MAX_CONTAINERS && reading.too_deep.is_none() {
                            reading.too_deep = Some(first);
                        }
                        reading.blocks.push(block(LibKind::Container));
                        depth += 1;
                    }
                    Tag::List(_) => {
                        reading.blocks.push(block(LibKind::Container));
                        depth += 1;
                    }
                    _ => reading.blocks.push(block(LibKind::Other)),
                }
            }
            Event::End(tag) => match tag {
                TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Superscript
                | TagEnd::Subscript
                | TagEnd::Link
                | TagEnd::Image => {}
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock | TagEnd::HtmlBlock => {
                    leaf = leaf.saturating_sub(1);
                }
                TagEnd::Table => {
                    leaf = leaf.saturating_sub(1);
                    depth = depth.saturating_sub(1);
                }
                TagEnd::BlockQuote(_) | TagEnd::Item => {
                    flush(&mut implicit, &mut reading, quotes);
                    if matches!(tag, TagEnd::BlockQuote(_)) {
                        quotes = quotes.saturating_sub(1);
                    }
                    containers = containers.saturating_sub(1);
                    depth = depth.saturating_sub(1);
                }
                TagEnd::List(_) => {
                    flush(&mut implicit, &mut reading, quotes);
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            },
            Event::Rule => {
                flush(&mut implicit, &mut reading, quotes);
                reading.blocks.push(block(LibKind::Other));
            }
            Event::Text(_)
            | Event::Code(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::InlineHtml(_)
            | Event::FootnoteReference(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::TaskListMarker(_)
            | Event::Html(_) => {
                if leaf == 0 && depth > 0 {
                    let e = implicit.get_or_insert((range.start, range.end));
                    e.1 = e.1.max(range.end);
                }
            }
        }
    }
    reading
}

fn veto(
    text: &str,
    lines: &[Line],
    outline: &Outline,
    code: &BTreeSet<usize>,
    lib: &LibReading,
) -> Vec<(usize, &'static str)> {
    let mut found: Vec<(usize, &'static str)> = Vec::new();
    let top: Vec<&LibBlock> = lib.blocks.iter().filter(|b| b.top).collect();

    let core_headings: BTreeSet<(usize, usize)> =
        outline.headings.iter().map(|(i, l, _)| (*i, *l)).collect();
    let lib_headings: BTreeSet<(usize, usize)> = top
        .iter()
        .filter_map(|b| match b.kind {
            LibKind::Heading(level) => Some((b.first, level)),
            _ => None,
        })
        .collect();
    for (i, _) in core_headings
        .symmetric_difference(&lib_headings)
        .collect::<BTreeSet<_>>()
    {
        found.push((
            *i,
            "Core and CommonMark read the top-level headings differently",
        ));
    }

    let core_tables: BTreeSet<(usize, usize)> = outline.tables.iter().copied().collect();
    let lib_tables: BTreeSet<(usize, usize)> = top
        .iter()
        .filter(|b| b.kind == LibKind::Table)
        .map(|b| (b.first, b.stop))
        .collect();
    for (i, _) in core_tables
        .symmetric_difference(&lib_tables)
        .collect::<BTreeSet<_>>()
    {
        found.push((
            *i,
            "Core and CommonMark read the top-level table extents differently",
        ));
    }

    let lib_code: BTreeSet<usize> = top
        .iter()
        .filter(|b| b.kind == LibKind::Code)
        .flat_map(|b| b.first..b.stop)
        .collect();
    for i in code.symmetric_difference(&lib_code) {
        found.push((
            *i,
            "Core and CommonMark read the top-level code lines differently",
        ));
    }
    // Adjacent fences can cover exactly the same lines with different boundaries.
    // An info string must never promote part of an example to a real record.
    if code == &lib_code {
        let core_starts: BTreeSet<_> = outline.fences.iter().map(|b| b.lines.start - 1).collect();
        let lib_starts: BTreeSet<_> = top
            .iter()
            .filter(|b| b.kind == LibKind::Code)
            .map(|b| b.first)
            .collect();
        for i in core_starts.symmetric_difference(&lib_starts) {
            found.push((
                *i,
                "Core and CommonMark read the top-level code boundaries differently",
            ));
        }
    }

    for b in &lib.blocks {
        if b.kind == LibKind::Html
            && !(b.stop == b.first + 1 && is_comment_line(lines[b.first].text(text)))
        {
            found.push((b.first, "an HTML block other than a one-line comment"));
        }
        if b.kind == LibKind::Table && !b.top {
            found.push((b.first, "a table inside a quote or list item"));
        } else if b.kind == LibKind::Table {
            let width = cell_spans(lines[b.first].text(text)).len();
            let rows = lines.iter().take(b.stop).skip(b.first + 2);
            for line in rows {
                if cell_spans(line.text(text)).len() != width {
                    found.push((
                        line.index,
                        "a table row whose cell count differs from its header line",
                    ));
                }
            }
        }
    }
    for i in &outline.openers {
        found.push((
            *i,
            "a line that can open an HTML block and is not a one-line comment",
        ));
    }
    let covered: BTreeSet<usize> = top.iter().flat_map(|b| b.first..b.stop).collect();
    for line in lines {
        if !covered.contains(&line.index) && !is_blank(line.text(text)) {
            found.push((
                line.index,
                "a line outside every top-level block (a link reference definition)",
            ));
        }
    }
    let definitions: BTreeSet<usize> = lib.definitions.iter().copied().collect();
    for start in definitions {
        if covered.contains(&start) {
            found.push((
                start,
                "a link reference definition inside a quote or list item",
            ));
        }
    }
    found
}

/// Reads the body of `text` from `body_start`.
pub fn parse_body(text: &str, body_start: usize) -> Body {
    let lines = split_lines(text, body_start);
    let outline = classify(text, &lines);
    let mut headings = Vec::with_capacity(outline.headings.len());
    for (position, (index, level, name)) in outline.headings.iter().enumerate() {
        let section_end = outline.headings[position + 1..]
            .iter()
            .find(|(_, l, _)| l <= level)
            .map_or(text.len(), |(later, _, _)| lines[*later].start);
        headings.push(Heading {
            level: *level,
            text: name.clone(),
            line: lines[*index].number,
            index: *index,
            start: lines[*index].start,
            content_start: lines[*index].end,
            section_end,
        });
    }
    let tables = outline
        .tables
        .iter()
        .map(|(i, stop)| Table {
            start: lines[*i].start,
            line: lines[*i].number,
            index: *i,
            stop: *stop,
            header: lines[*i].text(text).to_owned(),
        })
        .collect();
    let first_nonblank = lines.iter().find(|l| !is_blank(l.text(text)));
    let h1: Vec<usize> = (0..headings.len())
        .filter(|i| headings[*i].level == 1)
        .collect();
    let title = match (first_nonblank, h1.as_slice()) {
        (Some(first), [only]) if headings[*only].index == first.index => Some(*only),
        _ => None,
    };
    let code: BTreeSet<usize> = outline
        .kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == Kind::Code)
        .map(|(i, _)| i)
        .collect();

    let body = &text[body_start.min(text.len())..];
    let lib = read_commonmark(body, &lines, body_start);
    let mut issues: Vec<BodyIssue> = veto(text, &lines, &outline, &code, &lib)
        .into_iter()
        .map(|(i, detail)| BodyIssue {
            code: Code::StructureForm,
            detail: detail.to_owned(),
            line: lines[i].number,
        })
        .collect();
    if let Some(i) = lib.too_deep {
        issues.push(BodyIssue {
            code: Code::NestingTooDeep,
            detail: format!("blockquotes and list items nested more than {MAX_CONTAINERS} deep"),
            line: lines[i].number,
        });
    }

    let paragraphs: Vec<Paragraph> = lib
        .blocks
        .iter()
        .filter(|b| b.top && b.kind == LibKind::Paragraph)
        .map(|b| Paragraph {
            start: lines[b.first].start,
            end: lines[b.stop - 1].end,
            line: lines[b.first].number,
        })
        .collect();

    // Links, in document order: inline-bearing blocks and top-level table cells.
    enum Source<'a> {
        Inline(&'a LibBlock),
        Table(&'a LibBlock),
    }
    let mut sources: Vec<(usize, Source)> = lib
        .inline
        .iter()
        .map(|b| (b.first, Source::Inline(b)))
        .collect();
    sources.extend(
        lib.blocks
            .iter()
            .filter(|b| b.kind == LibKind::Table && b.top)
            .map(|b| (b.first, Source::Table(b))),
    );
    sources.sort_by_key(|(first, _)| *first);
    let mut links = Vec::new();
    let mut markdown_links = Vec::new();
    for (_, source) in sources {
        match source {
            Source::Inline(b) => {
                let block_lines = &lines[b.first..b.stop.min(lines.len())];
                let content = block_lines
                    .iter()
                    .map(|l| l.text(text))
                    .collect::<Vec<_>>()
                    .join("\n");
                let starts: Vec<usize> = block_lines.iter().map(|l| l.start).collect();
                links.extend(scan_links(
                    &content,
                    block_lines[0].number,
                    &Placer::new(&content, &starts),
                ));
                let cuts: Vec<usize> = block_lines
                    .iter()
                    .enumerate()
                    .map(|(k, l)| {
                        if k == 0 {
                            0
                        } else {
                            continuation(l.text(text), b.quotes)
                        }
                    })
                    .collect();
                let source = block_lines
                    .iter()
                    .zip(&cuts)
                    .map(|(l, cut)| &l.text(text)[*cut..])
                    .collect::<Vec<_>>()
                    .join("\n");
                let starts: Vec<usize> = block_lines
                    .iter()
                    .zip(&cuts)
                    .map(|(l, cut)| l.start + cut)
                    .collect();
                markdown_links.extend(scan_markdown_links(
                    &source,
                    block_lines[0].number,
                    &Placer::new(&source, &starts),
                ));
            }
            Source::Table(b) => {
                for line in lines.iter().take(b.stop).skip(b.first) {
                    if line.index == b.first + 1 {
                        continue;
                    }
                    for (offset, cell) in cell_spans(line.text(text)) {
                        let placer = Placer::new(cell, &[line.start + offset]);
                        links.extend(scan_links(cell, line.number, &placer));
                        markdown_links.extend(scan_markdown_links(cell, line.number, &placer));
                    }
                }
            }
        }
    }
    Body {
        body_start,
        lines,
        title,
        headings,
        tables,
        code,
        fences: outline.fences,
        links,
        markdown_links,
        paragraphs,
        issues,
    }
}

fn continuation(line: &str, quotes: usize) -> usize {
    let b = line.as_bytes();
    let mut pos = 0;
    for _ in 0..quotes {
        let mut j = pos;
        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
            j += 1;
        }
        if j < b.len() && b[j] == b'>' {
            pos = j + 1;
        } else {
            break;
        }
    }
    while pos < b.len() && (b[pos] == b' ' || b[pos] == b'\t') {
        pos += 1;
    }
    pos
}

/// Maps offsets in a content string built by joining lines with `\n` back to the text.
pub struct Placer {
    breaks: Vec<usize>,
    starts: Vec<usize>,
}

impl Placer {
    /// `starts[k]` is where line `k` of `content` begins in the text.
    pub fn new(content: &str, starts: &[usize]) -> Placer {
        Placer {
            breaks: content
                .bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .map(|(i, _)| i)
                .collect(),
            starts: starts.to_vec(),
        }
    }

    /// The identity placer (offsets already index the text), shifted by `base`.
    pub fn shifted(base: usize) -> Placer {
        Placer {
            breaks: Vec::new(),
            starts: vec![base],
        }
    }

    /// The text offset of content offset `position`.
    pub fn place(&self, position: usize) -> usize {
        let line = self.breaks.partition_point(|b| *b < position);
        let line_start = if line == 0 {
            0
        } else {
            self.breaks[line - 1] + 1
        };
        self.starts[line.min(self.starts.len() - 1)] + position - line_start
    }
}

const PUNCTUATION: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~";

fn is_punctuation(b: u8) -> bool {
    PUNCTUATION.as_bytes().contains(&b)
}

/// The end of the next run of exactly `len` backticks at or after `from`.
fn partner_run(content: &[u8], from: usize, len: usize) -> Option<usize> {
    let mut i = from;
    while i < content.len() {
        if content[i] == b'`' {
            let start = i;
            while i < content.len() && content[i] == b'`' {
                i += 1;
            }
            if i - start == len {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// A wikilink `[[inner]]` found at `start..end` (with a leading `!` for an embed).
struct Found {
    start: usize,
    end: usize,
    inner_start: usize,
    embed: bool,
}

/// Wikilinks in `content`, skipping backslash escapes and backtick code spans.
fn wikilinks(content: &str) -> Vec<Found> {
    let b = content.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' if i + 1 < b.len() && is_punctuation(b[i + 1]) => i += 2,
            b'`' => {
                let start = i;
                while i < b.len() && b[i] == b'`' {
                    i += 1;
                }
                if let Some(end) = partner_run(b, i, i - start) {
                    i = end;
                }
            }
            b'!' | b'[' => {
                let embed = b[i] == b'!';
                let open = i + usize::from(embed);
                if b.get(open) == Some(&b'[') && b.get(open + 1) == Some(&b'[') {
                    let inner_start = open + 2;
                    let mut j = inner_start;
                    while j < b.len() && !matches!(b[j], b'[' | b']' | b'\n') {
                        j += 1;
                    }
                    if b.get(j) == Some(&b']') && b.get(j + 1) == Some(&b']') {
                        found.push(Found {
                            start: i,
                            end: j + 2,
                            inner_start,
                            embed,
                        });
                        i = j + 2;
                        continue;
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    found
}

fn target_span(inner: &str) -> (usize, usize) {
    let b = inner.as_bytes();
    let escaped = |at: usize| usize::from(at > 0 && b[at - 1] == b'\\');
    let mut end = match inner.find('|') {
        None => inner.len(),
        Some(bar) => bar - escaped(bar),
    };
    if let Some(anchor) = inner[..end].find('#') {
        end = anchor - escaped(anchor);
    }
    let head = &inner[..end];
    let start = end - head.trim_start_matches(SPACE).len();
    (
        start,
        start + inner[start..end].trim_end_matches(SPACE).len(),
    )
}

/// The wikilinks of `content`, numbered from `first_line` and placed in the text by `placer`.
pub fn scan_links(content: &str, first_line: usize, placer: &Placer) -> Vec<Link> {
    let mut links = Vec::new();
    let (mut line, mut counted) = (first_line, 0usize);
    for f in wikilinks(content) {
        let inner = &content[f.inner_start..f.end - 2];
        let unescaped = inner.replace("\\|", "|");
        let before_bar = unescaped.split('|').next().unwrap_or("");
        let anchor = before_bar
            .split_once('#')
            .map(|(_, a)| a.trim_matches(SPACE))
            .filter(|a| !a.is_empty())
            .map(str::to_owned);
        let (start, end) = target_span(inner);
        let target = (end > start).then(|| inner[start..end].to_owned());
        if target.is_some() || anchor.is_some() {
            let at = placer.place(f.inner_start + start);
            line += content.as_bytes()[counted..f.start]
                .iter()
                .filter(|b| **b == b'\n')
                .count();
            counted = f.start;
            links.push(Link {
                span: target.as_ref().map(|_| (at, at + end - start)),
                target,
                anchor,
                embed: f.embed,
                line,
                start: Some(placer.place(f.start)),
                end: Some(placer.place(f.end)),
                place: None,
                style: None,
            });
        }
    }
    links
}

const ESCAPE: &str = r##"\\[!"#$%&'()*+,\-./:;<=>?@\[\\\]^_`{|}~]"##;

static LINK_PART: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(&format!(
        r"(?P<escape>{ESCAPE})|(?P<run>`+)|(?P<wikilink>!?\[\[[^\[\]\n]*\]\])|(?P<open>!?\[)|(?P<close>\])"
    ))
    .expect("link part")
});

static INLINE_TAIL: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    let backslash = r##"\\(?![!"#$%&'()*+,\-./:;<=>?@\[\\\]^_`{|}~])"##;
    let raw = format!(r"(?:[^\x00-\x20\x7f()\\]|{ESCAPE}|{backslash})");
    let title = r#""(?:[^"\\]|\\[\s\S])*"|'(?:[^'\\]|\\[\s\S])*'|\((?:[^()\\]|\\[\s\S])*\)"#;
    let gap = r"[ \t]*(?:\n[ \t]*)?";
    fancy_regex::Regex::new(&format!(
        r"^\({gap}(?P<destination><(?:[^<>\n\\]|{ESCAPE}|{backslash})*>|(?!<)(?:{raw}|\({raw}*\))*)(?:(?:[ \t]+(?:\n[ \t]*)?|\n[ \t]*)(?:{title}))?{gap}\)"
    ))
    .expect("inline tail")
});

static ESCAPE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(ESCAPE).expect("escape"));

/// The inline Markdown links of `content` (CommonMark 6.3: a link deactivates the `[` openers
/// before it, never `![`, so links do not nest).
pub fn scan_markdown_links(content: &str, first_line: usize, placer: &Placer) -> Vec<MarkdownLink> {
    let mut links = Vec::new();
    let mut openers: Vec<(usize, bool)> = Vec::new();
    let mut inactive_below = 0usize;
    let (mut counted, mut line) = (0usize, first_line);
    let mut position = 0usize;
    while let Some(found) = LINK_PART.captures_at(content, position) {
        let whole = found.get(0).expect("match");
        position = whole.end();
        if let Some(run) = found.name("run") {
            if let Some(end) = partner_run(content.as_bytes(), position, run.len()) {
                position = end;
            }
        } else if let Some(open) = found.name("open") {
            openers.push((open.start(), open.as_str().starts_with('!')));
        } else if found.name("close").is_some() && !openers.is_empty() {
            let (start, image) = openers.pop().expect("opener");
            let active = image || openers.len() >= inactive_below;
            inactive_below = inactive_below.min(openers.len());
            if !active {
                continue;
            }
            let Ok(Some(tail)) = INLINE_TAIL.captures(&content[position..]) else {
                continue;
            };
            let tail_end = position + tail.get(0).expect("tail").end();
            let destination = tail.name("destination").expect("destination");
            let (d_start, d_end) = (position + destination.start(), position + destination.end());
            position = tail_end;
            if !image {
                let written = destination.as_str();
                let angled = written.starts_with('<');
                let inner = if angled {
                    &written[1..written.len() - 1]
                } else {
                    written
                };
                let (at, past) = (d_start + usize::from(angled), d_end - usize::from(angled));
                line += content.as_bytes()[counted..start]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count();
                counted = start;
                links.push(MarkdownLink {
                    written: content[start..position].to_owned(),
                    destination: ESCAPE_RE
                        .replace_all(inner, |c: &regex::Captures| c[0][1..].to_owned())
                        .into_owned(),
                    line,
                    start: placer.place(start),
                    end: placer.place(position),
                    destination_start: placer.place(at),
                    destination_end: placer.place(past),
                });
                inactive_below = openers.len();
            }
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(text: &str) -> Body {
        parse_body(text, 0)
    }

    #[test]
    fn headings_titles_and_sections() {
        let text = "# Title\n\nLead.\n\n## Scope\n\nS.\n\n### Deep\n\n## Done When\n\nD.\n";
        let b = body(text);
        assert!(b.issues.is_empty(), "{:?}", b.issues);
        assert_eq!(b.title().unwrap().text, "Title");
        assert_eq!(
            b.sections().map(|h| h.text.as_str()).collect::<Vec<_>>(),
            ["Scope", "Done When"]
        );
        assert_eq!(b.joined_sections_folded(text, "Scope"), "S. ### Deep");
        assert_eq!(b.paragraphs.len(), 3);
        assert_eq!(b.anchored("Scope#Deep").len(), 1);
    }

    #[test]
    fn heading_forms() {
        assert_eq!(read_heading("## Scope"), Some((2, "Scope")));
        assert_eq!(read_heading("##  Two"), None);
        assert_eq!(read_heading("# A #"), None);
        assert_eq!(read_heading("# C#"), Some((1, "C#")));
        assert_eq!(read_heading("####### x"), None);
    }

    #[test]
    fn links_skip_code_and_escapes() {
        let text = "# T\n\nSee [[Notes/a|A]], `[[Notes/b]]`, \\[[Notes/c]] and ![[Notes/d#H]].\n";
        let b = body(text);
        let targets: Vec<_> = b.links.iter().map(|l| l.target.clone().unwrap()).collect();
        assert_eq!(targets, ["Notes/a", "Notes/d"]);
        let d = &b.links[1];
        assert!(d.embed);
        assert_eq!(d.anchor.as_deref(), Some("H"));
        let (s, e) = d.span.unwrap();
        assert_eq!(&text[s..e], "Notes/d");
    }

    #[test]
    fn structure_refusals() {
        let codes = |t: &str| {
            body(t)
                .issues
                .iter()
                .map(|i| (i.line, i.detail.clone()))
                .collect::<Vec<_>>()
        };
        assert!(codes("# T\n\nL.\n\n<div>\nraw\n</div>\n").len() == 3);
        assert!(codes("# T\n\nL.\n\n<!-- ok -->\n").is_empty());
        assert_eq!(codes("# T\n\nSetext\n===\n").len(), 1);
        assert_eq!(codes("# T\n\n[ref]: https://example.com\n").len(), 1);
        assert!(codes("# T\n\n| a | b |\n|---|---|\n| 1 | 2 |\n").is_empty());
        assert_eq!(codes("# T\n\n| a | b |\n|---|---|\n| 1 |\n").len(), 1);
        assert!(codes("# T\n\n```\n# not a heading\n```\n").is_empty());
        assert!(codes("# T\n\n- a\n  b\n- [[Notes/x]]\n\n> quote\n").is_empty());
    }

    #[test]
    fn markdown_links_are_found() {
        let b = body("# T\n\nSee [the other](other.md) and ![img](x.png).\n");
        assert_eq!(b.markdown_links.len(), 1);
        assert_eq!(b.markdown_links[0].destination, "other.md");
        assert_eq!(b.markdown_links[0].written, "[the other](other.md)");
    }

    #[test]
    fn tight_list_items_carry_links() {
        let b = body("# T\n\nLead.\n\n- one [[Notes/a]]\n- two\n  [[Notes/b]]\n");
        let lines: Vec<_> = b.links.iter().map(|l| l.line).collect();
        assert_eq!(lines, [5, 7]);
    }
}
