//! Document reading and judging.
//!
//! A Vault path is placed from the path alone ([`path::place`]); a document's bytes are read into a
//! [`Document`] or a [`Rejected`] reading ([`parse`]); a set of readings is judged as a
//! [`corpus::Corpus`], and a change set against a corpus by [`corpus::check_candidate`].

pub mod anchors;
pub mod card;
pub mod corpus;
pub mod isolation;
pub mod links;
pub mod lint;
pub mod markdown;
pub mod paragraphs;
pub mod path;
pub mod roles;
pub(crate) mod rule_parts;
pub mod size;
pub mod text;
pub mod time;
pub mod types;
pub mod yaml;

use std::fmt;

use sha2::{Digest, Sha256};

pub use self::corpus::{
    Corpus, Source, Twin, Verdict, check_candidate, fold_name, survey, survey_listing,
};
pub use self::markdown::{Body, Heading, Link, MarkdownLink, Paragraph};
pub use self::path::{PRINCIPAL, PathSyntaxError, Place, check_syntax, place};
pub use self::roles::{JudgeRules, SignInProvider};
use self::text::Split;
pub use self::types::{
    ApprovalKind, Area, Code, Effect, FileKind, Problem, ProblemKey, Role, SliceState,
};
use self::yaml::{Node, NodeKind, Style, Value};

/// A document that reads: its text is in the character range, its frontmatter loads as a
/// mapping, and its body has no structural refusal.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub place: Place,
    /// SHA-256 hex of the bytes read.
    pub revision: String,
    pub text: String,
    /// The frontmatter mapping (empty without a frontmatter).
    pub header: Value,
    pub body: Body,
    pub evidence: crate::evidence::Reading,
    /// Every wikilink: the frontmatter's first, then the body's.
    pub occurrences: Vec<Link>,
}

impl Document {
    pub fn path(&self) -> &str {
        &self.place.path
    }

    pub fn role(&self) -> Role {
        self.place.role()
    }

    /// A slice's state, when it is one of the eight.
    pub fn state(&self) -> Option<SliceState> {
        if self.role() != Role::Slice {
            return None;
        }
        slice_state(&self.header)
    }

    /// The frontmatter value of `name`, `None` when the key is absent.
    pub fn field(&self, name: &str) -> Option<&Value> {
        self.header.get(name)
    }

    /// The Vault paths a link field names: each occurrence under the key whose target is one of
    /// the field's full-path wikilink values, in occurrence order (repeats kept).
    pub fn links(&self, name: &str) -> Vec<String> {
        let value = match self.header.get(name) {
            None | Some(Value::Null) => return Vec::new(),
            Some(value) => value,
        };
        if roles::model(self.role()).field(name).is_none() {
            return Vec::new();
        }
        let valid: Vec<String> = value
            .items()
            .into_iter()
            .filter_map(links::value_path)
            .collect();
        self.occurrences
            .iter()
            .filter(|l| l.place.as_deref() == Some(name) && l.anchor.is_none() && !l.embed)
            .filter_map(|l| l.target.as_deref().and_then(links::path_of))
            .filter(|p| valid.contains(p))
            .collect()
    }

    /// The text's length in Unicode scalar values.
    pub fn chars(&self) -> usize {
        self.text.chars().count()
    }
}

/// A document that does not read, with the problems that reject it. `text` and `body` are kept
/// when the text decoded.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub place: Place,
    pub revision: Option<String>,
    pub text: Option<String>,
    pub body: Option<Body>,
    pub problems: Vec<Problem>,
}

/// A document's reading.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    Document(Document),
    Rejected(Rejected),
}

impl Reading {
    pub fn place(&self) -> &Place {
        match self {
            Reading::Document(d) => &d.place,
            Reading::Rejected(r) => &r.place,
        }
    }

    pub fn path(&self) -> &str {
        &self.place().path
    }

    pub fn revision(&self) -> Option<&str> {
        match self {
            Reading::Document(d) => Some(&d.revision),
            Reading::Rejected(r) => r.revision.as_deref(),
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Reading::Document(d) => Some(&d.text),
            Reading::Rejected(r) => r.text.as_deref(),
        }
    }

    pub fn document(&self) -> Option<&Document> {
        match self {
            Reading::Document(d) => Some(d),
            Reading::Rejected(_) => None,
        }
    }
}

/// Why [`parse`] read no document: the path is not canonical, or names no document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    PathSyntax(PathSyntaxError),
    NotADocument(Place),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::PathSyntax(e) => e.fmt(f),
            ParseError::NotADocument(p) => write!(f, "{}: {}", p.path, p.kind.as_str()),
        }
    }
}

impl std::error::Error for ParseError {}

/// SHA-256 hex of bytes.
pub fn revision(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Loads the frontmatter of a decoded text: `{}` without one, or the refusal (detail, line).
pub fn load_header(text: &str, at: Split) -> Result<Value, (String, Option<usize>)> {
    match at {
        Split::NoFrontmatter => Ok(Value::Map(Vec::new())),
        Split::Unclosed { .. } => Err((
            "the frontmatter is not closed by a --- line".to_owned(),
            Some(1),
        )),
        Split::Closed { yaml: (s, e), .. } => {
            let first_line = text::line_number(text, s);
            match yaml::load(&text[s..e], first_line) {
                Err(err) => Err((err.detail, err.line)),
                Ok((_, value @ Value::Map(_))) => Ok(value),
                Ok(_) => Err(("the frontmatter is not a mapping".to_owned(), Some(1))),
            }
        }
    }
}

/// Read the state of a slice from its header, including on a disk-only pull.
pub fn slice_state(header: &Value) -> Option<SliceState> {
    header
        .get("state")
        .and_then(Value::as_str)
        .and_then(SliceState::from_name)
}

/// Reads a placed document's bytes. Pure: no IO, no clock, no other document.
pub fn reading(place: Place, data: &[u8]) -> Reading {
    let path = place.path.clone();
    let revision = revision(data);
    let text = match text::read_text(data) {
        Ok(text) => text,
        Err(fault) => {
            return Reading::Rejected(Rejected {
                place,
                revision: Some(revision),
                text: None,
                body: None,
                problems: vec![
                    Problem::new(Code::TextInvalid, path, fault.detail).at(Some(fault.line)),
                ],
            });
        }
    };
    let at = text::split(text);
    let header = load_header(text, at);
    let body = markdown::parse_body(text, at.body_start());
    let mut problems = Vec::new();
    if let Err((detail, line)) = &header {
        problems.push(Problem::new(Code::FrontmatterInvalid, &path, detail).at(*line));
    }
    problems.extend(
        body.issues
            .iter()
            .map(|i| Problem::new(i.code, &path, &i.detail).at(Some(i.line))),
    );
    match header {
        Ok(header) if problems.is_empty() => {
            let occurrences = link_occurrences_with(text, at, &body);
            let evidence = crate::evidence::read_body(text, &body);
            Reading::Document(Document {
                place,
                revision,
                text: text.to_owned(),
                header,
                body,
                evidence,
                occurrences,
            })
        }
        _ => Reading::Rejected(Rejected {
            place,
            revision: Some(revision),
            text: Some(text.to_owned()),
            body: Some(body),
            problems,
        }),
    }
}

/// Places `path` and reads its bytes.
pub fn parse(path: &str, data: &[u8]) -> Result<Reading, ParseError> {
    let place = place(path).map_err(ParseError::PathSyntax)?;
    if place.kind != FileKind::Document {
        return Err(ParseError::NotADocument(place));
    }
    Ok(reading(place, data))
}

/// Every wikilink of a decoded text: the frontmatter's, then the body's.
pub fn link_occurrences(text: &str) -> Vec<Link> {
    let at = text::split(text);
    let body = markdown::parse_body(text, at.body_start());
    link_occurrences_with(text, at, &body)
}

fn link_occurrences_with(text: &str, at: Split, body: &Body) -> Vec<Link> {
    let mut found = match at {
        Split::Closed { yaml, .. } => header_links(text, yaml),
        _ => Vec::new(),
    };
    found.extend(body.links.iter().cloned());
    found
}

fn scalars<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    match &node.kind {
        NodeKind::Scalar { .. } => out.push(node),
        NodeKind::Seq(items) => items.iter().for_each(|n| scalars(n, out)),
        NodeKind::Map(pairs) => pairs.iter().for_each(|(_, v)| scalars(v, out)),
    }
}

fn decoded(written: &str, style: Style) -> Option<String> {
    match style {
        Style::SingleQuoted => Some(written.replace("''", "'")),
        Style::DoubleQuoted if written.contains('\\') => {
            serde_json::from_str::<String>(&format!("\"{written}\"")).ok()
        }
        _ => Some(written.to_owned()),
    }
}

fn header_links(text: &str, (yaml_start, yaml_end): (usize, usize)) -> Vec<Link> {
    let yaml_text = &text[yaml_start..yaml_end];
    let first_line = text::line_number(text, yaml_start);
    let Ok(Some(root)) = yaml::compose(yaml_text, first_line) else {
        return Vec::new();
    };
    let NodeKind::Map(pairs) = &root.kind else {
        return Vec::new();
    };
    // Node offsets are character indices into the YAML; links need byte offsets into the text.
    let mut bytes: Vec<usize> = yaml_text.char_indices().map(|(i, _)| i).collect();
    bytes.push(yaml_text.len());
    let byte = |char_index: usize| yaml_start + bytes[char_index.min(bytes.len() - 1)];
    let (mut found, mut line, mut counted) = (Vec::new(), 1usize, 0usize);
    for (key, value) in pairs {
        let NodeKind::Scalar { value: key, .. } = &key.kind else {
            continue;
        };
        let mut nodes = Vec::new();
        scalars(value, &mut nodes);
        for node in nodes {
            let NodeKind::Scalar {
                value: content,
                style,
            } = &node.kind
            else {
                continue;
            };
            let (first, stop) = (byte(node.start), byte(node.end));
            line += text.as_bytes()[counted..first]
                .iter()
                .filter(|b| **b == b'\n')
                .count();
            counted = first;
            let mut read: Vec<Link> =
                markdown::scan_links(content, 1, &markdown::Placer::shifted(0))
                    .into_iter()
                    .map(|l| Link {
                        place: Some(key.clone()),
                        style: Some(*style),
                        span: None,
                        start: None,
                        end: None,
                        line,
                        ..l
                    })
                    .collect();
            let written =
                markdown::scan_links(&text[first..stop], line, &markdown::Placer::shifted(first));
            let agree = written.len() == read.len()
                && written.iter().zip(&read).all(|(w, r)| {
                    w.target.is_none() == r.target.is_none()
                        && (w.target.is_none()
                            || w.span.and_then(|(s, e)| decoded(&text[s..e], *style)) == r.target)
                });
            if agree {
                for (r, w) in read.iter_mut().zip(written) {
                    r.span = w.span;
                    r.line = w.line;
                    r.start = w.start;
                    r.end = w.end;
                }
            }
            found.extend(read);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_links_carry_spans_and_styles() {
        let text = "---\nsee: '[[Notes/it''s]]'\nalso: \"[[Notes/b\\u0041]]\"\n---\n# T\n\nL [[Notes/c]].\n";
        let links = link_occurrences(text);
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].target.as_deref(), Some("Notes/it's"));
        let (s, e) = links[0].span.unwrap();
        assert_eq!(&text[s..e], "Notes/it''s");
        assert_eq!(links[0].style, Some(Style::SingleQuoted));
        assert_eq!(links[1].target.as_deref(), Some("Notes/bA"));
        let (s, e) = links[1].span.unwrap();
        assert_eq!(&text[s..e], "Notes/b\\u0041");
        assert_eq!(links[2].place, None);
        let (s, e) = links[2].span.unwrap();
        assert_eq!(&text[s..e], "Notes/c");
    }

    #[test]
    fn readings() {
        let doc = parse(
            "Notes/a.md",
            b"---\nverified: 2026-01-01\n---\n# A\n\nLead.\n",
        )
        .unwrap();
        assert!(matches!(doc, Reading::Document(_)));
        let bad = parse("Notes/a.md", b"---\n- 1\n---\n# A\n").unwrap();
        let Reading::Rejected(r) = bad else { panic!() };
        assert_eq!(r.problems[0].detail, "the frontmatter is not a mapping");
        assert!(matches!(
            parse("Notes/a.png", b""),
            Err(ParseError::NotADocument(_))
        ));
    }
}
