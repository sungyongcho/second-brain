//! Paragraph keys and the duplicate-paragraph hashes `health` joins on.

use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::Document;
use super::markdown::{Body, Paragraph};
use super::types::Role;
use crate::wording::is_format;

/// The shortest key of a paragraph's own text (see [`paragraph_hashes`]), in Unicode scalar
/// values, that counts as a shared paragraph.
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

/// A paragraph's own text: the paragraph without its wikilinks, given the sorted spans of the
/// document's wikilinks in `text`. `None` when the paragraph holds no wikilink.
fn own_text(text: &str, p: &Paragraph, links: &[(usize, usize)]) -> Option<String> {
    let first = links.partition_point(|(start, _)| *start < p.start);
    let mut own = String::new();
    let mut at = p.start;
    for &(start, end) in links[first..].iter().take_while(|(_, end)| *end <= p.end) {
        if at <= start {
            own.push_str(&text[at..start]);
            at = end;
        }
    }
    (at > p.start).then(|| own + &text[at..p.end])
}

/// The hashes of a document's top-level paragraphs whose own text has a key of at least
/// [`DUPLICATE_MIN_CHARS`] characters; a log has none.
///
/// A paragraph's own text is what stands outside its wikilinks: every `[[...]]` and `![[...]]`
/// the parser read in it is left out, target, anchor and shown text alike. A paragraph that
/// only links elsewhere is therefore never a shared one, however long its links are. A
/// paragraph that is hashed is hashed over its whole key, links included.
pub fn paragraph_hashes(doc: &Document) -> Vec<ParagraphHash> {
    if doc.role() == Role::Log {
        return Vec::new();
    }
    hashes_of(&doc.text, &doc.body)
}

/// The paragraph hashes of a text that is no Vault document, such as an agent's instruction
/// file: its body is read as a document's is and hashed by the same test, so a paragraph of
/// it that stands verbatim in a document has that document's hash.
pub fn text_hashes(text: &str) -> Vec<ParagraphHash> {
    let body = super::markdown::parse_body(text, super::text::split(text).body_start());
    hashes_of(text, &body)
}

/// The test for a shared paragraph, over a text and its parsed body.
fn hashes_of(text: &str, body: &Body) -> Vec<ParagraphHash> {
    let mut links: Vec<(usize, usize)> = body
        .links
        .iter()
        .filter_map(|l| l.start.zip(l.end))
        .collect();
    links.sort_unstable();
    body.paragraphs
        .iter()
        .filter_map(|p| {
            let key = paragraph_key(&text[p.start..p.end]);
            let own = match own_text(text, p, &links) {
                Some(own) => paragraph_key(&own).chars().count(),
                None => key.chars().count(),
            };
            (own >= DUPLICATE_MIN_CHARS).then_some((key, p.line))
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

    /// The hashes of a note holding `paragraphs` under a frontmatter and a lead: the first
    /// stands on line 8.
    fn hashes(paragraphs: &[&str]) -> Vec<ParagraphHash> {
        let head = "---\nrelated: \"[[Notes/embedding-models]]\"\n---\n# T\n\nLead.\n\n";
        paragraph_hashes(&doc(
            "Notes/a.md",
            &format!("{head}{}\n", paragraphs.join("\n\n")),
        ))
    }

    fn lines(paragraphs: &[&str]) -> Vec<usize> {
        hashes(paragraphs).iter().map(|h| h.start_line).collect()
    }

    fn chars(text: &str) -> usize {
        paragraph_key(text).chars().count()
    }

    #[test]
    fn a_paragraph_that_only_links_elsewhere_is_not_hashed() {
        for links in [
            // One link.
            "[[Projects/acme-api/acme-api|The hub of the Acme API project]]",
            // Several links with separators, on one line and on two.
            "[[Notes/search-glossary|Search glossary]] \u{b7} [[Notes/embedding-models|Embedding models]]",
            "[[Notes/search-glossary|Search glossary]], [[Notes/embedding-models]] and [[#Details]].",
            "[[Notes/search-glossary|Search glossary]]\n[[Notes/embedding-models|Embedding models]]",
            // An embed.
            "![[Notes/views/open-work.base#Open work of this project]]",
            // An escaped marker before a link.
            "\\* [[Notes/unit-conventions#Rounding|How every total in this table is rounded]]",
        ] {
            assert!(chars(links) >= DUPLICATE_MIN_CHARS, "{links}");
            assert_eq!(lines(&[links]), Vec::<usize>::new(), "{links}");
            // The same with CRLF line ends.
            let crlf = format!(
                "# T\r\n\r\nLead.\r\n\r\n{}\r\n",
                links.replace('\n', "\r\n")
            );
            assert!(
                paragraph_hashes(&doc("Notes/a.md", &crlf)).is_empty(),
                "{links}"
            );
        }
    }

    #[test]
    fn a_paragraph_with_forty_characters_of_its_own_is_hashed_whole() {
        let link = "[[Notes/search-glossary|the search glossary]]";
        let short = format!("Only thirty-nine characters {link} beside one.");
        let mixed = format!("Forty characters stand {link} beside this link.");
        assert_eq!(chars("Only thirty-nine characters beside one."), 39);
        assert_eq!(chars("Forty characters stand beside this link."), 40);
        // A link's characters never count towards the threshold...
        assert_eq!(lines(&[&short, &mixed]), [10]);
        // ...and a hashed paragraph is hashed over its whole key, the link included.
        let whole: String = Sha256::digest(paragraph_key(&mixed).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hashes(&[&mixed])[0].hash, whole);
        let other = mixed.replace("search-glossary", "embedding-models");
        assert_ne!(hashes(&[&other])[0].hash, whole);
    }

    /// A text that is no Vault document hashes its paragraphs as a document does: the same
    /// paragraph has the same hash, wherever it stands and however its lines are wrapped.
    #[test]
    fn a_text_outside_the_vault_hashes_like_a_document() {
        let shared = "Write durable notes in English so that search works in every session.";
        let rule = doc(
            "System/rules/shared.md",
            &format!("# Shared\n\nLead.\n\n## Language\n\n{shared}\n"),
        );
        let wrapped = shared.replace(" so that ", "\nso that ");
        let file = format!(
            "---\nname: agent\n---\n# Instructions\n\n- A list item is no paragraph: {shared}\n\n\
             {wrapped}\n\nA short one.\n\n[[Notes/a|Only a link that is long enough to count otherwise]]\n"
        );
        let found = text_hashes(&file);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].start_line, 8);
        let in_rule = paragraph_hashes(&rule);
        assert_eq!(in_rule.len(), 1);
        assert_eq!(found[0].hash, in_rule[0].hash);
        assert!(text_hashes("").is_empty());
    }

    #[test]
    fn brackets_the_parser_reads_as_text_are_the_paragraphs_own() {
        // A code span and an escaped bracket hold no link, so their characters count.
        for text in [
            "`[[Notes/search-glossary|Search glossary]]` `[[Notes/embedding-models]]`",
            "\\[[Notes/search-glossary|Search glossary and every term in it]]",
        ] {
            assert_eq!(lines(&[text]), [8], "{text}");
        }
    }
}
