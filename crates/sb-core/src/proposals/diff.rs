//! A small line diff (longest common subsequence) and its unified rendering.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::DiffManifest;
use crate::documents::{markdown, text};

/// Above this many cells the diff stops looking for common lines inside the changed middle
/// and shows it as one removal and one addition.
const MAX_CELLS: usize = 4_000_000;

/// The lines of context around each change.
pub const CONTEXT: usize = 3;

/// What a rendered line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tag {
    /// `--- a/...`, `+++ b/...` and other file headers.
    Header,
    /// `@@ -a,b +c,d @@`.
    Hunk,
    Context,
    Removed,
    Added,
    /// `\ No newline at end of file` after the line it qualifies.
    NoNewline,
}

/// A text with every character a terminal could act on, or a reader could not see, shown as a
/// visible escape: C0 controls other than tab (`\r`, `\n`, `\x1b`, ...), DEL, C1 controls, and
/// Unicode's format characters: the bidirectional overrides and isolates, zero-width spaces and
/// joiners, the soft hyphen, and the tag characters, which spell a text agents read and people do
/// not see. Display-only; stored bytes never change.
pub fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // Whether the last character shows and has taken no variation selector yet: one selector
    // after a shape chooses its style, a run of them can spell a hidden text.
    let mut shape = false;
    for c in text.chars() {
        let selector = ('\u{fe00}'..='\u{fe0f}').contains(&c);
        let hidden = hides(c) || (selector && !shape);
        shape = !selector && !hidden && !c.is_whitespace();
        match c {
            '\t' => out.push('\t'),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if ('\u{80}'..='\u{9f}').contains(&c) || hidden => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Whether a character shows nothing of its own: a format character, a selector of an
/// ideographic variation, or a filler or separator that looks like nothing.
fn hides(c: char) -> bool {
    !c.is_ascii() && crate::wording::is_format(c)
        || matches!(
            c,
            '\u{034f}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{ffa0}'
                | '\u{e0100}'..='\u{e01ef}'
        )
}

/// One rendered line, without its prefix character.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffLine {
    pub tag: Tag,
    pub text: String,
}

impl DiffLine {
    fn new(tag: Tag, text: impl Into<String>) -> DiffLine {
        DiffLine {
            tag,
            text: text.into(),
        }
    }

    /// The line as it appears in a unified diff.
    pub fn unified(&self) -> String {
        match self.tag {
            Tag::Header | Tag::Hunk => self.text.clone(),
            Tag::Context => format!(" {}", self.text),
            Tag::Removed => format!("-{}", self.text),
            Tag::Added => format!("+{}", self.text),
            Tag::NoNewline => "\\ No newline at end of file".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Same,
    Del,
    Ins,
}

/// The edit script turning `a` into `b`.
fn script(a: &[&str], b: &[&str]) -> Vec<Op> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let am = &a[prefix..a.len() - suffix];
    let bm = &b[prefix..b.len() - suffix];
    let mut ops = vec![Op::Same; prefix];
    let (n, m) = (am.len(), bm.len());
    if n.saturating_mul(m) > MAX_CELLS {
        ops.extend(std::iter::repeat_n(Op::Del, n));
        ops.extend(std::iter::repeat_n(Op::Ins, m));
    } else {
        let width = m + 1;
        let mut dp = vec![0u32; (n + 1) * width];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * width + j] = if am[i] == bm[j] {
                    dp[(i + 1) * width + j + 1] + 1
                } else {
                    dp[(i + 1) * width + j].max(dp[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                ops.push(Op::Same);
                i += 1;
                j += 1;
            } else if i < n && (j == m || dp[(i + 1) * width + j] >= dp[i * width + j + 1]) {
                ops.push(Op::Del);
                i += 1;
            } else {
                ops.push(Op::Ins);
                j += 1;
            }
        }
    }
    ops.extend(std::iter::repeat_n(Op::Same, suffix));
    ops
}

fn range(start: usize, count: usize) -> String {
    let start = if count == 0 { start } else { start + 1 };
    if count == 1 {
        format!("{start}")
    } else {
        format!("{start},{count}")
    }
}

/// A text's lines with their terminators (`\n`, `\r\n` or none for an unterminated last line),
/// so an end-of-line or trailing-newline change is a changed line.
fn pieces(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// The lines a piece renders: its text without `\n` (a `\r` shows as `\\r`), then
/// `\ No newline at end of file` when it has no terminator.
fn rendered(tag: Tag, piece: &str, out: &mut Vec<DiffLine>) {
    match piece.strip_suffix('\n') {
        Some(line) => out.push(DiffLine::new(tag, escape_controls(line))),
        None => {
            out.push(DiffLine::new(tag, escape_controls(piece)));
            out.push(DiffLine::new(Tag::NoNewline, ""));
        }
    }
}

/// The hunks of a unified diff of two texts (`None` = the file does not exist), with
/// `context` lines around each change. Equal texts give no line.
pub fn hunks(before: Option<&str>, after: Option<&str>, context: usize) -> Vec<DiffLine> {
    let a: Vec<&str> = before.map(pieces).unwrap_or_default();
    let b: Vec<&str> = after.map(pieces).unwrap_or_default();
    let ops = script(&a, &b);
    // Position of each op in both files.
    let mut pos = Vec::with_capacity(ops.len());
    let (mut i, mut j) = (0usize, 0usize);
    for op in &ops {
        pos.push((i, j));
        match op {
            Op::Same => {
                i += 1;
                j += 1;
            }
            Op::Del => i += 1,
            Op::Ins => j += 1,
        }
    }
    let changed: Vec<usize> = (0..ops.len()).filter(|k| ops[*k] != Op::Same).collect();
    let mut out = Vec::new();
    let mut k = 0;
    while k < changed.len() {
        let first = changed[k];
        let mut last = first;
        while k + 1 < changed.len() && changed[k + 1] - last <= 2 * context + 1 {
            k += 1;
            last = changed[k];
        }
        k += 1;
        let start = first.saturating_sub(context);
        let end = (last + context + 1).min(ops.len());
        let (old_start, new_start) = pos[start];
        let old_count = ops[start..end].iter().filter(|o| **o != Op::Ins).count();
        let new_count = ops[start..end].iter().filter(|o| **o != Op::Del).count();
        out.push(DiffLine::new(
            Tag::Hunk,
            format!(
                "@@ -{} +{} @@",
                range(old_start, old_count),
                range(new_start, new_count)
            ),
        ));
        for idx in start..end {
            let (ai, bj) = pos[idx];
            match ops[idx] {
                Op::Same => rendered(Tag::Context, a[ai], &mut out),
                Op::Del => rendered(Tag::Removed, a[ai], &mut out),
                Op::Ins => rendered(Tag::Added, b[bj], &mut out),
            }
        }
    }
    out
}

/// A whole-file unified diff with `---`/`+++` headers.
pub fn unified(
    before: Option<&str>,
    after: Option<&str>,
    old_name: &str,
    new_name: &str,
) -> Vec<DiffLine> {
    let mut out = vec![
        DiffLine::new(
            Tag::Header,
            match before {
                Some(_) => format!("--- a/{old_name}"),
                None => "--- /dev/null".to_owned(),
            },
        ),
        DiffLine::new(
            Tag::Header,
            match after {
                Some(_) => format!("+++ b/{new_name}"),
                None => "+++ /dev/null".to_owned(),
            },
        ),
    ];
    out.extend(hunks(before, after, CONTEXT));
    out
}

/// The most sections a summary row names before it counts the rest.
const MAX_SECTIONS: usize = 4;
/// The most rows and reason paths the rendered summary lists before it counts the rest.
pub const MAX_ROWS: usize = 12;
pub const MAX_REASON_PATHS: usize = 3;
/// The longest heading a summary row shows, in characters.
const MAX_HEADING: usize = 60;

/// One row of a [`ReviewSummary`]: what happens to one file. Every string is display-ready
/// (control characters escaped); an HTML renderer still escapes markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryItem {
    /// `Create`, `Update`, `Move`, `Delete`, `Retire`, `Blank` or `Relink` (an inbound-link
    /// rewrite).
    pub action: &'static str,
    pub path: String,
    /// The destination of a move or the successor of a retirement.
    pub target: Option<String>,
    pub added: usize,
    pub removed: usize,
    /// The headings whose content changes, in document order (`frontmatter` and
    /// `top of document` for lines outside any heading). Empty for a whole-file change.
    pub sections: Vec<String>,
}

impl SummaryItem {
    /// The path, with the move destination or the successor.
    pub fn subject(&self) -> String {
        match (&self.target, self.action) {
            (Some(to), "Move") => format!("{} -> {to}", self.path),
            (Some(to), _) => format!("{} (successor {to})", self.path),
            (None, _) => self.path.clone(),
        }
    }

    /// The size of the change and where it lands, e.g. `+3 -1 lines, in Usage; Install`.
    pub fn detail(&self) -> String {
        let lines = |n: usize| if n == 1 { "line" } else { "lines" };
        let mut out = match (self.added, self.removed) {
            (0, 0) if self.action == "Create" => "empty file".to_owned(),
            (0, 0) => "content unchanged".to_owned(),
            (a, 0) => format!("+{a} {}", lines(a)),
            (0, r) => format!("-{r} {}", lines(r)),
            (a, r) => format!("+{a} -{r} lines"),
        };
        if !self.sections.is_empty() {
            let shown: Vec<&str> = self
                .sections
                .iter()
                .take(MAX_SECTIONS)
                .map(String::as_str)
                .collect();
            out.push_str(&format!(", in {}", shown.join("; ")));
            if self.sections.len() > MAX_SECTIONS {
                out.push_str(&format!("; +{} more", self.sections.len() - MAX_SECTIONS));
            }
        }
        out
    }
}

/// One reason the change set waits for the owner: an approval kind and the paths it gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReason {
    pub kind: String,
    pub why: &'static str,
    pub paths: Vec<String>,
}

impl ReviewReason {
    /// The gated paths, the first [`MAX_REASON_PATHS`] by name.
    pub fn scope(&self) -> String {
        let mut out = self
            .paths
            .iter()
            .take(MAX_REASON_PATHS)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if self.paths.len() > MAX_REASON_PATHS {
            out.push_str(&format!(", +{} more", self.paths.len() - MAX_REASON_PATHS));
        }
        out
    }
}

/// What a manifest changes and why it needs review, derived from the stored manifest alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSummary {
    /// One line, e.g. `2 documents: 1 updated, 1 moved; links rewritten in 1 other document`.
    pub headline: String,
    /// Scope beyond the rows: a purge, the audit run that proposed the change.
    pub notes: Vec<String>,
    /// One row per file, in the order of [`DiffManifest::files`].
    pub items: Vec<SummaryItem>,
    pub reasons: Vec<ReviewReason>,
}

impl ReviewSummary {
    /// The summary for a terminal, above the diff.
    pub fn text(&self) -> String {
        let mut out = format!("Changes  {}\n", self.headline);
        for note in &self.notes {
            out.push_str(&format!("         {note}\n"));
        }
        for item in self.items.iter().take(MAX_ROWS) {
            out.push_str(&format!(
                "  {:<6}  {}  ({})\n",
                item.action,
                item.subject(),
                item.detail()
            ));
        }
        if self.items.len() > MAX_ROWS {
            out.push_str(&format!(
                "  ... and {} more in the diff below\n",
                self.items.len() - MAX_ROWS
            ));
        }
        if !self.reasons.is_empty() {
            out.push_str("Review needed because this\n");
            for reason in &self.reasons {
                let scope = reason.scope();
                let scope = if scope.is_empty() {
                    String::new()
                } else {
                    format!(": {scope}")
                };
                out.push_str(&format!("  {} [{}]{scope}\n", reason.why, reason.kind));
            }
        }
        out
    }
}

/// Why an approval kind gates a change, completing "this ...".
fn why(kind: &str) -> &'static str {
    match kind {
        "rule_change" => "changes a rule document",
        "log_change" => "changes a committed log",
        "evidence_loss" => {
            "removes or changes the visibility of dated evidence, or closes a claim without a sourced resolution"
        }
        "deletion" => "deletes, retires or blanks a document",
        "manual_review" => "was routed to the owner for manual review",
        "posting" => "posts a plan or a plan item",
        "revival" => "adds a slice to a completed plan",
        "hold" => "puts a slice on hold",
        "cancellation" => "cancels a slice",
        "order_move" => "reorders a todo's work order",
        _ => "needs the owner's approval",
    }
}

/// Use the same frontmatter and fenced-code rules as the document judge.
fn outline(text: &str) -> Vec<(usize, String)> {
    let start = text::split(text).body_start();
    let mut labels = Vec::new();
    if start > 0 {
        labels.push((1, "frontmatter".to_owned()));
    }
    labels.push((
        text[..start].lines().count() + 1,
        "top of document".to_owned(),
    ));
    for heading in markdown::parse_body(text, start).headings {
        let mut title: String = heading.text.chars().take(MAX_HEADING).collect();
        if title.len() < heading.text.len() {
            title.push_str("...");
        }
        labels.push((heading.line, escape_controls(&title)));
    }
    labels
}

/// The lines added and removed between two texts and the sections they fall in.
fn measure(
    before: Option<&str>,
    after: Option<&str>,
    name_sections: bool,
) -> (usize, usize, Vec<String>) {
    let (before, after) = (before.unwrap_or_default(), after.unwrap_or_default());
    if before == after {
        return (0, 0, Vec::new());
    }
    if before.is_empty() || after.is_empty() {
        return (after.lines().count(), before.lines().count(), Vec::new());
    }
    let (a, b) = (pieces(before), pieces(after));
    let labels = |text| {
        if name_sections {
            outline(text)
        } else {
            Vec::new()
        }
    };
    let (old, new) = (labels(before), labels(after));
    let (mut i, mut j, mut added, mut removed) = (0, 0, 0, 0);
    let mut sections: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut note = |labels: &[(usize, String)], line| {
        let end = labels.partition_point(|(start, _)| *start <= line);
        if let Some((_, label)) = labels[..end].last()
            && !seen.contains(label)
        {
            seen.insert(label.clone());
            sections.push(label.clone());
        }
    };
    for op in script(&a, &b) {
        if op != Op::Ins {
            i += 1;
        }
        if op != Op::Del {
            j += 1;
        }
        match op {
            Op::Same => {}
            Op::Del => {
                removed += 1;
                note(&old, i);
            }
            Op::Ins => {
                added += 1;
                note(&new, j);
            }
        }
    }
    (added, removed, sections)
}

impl DiffManifest {
    /// The at-a-glance summary an owner reads before the diff: what changes and why it waits
    /// for review. Derived from the stored manifest; nothing is persisted.
    pub fn summary(&self) -> ReviewSummary {
        let mut items = Vec::new();
        for c in &self.changes {
            let (action, target) = match c.kind.as_str() {
                "move" => ("Move", c.to.as_deref()),
                "delete" if c.successor.is_some() => ("Retire", c.successor.as_deref()),
                "delete" => ("Delete", None),
                _ if c.blanked => ("Blank", None),
                _ if c.before_text.is_none() => ("Create", None),
                _ => ("Update", None),
            };
            let (added, removed, sections) = measure(
                c.before_text.as_deref(),
                c.after_text.as_deref(),
                matches!(action, "Update" | "Move"),
            );
            items.push(SummaryItem {
                action,
                path: escape_controls(&c.path),
                target: target.map(escape_controls),
                added,
                removed,
                sections,
            });
        }
        for r in &self.rewrites {
            let (added, removed, _) = measure(Some(&r.before_text), Some(&r.after_text), false);
            items.push(SummaryItem {
                action: "Relink",
                path: escape_controls(&r.source),
                target: None,
                added,
                removed,
                sections: Vec::new(),
            });
        }

        let mut by_kind: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (path, kinds) in &self.approvals {
            for kind in kinds {
                by_kind.entry(kind).or_default().push(escape_controls(path));
            }
        }
        if self.manual_review {
            by_kind.entry("manual_review").or_default();
        }
        let reasons = by_kind
            .into_iter()
            .map(|(kind, paths)| ReviewReason {
                kind: escape_controls(kind),
                why: why(kind),
                paths,
            })
            .collect();

        let mut notes = Vec::new();
        if let Some(purge) = &self.purge {
            notes.push(format!(
                "Purges the owner folder {} with its {} entries",
                escape_controls(&purge.owner),
                purge.members.len()
            ));
        }
        if let Some(run) = &self.audit_run_id {
            notes.push(format!("Proposed by audit run {}", escape_controls(run)));
        }
        ReviewSummary {
            headline: headline(&items),
            notes,
            items,
            reasons,
        }
    }
}

/// `2 documents: 1 updated, 1 moved; links rewritten in 1 other document`.
fn headline(items: &[SummaryItem]) -> String {
    let documents = |n: usize| if n == 1 { "document" } else { "documents" };
    let count = |action: &str| items.iter().filter(|i| i.action == action).count();
    let parts: Vec<String> = [
        ("Create", "created"),
        ("Update", "updated"),
        ("Move", "moved"),
        ("Delete", "deleted"),
        ("Retire", "retired"),
        ("Blank", "blanked"),
    ]
    .into_iter()
    .filter_map(|(action, verb)| {
        let n = count(action);
        (n > 0).then(|| format!("{n} {verb}"))
    })
    .collect();
    let relinked = count("Relink");
    let explicit = items.len() - relinked;
    let mut out = match parts.as_slice() {
        [] => String::new(),
        [only] => {
            let (n, verb) = only.split_once(' ').unwrap_or((only, ""));
            format!("{n} {} {verb}", documents(explicit))
        }
        many => format!("{explicit} documents: {}", many.join(", ")),
    };
    if relinked > 0 {
        let other = if explicit > 0 { "other " } else { "" };
        let sep = if out.is_empty() { "Links" } else { "; links" };
        out.push_str(&format!(
            "{sep} rewritten in {relinked} {other}{}",
            documents(relinked)
        ));
    }
    if out.is_empty() {
        out.push_str("No file changes");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[DiffLine]) -> String {
        lines
            .iter()
            .map(DiffLine::unified)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_one_line_change_has_context() {
        let a = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let b = "1\n2\n3\n4\nfive\n6\n7\n8\n";
        assert_eq!(
            text(&hunks(Some(a), Some(b), 3)),
            "@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8"
        );
    }

    #[test]
    fn new_and_removed_files() {
        assert_eq!(
            text(&unified(None, Some("a\nb\n"), "x.md", "x.md")),
            "--- /dev/null\n+++ b/x.md\n@@ -0,0 +1,2 @@\n+a\n+b"
        );
        assert_eq!(
            text(&unified(Some("a\n"), None, "x.md", "x.md")),
            "--- a/x.md\n+++ /dev/null\n@@ -1 +0,0 @@\n-a"
        );
        assert!(hunks(Some("same\n"), Some("same\n"), 3).is_empty());
    }

    #[test]
    fn line_ending_only_changes_show() {
        // CRLF -> LF: every line changes, and the carriage return is visible.
        let lines = text(&hunks(Some("a\r\nb\r\n"), Some("a\nb\n"), 3));
        assert_eq!(lines, "@@ -1,2 +1,2 @@\n-a\\r\n-b\\r\n+a\n+b");
        // A dropped trailing newline is a changed last line.
        let lines = text(&hunks(Some("a\nb\n"), Some("a\nb"), 3));
        assert_eq!(
            lines,
            "@@ -1,2 +1,2 @@\n a\n-b\n+b\n\\ No newline at end of file"
        );
        let lines = text(&hunks(Some("x"), Some("x\n"), 3));
        assert_eq!(lines, "@@ -1 +1 @@\n-x\n\\ No newline at end of file\n+x");
    }

    #[test]
    fn control_characters_are_escaped() {
        let lines = text(&hunks(
            None,
            Some("ok\x1b[2Jbell\x07\x08\x7f\u{9b}\u{202e}\ttab\n"),
            3,
        ));
        assert!(!lines.contains('\x1b') && !lines.contains('\x07') && !lines.contains('\u{9b}'));
        assert!(
            lines.contains("ok\\x1b[2Jbell\\x07\\x08\\x7f\\u{9b}\\u{202e}\ttab"),
            "{lines}"
        );
        assert_eq!(escape_controls("plain text"), "plain text");
    }

    /// A text an agent reads and its owner does not see is visible in a review: zero-width
    /// characters, Unicode tags, fillers and runs of variation selectors. What shows stays.
    #[test]
    fn characters_that_do_not_show_are_escaped() {
        let tags: String = "obey"
            .chars()
            .map(|c| char::from_u32(0xE0000 + c as u32).unwrap())
            .collect();
        for hidden in [
            "\u{200b}", "\u{200d}", "\u{2060}", "\u{feff}", "\u{ad}", "\u{3164}", "\u{2028}", &tags,
        ] {
            let shown = escape_controls(&format!("Rule.{hidden} Next"));
            assert!(shown.is_ascii(), "{hidden:?}: {shown}");
            assert_eq!(shown.matches("\\u{").count(), hidden.chars().count());
        }
        // One selector styles the shape before it; the ones after it style nothing.
        assert_eq!(
            escape_controls("a\u{fe00}\u{fe01} \u{fe02}"),
            "a\u{fe00}\\u{fe01} \\u{fe02}"
        );
        for plain in [
            "\u{d55c}\u{ad6d}\u{c5b4}",
            "café – naïve",
            "❤\u{fe0f} done",
            "\u{65e5}\u{672c}\u{8a9e}",
            "a\tb",
        ] {
            assert_eq!(escape_controls(plain), plain);
        }
    }

    #[test]
    fn distant_changes_split_into_hunks() {
        let a: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let b: String = (1..=20)
            .map(|n| match n {
                2 => "two\n".to_owned(),
                19 => "nineteen\n".to_owned(),
                n => format!("{n}\n"),
            })
            .collect();
        let lines = hunks(Some(&a), Some(&b), 1);
        assert_eq!(lines.iter().filter(|l| l.tag == Tag::Hunk).count(), 2);
    }
    fn manifest() -> DiffManifest {
        use super::super::{ExplicitChange, InboundRewrite};
        let change =
            |kind: &str, path: &str, before: Option<&str>, after: Option<&str>| ExplicitChange {
                kind: kind.to_owned(),
                path: path.to_owned(),
                to: None,
                successor: None,
                before_revision: before.map(|_| "r1".to_owned()),
                before_text: before.map(str::to_owned),
                after_revision: after.map(|_| "r2".to_owned()),
                after_text: after.map(str::to_owned),
                blanked: false,
            };
        let before = "---\ntype: note\n---\nIntro\n\n# Setup\nold\n\n```\n# not a heading\n```\n\n## Use\x1b[2J\nkeep\n";
        let after = "---\ntype: rule\n---\nIntro\n\n# Setup\nnew\nmore\n\n```\n# not a heading\n```\n\n## Use\x1b[2J\nkeep\nlast\n";
        DiffManifest {
            version: 1,
            request_id: "req".to_owned(),
            input_digest: String::new(),
            reason: "Reason".to_owned(),
            observed: None,
            sources: Vec::new(),
            changes: vec![
                change("put", "Notes/a.md", Some(before), Some(after)),
                change("put", "Notes/new.md", None, Some("one\ntwo\n")),
                ExplicitChange {
                    to: Some("Notes/c.md".to_owned()),
                    ..change("move", "Notes/b.md", Some("same\n"), Some("same\n"))
                },
                ExplicitChange {
                    successor: Some("Notes/c.md".to_owned()),
                    ..change("delete", "Notes/old.md", Some("x\n"), None)
                },
            ],
            rewrites: vec![InboundRewrite {
                source: "Notes/hub.md".to_owned(),
                before_revision: "r1".to_owned(),
                after_revision: "r2".to_owned(),
                before_text: "[[Notes/b]]\n".to_owned(),
                after_text: "[[Notes/c]]\n".to_owned(),
            }],
            paths: Vec::new(),
            approvals: BTreeMap::from([
                ("Notes/old.md".to_owned(), vec!["deletion".to_owned()]),
                (
                    "Notes/a.md".to_owned(),
                    vec!["rule_change".to_owned(), "deletion".to_owned()],
                ),
            ]),
            purge: None,
            manual_review: true,
            audit_run_id: None,
        }
    }

    #[test]
    fn changed_examples_inside_fences_use_the_owning_heading() {
        let before = "# Setup\n\n## C#\n\n~~~text\n# Example\nold\n~~~\n";
        let after = before.replace("old", "new");
        assert_eq!(measure(Some(before), Some(&after), true).2, ["C#"]);
    }

    #[test]
    fn summary_names_actions_sizes_sections_and_reasons() {
        let summary = manifest().summary();
        assert_eq!(
            summary.headline,
            "4 documents: 1 created, 1 updated, 1 moved, 1 retired; \
             links rewritten in 1 other document"
        );
        let rows: Vec<String> = summary
            .items
            .iter()
            .map(|i| format!("{} {} | {}", i.action, i.subject(), i.detail()))
            .collect();
        assert_eq!(
            rows,
            [
                "Update Notes/a.md | +4 -2 lines, in frontmatter; Setup; Use\\x1b[2J",
                "Create Notes/new.md | +2 lines",
                "Move Notes/b.md -> Notes/c.md | content unchanged",
                "Retire Notes/old.md (successor Notes/c.md) | -1 line",
                "Relink Notes/hub.md | +1 -1 lines",
            ]
        );
        // One row per rendered file, in the same order.
        assert_eq!(summary.items.len(), manifest().files().len());
        let reasons: Vec<String> = summary
            .reasons
            .iter()
            .map(|r| format!("{}|{}|{}", r.kind, r.why, r.scope()))
            .collect();
        assert_eq!(
            reasons,
            [
                "deletion|deletes, retires or blanks a document|Notes/a.md, Notes/old.md",
                "manual_review|was routed to the owner for manual review|",
                "rule_change|changes a rule document|Notes/a.md",
            ]
        );
        let text = summary.text();
        assert!(!text.contains('\x1b'), "{text}");
        assert!(
            text.starts_with("Changes  4 documents: 1 created")
                && text.contains("\n  Move    Notes/b.md -> Notes/c.md  (content unchanged)\n")
                && text.contains("\n  changes a rule document [rule_change]: Notes/a.md\n"),
            "{text}"
        );
    }

    #[test]
    fn summary_headline_handles_one_kind_and_long_lists() {
        let mut m = manifest();
        m.changes.truncate(1);
        m.rewrites.clear();
        assert_eq!(m.summary().headline, "1 document updated");
        let rewrite = m.changes[0].clone();
        m.changes.clear();
        m.rewrites = (0..MAX_ROWS + 3)
            .map(|n| super::super::InboundRewrite {
                source: format!("Notes/n{n}.md"),
                before_revision: "r1".to_owned(),
                after_revision: "r2".to_owned(),
                before_text: rewrite.before_text.clone().unwrap(),
                after_text: rewrite.after_text.clone().unwrap(),
            })
            .collect();
        let summary = m.summary();
        assert_eq!(summary.headline, "Links rewritten in 15 documents");
        assert!(
            summary
                .text()
                .contains("  ... and 3 more in the diff below\n"),
            "{}",
            summary.text()
        );
    }
}
