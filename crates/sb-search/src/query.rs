//! The UTF-8-neutral query normalizer and the FTS5 expressions of the lexical lanes.
//!
//! - A token is a maximal run of letters, digits, `_`, `-` and `/`; leading and trailing `-`
//!   and `/` are trimmed and a token with no letter or digit is dropped, so punctuation-only
//!   input normalizes to an empty query (never an FTS5 syntax error).
//! - The compact English stopword list is removed only when at least one other token remains.
//! - At most [`MAX_QUERY_TOKENS`] distinct tokens are kept, the first ones typed, so a pasted
//!   page of text never builds an FTS5 expression or an exact-lane scan of thousands of terms.
//! - Every FTS5 term is a double-quoted string (a token holds no quote, and quoting would
//!   double one), so no token is ever read as an FTS5 operator. A token holding `-` or `/`
//!   becomes an FTS5 phrase of its parts.

/// The compact English stopword list.
pub const STOPWORDS: [&str; 28] = [
    "a", "an", "the", "is", "are", "was", "were", "be", "of", "to", "in", "for", "on", "with",
    "at", "by", "from", "as", "it", "this", "that", "how", "does", "do", "what", "when", "where",
    "why",
];

/// The most distinct tokens a query keeps; later ones are dropped.
pub const MAX_QUERY_TOKENS: usize = 32;

/// The shortest ASCII token that gets a trailing `*` in the prefix lane.
pub const PREFIX_MIN_ASCII: usize = 3;
/// The shortest non-ASCII token (in Unicode scalar values) that gets a trailing `*`.
pub const PREFIX_MIN_NON_ASCII: usize = 2;

/// How the terms of one FTS5 expression combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combine {
    And,
    Or,
}

impl Combine {
    fn joiner(self) -> &'static str {
        match self {
            Combine::And => " AND ",
            Combine::Or => " OR ",
        }
    }
}

/// A normalized query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    /// The kept tokens, as typed (case preserved), in order, without duplicates.
    pub tokens: Vec<String>,
}

fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '/'
}

/// Every token of a text, as typed.
pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !is_token_char(c))
        .map(|t| t.trim_matches(|c| c == '-' || c == '/'))
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(str::to_owned)
        .collect()
}

/// Whether a token gets a trailing `*` in the prefix lane.
pub fn takes_prefix(token: &str) -> bool {
    let n = token.chars().count();
    if token.is_ascii() {
        n >= PREFIX_MIN_ASCII
    } else {
        n >= PREFIX_MIN_NON_ASCII
    }
}

/// An FTS5 string literal.
pub fn quote(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

/// Normalizes a query text.
pub fn normalize(text: &str) -> Query {
    let mut seen = std::collections::HashSet::new();
    let mut all: Vec<String> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    for token in tokenize(text) {
        let lower = token.to_lowercase();
        if !seen.insert(lower.clone()) {
            continue;
        }
        if !STOPWORDS.contains(&lower.as_str()) {
            kept.push(token.clone());
            if kept.len() == MAX_QUERY_TOKENS {
                break;
            }
        }
        if all.len() < MAX_QUERY_TOKENS {
            all.push(token);
        }
    }
    Query {
        tokens: if kept.is_empty() { all } else { kept },
    }
}

impl Query {
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// The lowercase tokens.
    pub fn lower(&self) -> Vec<String> {
        self.tokens.iter().map(|t| t.to_lowercase()).collect()
    }

    /// Lane 1A: quoted Porter terms, no `*`.
    pub fn exact(&self, combine: Combine) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        Some(
            self.tokens
                .iter()
                .map(|t| quote(t))
                .collect::<Vec<_>>()
                .join(combine.joiner()),
        )
    }

    /// Lane 1B: a trailing `*` on every token long enough for it; `None` when no token is.
    pub fn prefix(&self, combine: Combine) -> Option<String> {
        if !self.tokens.iter().any(|t| takes_prefix(t)) {
            return None;
        }
        Some(
            self.tokens
                .iter()
                .map(|t| {
                    if takes_prefix(t) {
                        format!("{}*", quote(t))
                    } else {
                        quote(t)
                    }
                })
                .collect::<Vec<_>>()
                .join(combine.joiner()),
        )
    }

    /// The lowercase tokens joined by single spaces, when there are at least two.
    pub fn phrase(&self) -> Option<String> {
        (self.tokens.len() >= 2).then(|| self.lower().join(" "))
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `needle` (lowercase) occurs in `haystack` (lowercase) bounded on both sides by a
/// character that is no letter, digit or `_` (or by the text's edge): `organ` occurs in
/// `life/organ-donor-card.md` but not in `organization`.
pub fn contains_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(found) = haystack[from..].find(needle) {
        let start = from + found;
        let end = start + needle.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
            return true;
        }
        from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_keep_identifiers_and_drop_punctuation() {
        assert_eq!(
            tokenize("How does the foo-bar flag (in Projects/acme) work?!"),
            [
                "How",
                "does",
                "the",
                "foo-bar",
                "flag",
                "in",
                "Projects/acme",
                "work"
            ]
        );
        assert_eq!(tokenize("--- ?? \"\" ** // -"), Vec::<String>::new());
        assert_eq!(
            tokenize("sqlite\u{c5d0}\u{c11c} \u{ac80}\u{c0c9}"),
            ["sqlite\u{c5d0}\u{c11c}", "\u{ac80}\u{c0c9}"]
        );
        assert_eq!(tokenize("__attr__ -x-"), ["__attr__", "x"]);
    }

    #[test]
    fn stopwords_go_only_when_something_remains() {
        assert_eq!(
            normalize("how does the writer lock work").tokens,
            ["writer", "lock", "work"]
        );
        assert_eq!(normalize("what is it").tokens, ["what", "is", "it"]);
        assert!(normalize("?!").is_empty());
        assert_eq!(normalize("Lock lock LOCK").tokens, ["Lock"]);
        // Order is kept; only the first spelling of a token stays.
        assert_eq!(normalize("b x B c X").tokens, ["b", "x", "c"]);
        // Stopwords stay when nothing else is left, also past other duplicates.
        assert_eq!(normalize("the THE of").tokens, ["the", "of"]);
    }

    #[test]
    fn fts_expressions_are_quoted() {
        let q = normalize("embed foo-bar \u{ac80} db");
        assert_eq!(
            q.exact(Combine::Or).unwrap(),
            "\"embed\" OR \"foo-bar\" OR \"\u{ac80}\" OR \"db\""
        );
        assert_eq!(
            q.prefix(Combine::And).unwrap(),
            "\"embed\"* AND \"foo-bar\"* AND \"\u{ac80}\" AND \"db\""
        );
        assert_eq!(normalize("db ab").prefix(Combine::Or), None);
        assert_eq!(
            normalize("\u{ac80}\u{c0c9}").prefix(Combine::Or).unwrap(),
            "\"\u{ac80}\u{c0c9}\"*"
        );
        assert_eq!(normalize("foo bar").phrase().unwrap(), "foo bar");
        assert_eq!(quote("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn a_long_query_keeps_a_bounded_number_of_tokens() {
        let text: String = (0..5000).map(|i| format!("word{i} the ")).collect();
        let q = normalize(&text);
        assert_eq!(q.tokens.len(), MAX_QUERY_TOKENS);
        assert_eq!(q.tokens[0], "word0");
        // Stopwords alone are kept, within the same bound.
        let only_stopwords = STOPWORDS.repeat(2).join(" ");
        assert_eq!(
            normalize(&only_stopwords).tokens.len(),
            STOPWORDS.len().min(MAX_QUERY_TOKENS)
        );
    }

    #[test]
    fn bounded_literals() {
        assert!(contains_bounded("life/organ-donor-card.md", "organ"));
        assert!(!contains_bounded("organization chart", "organ"));
        assert!(contains_bounded("the foo-bar identifier", "foo-bar"));
        assert!(!contains_bounded("foo bar words", "foo-bar"));
        assert!(contains_bounded("x organ", "organ"));
        assert!(!contains_bounded("reorgan", "organ"));
        assert!(contains_bounded(
            "\u{ac80}\u{c0c9} \u{c5d4}\u{c9c4}",
            "\u{ac80}\u{c0c9}"
        ));
        assert!(!contains_bounded(
            "\u{ac80}\u{c0c9}\u{c5d4}\u{c9c4}",
            "\u{ac80}\u{c0c9}"
        ));
    }
}
