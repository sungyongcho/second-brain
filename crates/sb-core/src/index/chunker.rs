//! The one canonical chunker, shared by `search.sqlite.chunks`, embedding inputs and `pull_note`
//! section targeting.
//!
//! - A closed frontmatter is chunk `ord = 0` (`breadcrumb = "frontmatter"`, `level = 0`); it is
//!   never split.
//! - The body is cut at every ATX heading (`H1`–`H6`, as the document parser reads them, so a
//!   `#` line inside a code fence is no heading). Each chunk runs from its heading line to the
//!   line before the next heading, trailing blank lines dropped, and carries the breadcrumb of
//!   its heading and every enclosing heading (`Architecture > Storage > WAL`). Text before the
//!   first heading is a chunk with an empty breadcrumb at level 0.
//! - A chunk over [`SPLIT_CHARS`] Unicode scalar values is split on paragraph boundaries (blank
//!   lines); a paragraph over [`MAX_CHUNK_CHARS`] is split on line boundaries, and a line over
//!   it on character boundaries, so no chunk exceeds [`MAX_CHUNK_CHARS`].
//! - Lines are 1-based and inclusive over the whole text; body chunks are numbered from 1.
//! - `chunk_hash = sha256(breadcrumb + "\n" + text)`, model-agnostic.

use sha2::{Digest, Sha256};

use crate::documents::markdown::{self, Heading};
use crate::documents::text::{self, Split};

/// A heading section longer than this is split on paragraph boundaries.
pub const SPLIT_CHARS: usize = 1_500;
/// No chunk is longer than this.
pub const MAX_CHUNK_CHARS: usize = 2_000;
/// The breadcrumb of the frontmatter chunk.
pub const FRONTMATTER: &str = "frontmatter";

/// One chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub ord: usize,
    pub breadcrumb: String,
    pub level: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    pub chunk_hash: String,
}

/// `sha256(breadcrumb + "\n" + text)`.
pub fn chunk_hash(breadcrumb: &str, text: &str) -> String {
    let mut h = Sha256::new();
    h.update(breadcrumb.as_bytes());
    h.update(b"\n");
    h.update(text.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Byte ranges of each line's content (terminator excluded); line `n` is `lines[n - 1]`.
fn line_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            spans.push((start, i));
            start = i + 1;
        }
    }
    if start < text.len() {
        spans.push((start, text.len()));
    }
    spans
}

struct Lines<'a> {
    text: &'a str,
    spans: Vec<(usize, usize)>,
}

impl<'a> Lines<'a> {
    fn line(&self, n: usize) -> &'a str {
        let (s, e) = self.spans[n - 1];
        &self.text[s..e]
    }

    fn blank(&self, n: usize) -> bool {
        markdown::is_blank(self.line(n))
    }

    /// The text of lines `first..=last`, terminators between them kept.
    fn range(&self, first: usize, last: usize) -> &'a str {
        &self.text[self.spans[first - 1].0..self.spans[last - 1].1]
    }

    fn count(&self) -> usize {
        self.spans.len()
    }
}

/// Chunks a decoded document text.
pub fn chunk(text: &str) -> Vec<Chunk> {
    let at = text::split(text);
    let body = markdown::parse_body(text, at.body_start());
    chunk_with(text, at, &body.headings)
}

/// Chunks a text whose split and headings are already known.
pub fn chunk_with(text: &str, at: Split, headings: &[Heading]) -> Vec<Chunk> {
    let lines = Lines {
        text,
        spans: line_spans(text),
    };
    let mut out = Vec::new();
    let mut body_first = 1;
    if let Split::Closed { body_start, .. } = at {
        // The closing fence's line holds the byte before the body: its line break, or its last
        // `-` when the text ends at the fence without one.
        let last = text::line_number(text, body_start.saturating_sub(1));
        let last = last.min(lines.count());
        if last >= 1 {
            let body = lines.range(1, last).to_owned();
            out.push(Chunk {
                ord: 0,
                breadcrumb: FRONTMATTER.to_owned(),
                level: 0,
                start_line: 1,
                end_line: last,
                chunk_hash: chunk_hash(FRONTMATTER, &body),
                text: body,
            });
        }
        body_first = last + 1;
    }
    let total = lines.count();
    let mut sections: Vec<(String, usize, usize, usize)> = Vec::new();
    let heading_lines: Vec<&Heading> = headings
        .iter()
        .filter(|h| h.line >= body_first && h.line <= total)
        .collect();
    let first_heading = heading_lines.first().map_or(total + 1, |h| h.line);
    if body_first < first_heading {
        sections.push((String::new(), 0, body_first, first_heading - 1));
    }
    let mut stack: Vec<(usize, String)> = Vec::new();
    for (i, h) in heading_lines.iter().enumerate() {
        while stack.last().is_some_and(|(level, _)| *level >= h.level) {
            stack.pop();
        }
        stack.push((h.level, h.text.clone()));
        let breadcrumb = stack
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join(" > ");
        let end = heading_lines.get(i + 1).map_or(total, |n| n.line - 1);
        sections.push((breadcrumb, h.level, h.line, end));
    }
    let mut ord = 1;
    for (breadcrumb, level, first, mut last) in sections {
        while last > first && lines.blank(last) {
            last -= 1;
        }
        if first > last || (level == 0 && (first..=last).all(|n| lines.blank(n))) {
            continue;
        }
        for (start, end, piece) in split_section(&lines, first, last) {
            out.push(Chunk {
                ord,
                breadcrumb: breadcrumb.clone(),
                level,
                start_line: start,
                end_line: end,
                chunk_hash: chunk_hash(&breadcrumb, piece),
                text: piece.to_owned(),
            });
            ord += 1;
        }
    }
    out
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// Splits lines `first..=last` into pieces of at most [`SPLIT_CHARS`] characters on paragraph
/// boundaries where possible, never over [`MAX_CHUNK_CHARS`].
fn split_section<'a>(lines: &Lines<'a>, first: usize, last: usize) -> Vec<(usize, usize, &'a str)> {
    let whole = lines.range(first, last);
    if chars(whole) <= SPLIT_CHARS {
        return vec![(first, last, whole)];
    }
    // Paragraphs: maximal runs of non-blank lines.
    let mut paragraphs: Vec<(usize, usize)> = Vec::new();
    let mut n = first;
    while n <= last {
        if lines.blank(n) {
            n += 1;
            continue;
        }
        let start = n;
        while n <= last && !lines.blank(n) {
            n += 1;
        }
        paragraphs.push((start, n - 1));
    }
    let mut out = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    for (start, end) in paragraphs {
        if chars(lines.range(start, end)) > MAX_CHUNK_CHARS {
            if let Some((s, e)) = current.take() {
                out.push((s, e, lines.range(s, e)));
            }
            out.extend(split_lines(lines, start, end));
            continue;
        }
        current = match current {
            None => Some((start, end)),
            Some((s, _)) if chars(lines.range(s, end)) <= SPLIT_CHARS => Some((s, end)),
            Some((s, e)) => {
                out.push((s, e, lines.range(s, e)));
                Some((start, end))
            }
        };
    }
    if let Some((s, e)) = current {
        out.push((s, e, lines.range(s, e)));
    }
    out
}

/// Splits one oversized paragraph on line boundaries, and an oversized line on characters.
fn split_lines<'a>(lines: &Lines<'a>, first: usize, last: usize) -> Vec<(usize, usize, &'a str)> {
    let mut out = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    for n in first..=last {
        let line = lines.line(n);
        if chars(line) > MAX_CHUNK_CHARS {
            if let Some((s, e)) = current.take() {
                out.push((s, e, lines.range(s, e)));
            }
            let mut rest = line;
            while !rest.is_empty() {
                let cut = rest
                    .char_indices()
                    .nth(MAX_CHUNK_CHARS)
                    .map_or(rest.len(), |(i, _)| i);
                out.push((n, n, &rest[..cut]));
                rest = &rest[cut..];
            }
            continue;
        }
        current = match current {
            None => Some((n, n)),
            Some((s, _)) if chars(lines.range(s, n)) <= SPLIT_CHARS => Some((s, n)),
            Some((s, e)) => {
                out.push((s, e, lines.range(s, e)));
                Some((n, n))
            }
        };
    }
    if let Some((s, e)) = current {
        out.push((s, e, lines.range(s, e)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frontmatter chunk runs through the closing fence whether or not a line break follows
    /// it, and a text that ends at the fence has no body chunk.
    #[test]
    fn frontmatter_spans_its_closing_fence_without_a_final_line_break() {
        for (text, last) in [
            ("---\nverified: 2026-01-01\n---", 3),
            ("---\nverified: 2026-01-01\n---\n", 3),
            ("---\r\nverified: 2026-01-01\r\n---", 3),
            ("---\n---", 2),
        ] {
            let chunks = chunk(text);
            assert_eq!(chunks.len(), 1, "{text:?}: {chunks:?}");
            assert_eq!(chunks[0].breadcrumb, FRONTMATTER);
            assert_eq!(
                (chunks[0].start_line, chunks[0].end_line),
                (1, last),
                "{text:?}"
            );
            assert!(chunks[0].text.trim_end().ends_with("---"), "{text:?}");
        }
        let with_body = chunk("---\nverified: 2026-01-01\n---\n# T\n\nBody.");
        assert_eq!((with_body[0].start_line, with_body[0].end_line), (1, 3));
        assert_eq!(with_body[1].start_line, 4);
    }

    #[test]
    fn frontmatter_headings_and_breadcrumbs() {
        let text = "---\nverified: 2026-01-01\n---\n# Title\n\nLead.\n\n## Storage\n\nBody.\n\n### WAL\n\n```\n# not a heading\n```\n\n## Other\n\nEnd.\n";
        let chunks = chunk(text);
        let shown: Vec<(usize, &str, usize, usize, usize)> = chunks
            .iter()
            .map(|c| {
                (
                    c.ord,
                    c.breadcrumb.as_str(),
                    c.level,
                    c.start_line,
                    c.end_line,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (0, "frontmatter", 0, 1, 3),
                (1, "Title", 1, 4, 6),
                (2, "Title > Storage", 2, 8, 10),
                (3, "Title > Storage > WAL", 3, 12, 16),
                (4, "Title > Other", 2, 18, 20),
            ]
        );
        assert_eq!(chunks[0].text, "---\nverified: 2026-01-01\n---");
        assert_eq!(chunks[1].text, "# Title\n\nLead.");
        assert_eq!(
            chunks[1].chunk_hash,
            chunk_hash("Title", "# Title\n\nLead.")
        );
    }

    #[test]
    fn no_frontmatter_starts_at_ord_one_and_keeps_a_preamble() {
        let chunks = chunk("Loose text.\n\n# T\n\nLead.\n");
        assert_eq!(chunks[0].ord, 1);
        assert_eq!(chunks[0].breadcrumb, "");
        assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 1));
        assert_eq!(chunks[1].breadcrumb, "T");
    }

    #[test]
    fn long_sections_split_on_paragraphs_within_bounds() {
        let paragraph = "word ".repeat(100); // 500 characters
        let mut text = String::from("# T\n\n");
        for _ in 0..7 {
            text.push_str(paragraph.trim_end());
            text.push_str("\n\n");
        }
        text.push_str(&"x".repeat(4_500));
        text.push('\n');
        let chunks = chunk(&text);
        assert!(chunks.len() > 3);
        let lines: Vec<&str> = text.split('\n').collect();
        for c in &chunks {
            assert!(c.text.chars().count() <= MAX_CHUNK_CHARS, "{}", c.ord);
            assert_eq!(c.breadcrumb, "T");
            // The span names the lines the text came from.
            assert!(
                lines[c.start_line - 1..c.end_line]
                    .join("\n")
                    .contains(&c.text)
            );
        }
        // Paragraph pieces stay within the split size.
        assert!(
            chunks[..chunks.len() - 3]
                .iter()
                .all(|c| c.text.chars().count() <= SPLIT_CHARS)
        );
        // The 4,500-character line is cut into 2,000 + 2,000 + 500 on one line.
        let tail: Vec<usize> = chunks[chunks.len() - 3..]
            .iter()
            .map(|c| c.text.chars().count())
            .collect();
        assert_eq!(tail, [2_000, 2_000, 500]);
        let ords: Vec<usize> = chunks.iter().map(|c| c.ord).collect();
        assert_eq!(ords, (1..=chunks.len()).collect::<Vec<_>>());
    }
}
