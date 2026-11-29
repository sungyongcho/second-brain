//! A small line diff (longest common subsequence) and its unified rendering.

use serde::Serialize;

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

/// A text with every control character a terminal could act on shown as a visible escape:
/// C0 controls other than tab (`\r`, `\n`, `\x1b`, ...), DEL, C1 controls and the bidirectional
/// overrides and isolates. Display-only; stored bytes never change.
pub fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push('\t'),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            '\u{80}'..='\u{9f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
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
}
