//! Paragraph keys and the duplicate-paragraph hashes `health` joins on.

use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::Document;
use super::types::Role;
use crate::wording::is_format;

/// The shortest paragraph key, in Unicode scalar values, that counts as a shared paragraph.
pub const DUPLICATE_MIN_CHARS: usize = 40;

static FOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t\r\n]+").expect("fold regex"));

/// The text without format characters (`Cf`), NFC-normalized.
pub fn visible_nfc(text: &str) -> String {
    text.chars().filter(|c| !is_format(*c)).nfc().collect()
}

/// A paragraph's key: visible, NFC, its blank runs folded to one space and trimmed. An empty key
/// means no paragraph.
pub fn paragraph_key(text: &str) -> String {
    FOLD.replace_all(&visible_nfc(text), " ")
        .trim_matches(' ')
        .to_owned()
}

/// One hashed paragraph of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParagraphHash {
    /// Position among the document's hashed paragraphs.
    pub ord: usize,
    /// SHA-256 hex of the paragraph key.
    pub hash: String,
    /// The paragraph's 1-based first line.
    pub start_line: usize,
}

/// The hashes of a document's top-level paragraphs whose key has at least
/// [`DUPLICATE_MIN_CHARS`] characters; a log has none.
pub fn paragraph_hashes(doc: &Document) -> Vec<ParagraphHash> {
    if doc.role() == Role::Log {
        return Vec::new();
    }
    doc.body
        .paragraphs
        .iter()
        .filter_map(|p| {
            let key = paragraph_key(&doc.text[p.start..p.end]);
            (key.chars().count() >= DUPLICATE_MIN_CHARS).then_some((key, p.line))
        })
        .enumerate()
        .map(|(ord, (key, start_line))| ParagraphHash {
            ord,
            hash: Sha256::digest(key.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            start_line,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{Reading, parse};
    use super::*;

    fn doc(path: &str, text: &str) -> Document {
        match parse(path, text.as_bytes()).unwrap() {
            Reading::Document(d) => d,
            Reading::Rejected(r) => panic!("{:?}", r.problems),
        }
    }

    #[test]
    fn keys_fold_and_normalize() {
        assert_eq!(paragraph_key("  a\t b\r\nc  "), "a b c");
        assert_eq!(paragraph_key("cafe\u{301}\u{200b}"), "caf\u{e9}");
        assert_eq!(paragraph_key(" \n "), "");
    }

    #[test]
    fn long_paragraphs_hash_alike() {
        let shared = "This paragraph is long enough to count as shared text.";
        let a = doc("Notes/a.md", &format!("# A\n\nShort lead.\n\n{shared}\n"));
        let b = doc("Notes/b.md", &format!("# B\n\nOther lead.\n\n{shared}\n"));
        let (ha, hb) = (paragraph_hashes(&a), paragraph_hashes(&b));
        assert_eq!(ha.len(), 1);
        assert_eq!(ha[0].hash, hb[0].hash);
        assert_eq!(ha[0].start_line, 5);
        let log = doc(
            "Projects/x/logs/2026-01-01-a.md",
            &format!("# L\n\nLead.\n\n{shared}\n"),
        );
        assert!(paragraph_hashes(&log).is_empty());
    }
}
