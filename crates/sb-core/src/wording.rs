//! Text helpers of the judge: which characters print, what whitespace is, how a finding quotes a
//! value, and the string form of the canonical JSON.
//!
//! A finding quotes a text in double quotes with `\\`, `\"`, `\n`, `\r`, `\t` and `\u{...}` for
//! every character that does not print, so an invisible character in a path or a field shows.

use std::sync::LazyLock;

use regex::Regex;

static NOT_PRINTABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]").expect("category class")
});

static FORMAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Cf}").expect("Cf class"));

/// Whether `c` prints as itself in a quoted string (everything but controls, format characters,
/// private-use, unassigned code points and separators other than the ASCII space).
pub fn is_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    let mut buf = [0u8; 4];
    !NOT_PRINTABLE.is_match(c.encode_utf8(&mut buf))
}

/// Whether `c` is a Unicode format character (general category `Cf`).
pub fn is_format(c: char) -> bool {
    let mut buf = [0u8; 4];
    FORMAT.is_match(c.encode_utf8(&mut buf))
}

/// Whitespace: the Unicode `White_Space` characters and the separators U+001C to U+001F.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0b}'
            | '\u{0c}'
            | '\r'
            | '\u{1c}'..='\u{1f}'
            | ' '
            | '\u{85}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

/// `text` without leading and trailing whitespace ([`is_space`]).
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `text` split on whitespace runs and joined by single spaces.
pub fn fold_whitespace(text: &str) -> String {
    text.split(is_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` as a finding quotes it: in double quotes, with backslash escapes for the quote, the
/// backslash, `\n`, `\r` and `\t`, and `\u{...}` for every other character that does not print.
pub fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if is_printable(c) => out.push(c),
            c => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
        }
    }
    out.push('"');
    out
}

/// [`quoted`], with every character outside ASCII written as `\u{...}` too: for two texts that
/// print alike.
pub fn quoted_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for c in quoted(text).chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        }
    }
    out
}

/// An integer with `,` thousands separators.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

/// The string escapes of the canonical JSON: `\"`, `\\`, `\n`, `\r`, `\t`, `\b`, `\f` and
/// `\u00XX` for the other C0 controls; everything else, non-ASCII text included, is written raw.
/// Returns the escaped body without surrounding quotes.
pub fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// A quoted JSON string ([`json_escape`] inside double quotes).
pub fn json_string(text: &str) -> String {
    format!("\"{}\"", json_escape(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_quoted_with_visible_escapes() {
        assert_eq!(quoted("running"), "\"running\"");
        assert_eq!(quoted("it's"), "\"it's\"");
        assert_eq!(quoted("a'b\"c"), "\"a'b\\\"c\"");
        assert_eq!(
            quoted("Notes/bad\u{a0}name.md"),
            "\"Notes/bad\\u{a0}name.md\""
        );
        assert_eq!(quoted("x\u{3000}y"), "\"x\\u{3000}y\"");
        assert_eq!(quoted("x\u{200b}y"), "\"x\\u{200b}y\"");
        assert_eq!(quoted("cafe\u{301}"), "\"cafe\u{301}\"");
        assert_eq!(quoted("a\\b\n\r\t\0"), "\"a\\\\b\\n\\r\\t\\u{0}\"");
        assert_eq!(quoted_ascii("caf\u{e9}"), "\"caf\\u{e9}\"");
        assert_eq!(quoted_ascii("cafe\u{301}"), "\"cafe\\u{301}\"");
        assert_eq!(quoted_ascii("plain \"x\""), "\"plain \\\"x\\\"\"");
    }

    #[test]
    fn thousands_are_grouped() {
        assert_eq!(thousands(16001), "16,001");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000_000), "1,000,000");
    }

    #[test]
    fn whitespace_and_json() {
        assert_eq!(strip("\u{3000} a b \n"), "a b");
        assert_eq!(fold_whitespace(" a \n\t b "), "a b");
        assert_eq!(
            json_escape("q\"\\\n\u{1}\u{7f}\u{e9}"),
            "q\\\"\\\\\\n\\u0001\u{7f}\u{e9}"
        );
    }
}
