//! Text hygiene and frontmatter splitting.
//!
//! Core is UTF-8-neutral: any script reads, but control characters, line and paragraph
//! separators, non-characters and every space separator other than the ASCII space (`U+00A0`,
//! `U+1680`, `U+2000`-`U+200A`, `U+202F`, `U+205F`, `U+3000`) are refused, as is a bare CR.

/// Whether `c` is outside the character range of a document's text.
pub fn forbidden(c: char) -> bool {
    matches!(
        c,
        '\u{00}'..='\u{08}'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{0e}'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{fffe}'
            | '\u{ffff}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

/// Whether `c` is refused in a path segment (also tab, LF and CR).
pub fn forbidden_in_names(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r') || forbidden(c)
}

/// The class of [`forbidden`] as a regex character-class body, for documentation and fixtures.
pub const FORBIDDEN_CLASS: &str = "\\x00-\\x08\\x0b\\x0c\\x0e-\\x1f\\x7f-\\x9f\\u2028\\u2029\\ufffe\\uffff\\xa0\\u1680\\u2000-\\u200a\\u202f\\u205f\\u3000";

/// Whether a put's text blanks its document: only white space, and valid document text. A
/// payload with a forbidden character or a bare CR is never blank: the judge reads it as the
/// text it is and refuses it (`text_invalid`).
pub fn blank_payload(text: &str) -> bool {
    text.trim().is_empty() && first_fault(text).is_none()
}

/// Why bytes are not a document's text, and the 1-based line of the fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextFault {
    pub detail: String,
    pub line: usize,
}

/// The 1-based line of byte offset `position` in `text`.
pub fn line_number(text: &str, position: usize) -> usize {
    text.as_bytes()[..position.min(text.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

/// Decodes UTF-8 and refuses a forbidden character or a bare CR.
pub fn read_text(data: &[u8]) -> Result<&str, TextFault> {
    let text = std::str::from_utf8(data).map_err(|e| {
        let at = e.valid_up_to();
        TextFault {
            detail: format!("byte {at} is not UTF-8"),
            line: data[..at].iter().filter(|b| **b == b'\n').count() + 1,
        }
    })?;
    if let Some((position, detail)) = first_fault(text) {
        return Err(TextFault {
            detail,
            line: line_number(text, position),
        });
    }
    Ok(text)
}

fn first_fault(text: &str) -> Option<(usize, String)> {
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\r' {
            if chars.peek().map(|(_, n)| *n) != Some('\n') {
                return Some((i, "a bare CR is outside the character range".to_owned()));
            }
        } else if forbidden(c) {
            return Some((
                i,
                format!("U+{:04X} is outside the character range", c as u32),
            ));
        }
    }
    None
}

/// How a text splits into frontmatter and body. Offsets are bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// The text does not open with a `---` line.
    NoFrontmatter,
    /// A `---` line opens a frontmatter that no `---` line closes; the body starts at 0.
    Unclosed { yaml_start: usize },
    /// The YAML is `text[yaml.0..yaml.1]`; the body starts at `body_start`.
    Closed {
        yaml: (usize, usize),
        body_start: usize,
    },
}

impl Split {
    /// Where the body starts.
    pub fn body_start(&self) -> usize {
        match self {
            Split::Closed { body_start, .. } => *body_start,
            _ => 0,
        }
    }
}

fn dash_line_end(text: &str, at: usize) -> Option<usize> {
    // `---[ \t]*` then an optional CR; returns the offset after the optional CR.
    let rest = &text[at..];
    let rest_b = rest.as_bytes();
    if !rest.starts_with("---") {
        return None;
    }
    let mut i = 3;
    while i < rest_b.len() && (rest_b[i] == b' ' || rest_b[i] == b'\t') {
        i += 1;
    }
    if i < rest_b.len() && rest_b[i] == b'\r' {
        i += 1;
    }
    Some(at + i)
}

/// Splits a text: a frontmatter opens with a first line `---` (trailing blanks allowed) and closes
/// with the next line that is `---`.
pub fn split(text: &str) -> Split {
    let Some(after) = dash_line_end(text, 0) else {
        return Split::NoFrontmatter;
    };
    if text.as_bytes().get(after) != Some(&b'\n') {
        return Split::NoFrontmatter;
    }
    let yaml_start = after + 1;
    let mut line_start = yaml_start;
    while line_start <= text.len() {
        if let Some(end) = dash_line_end(text, line_start)
            && (end == text.len() || text.as_bytes()[end] == b'\n')
        {
            let body_start = end + usize::from(text.as_bytes().get(end) == Some(&b'\n'));
            return Split::Closed {
                yaml: (yaml_start, line_start),
                body_start,
            };
        }
        match text[line_start..].find('\n') {
            Some(nl) => line_start += nl + 1,
            None => break,
        }
    }
    Split::Unclosed { yaml_start }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hygiene_refuses_invisible_spaces_and_bare_cr() {
        assert!(read_text(b"a\r\nb").is_ok());
        assert_eq!(
            read_text("a\nb\u{a0}".as_bytes()).unwrap_err(),
            TextFault {
                detail: "U+00A0 is outside the character range".into(),
                line: 2
            }
        );
        assert_eq!(
            read_text(b"a\rb").unwrap_err().detail,
            "a bare CR is outside the character range"
        );
        assert_eq!(
            read_text(b"# B\n\nBad \xff.").unwrap_err(),
            TextFault {
                detail: "byte 9 is not UTF-8".into(),
                line: 3
            }
        );
        assert!(read_text("zero\u{200b}width".as_bytes()).is_ok());
    }

    #[test]
    fn frontmatter_splits() {
        assert_eq!(split("# T\n"), Split::NoFrontmatter);
        assert_eq!(split("---\na: 1\n# T\n"), Split::Unclosed { yaml_start: 4 });
        assert_eq!(
            split("---\na: 1\n---\n# T\n"),
            Split::Closed {
                yaml: (4, 9),
                body_start: 13
            }
        );
        assert_eq!(
            split("--- \r\na: 1\r\n---\r\n# T\r\n"),
            Split::Closed {
                yaml: (6, 12),
                body_start: 17
            }
        );
        assert_eq!(
            split("---\n---"),
            Split::Closed {
                yaml: (4, 4),
                body_start: 7
            }
        );
    }
}
