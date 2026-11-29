//! The `Acknowledged` trailer of a Core commit:
//!
//! ```text
//! Acknowledged: <commit> <digest> <path>
//! ```
//!
//! - `<commit>` is the full object id of the acknowledged commit (40 or 64 lower-case hex).
//! - `<digest>` is `clean`, `unknown` or 64 lower-case hex ([`Digest`]).
//! - `<path>` is the repository as its hub lists it, without a trailing `/`. It is the rest of
//!   the line, so a path that holds spaces reads back. A path that starts with `"`, begins or
//!   ends with whitespace, or holds a control character is written as a JSON string, the rule
//!   `Moved` and `Retired` use for their names.
//!
//! A commit carries one line for each acknowledged state. The commit of a reason
//! (`second-brain record skip`) also carries `Record-Skip: <owner>`.

use std::fmt;

use serde::{Serialize, Serializer};

/// The trailer key of an acknowledged state.
pub const ACKNOWLEDGED: &str = "Acknowledged";

/// The trailer key that marks the commit of a reason; its value is the owner.
pub const RECORD_SKIP: &str = "Record-Skip";

/// Whether `text` is a full Git object id: 40 or 64 lower-case hex digits.
pub fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A listed repository path without its trailing slashes (the root stays `/`).
pub fn trimmed(path: &str) -> &str {
    let cut = path.trim_end_matches('/');
    if cut.is_empty() && path.starts_with('/') {
        "/"
    } else {
        cut
    }
}

/// The uncommitted tracked changes of a checkout, as one value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Digest {
    /// No tracked path differs from `HEAD`.
    Clean,
    /// The changes could not be read in time.
    Unknown,
    /// SHA-256 (64 lower-case hex) over the tracked paths that differ from `HEAD` and what
    /// the work tree holds at each ([`super::probe::read_state`]).
    Changed(String),
}

impl Digest {
    pub fn as_str(&self) -> &str {
        match self {
            Digest::Clean => "clean",
            Digest::Unknown => "unknown",
            Digest::Changed(hex) => hex,
        }
    }

    /// Reads a digest as a trailer or the cache writes it.
    pub fn parse(text: &str) -> Option<Digest> {
        match text {
            "clean" => Some(Digest::Clean),
            "unknown" => Some(Digest::Unknown),
            hex if hex.len() == 64
                && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                Some(Digest::Changed(hex.to_owned()))
            }
            _ => None,
        }
    }

    /// Whether the changes were read.
    pub fn is_known(&self) -> bool {
        !matches!(self, Digest::Unknown)
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// One acknowledged state of a repository.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Acknowledgement {
    /// The repository as its hub lists it.
    pub repository: String,
    /// The commit that was its `HEAD`.
    pub commit: String,
    pub digest: Digest,
}

fn needs_quotes(path: &str) -> bool {
    path.starts_with('"')
        || path.starts_with(char::is_whitespace)
        || path.ends_with(char::is_whitespace)
        || path.chars().any(char::is_control)
}

impl Acknowledgement {
    /// The trailer's value.
    pub fn value(&self) -> String {
        let path = if needs_quotes(&self.repository) {
            serde_json::to_string(&self.repository).expect("a string serializes")
        } else {
            self.repository.clone()
        };
        format!("{} {} {path}", self.commit, self.digest)
    }

    /// Reads a trailer's value; `None` for anything [`Acknowledgement::value`] never writes.
    pub fn parse(value: &str) -> Option<Acknowledgement> {
        let (commit, rest) = value.split_once(' ')?;
        let (digest, path) = rest.split_once(' ')?;
        if !is_commit_id(commit) {
            return None;
        }
        let digest = Digest::parse(digest)?;
        let repository = if path.starts_with('"') {
            serde_json::from_str::<String>(path).ok()?
        } else {
            path.to_owned()
        };
        if repository.is_empty() {
            return None;
        }
        Some(Acknowledgement {
            repository,
            commit: commit.to_owned(),
            digest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{format_message, trailers};

    fn ack(repository: &str, digest: Digest) -> Acknowledgement {
        Acknowledgement {
            repository: repository.to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            digest,
        }
    }

    /// Every path reads back exactly through a commit message, spaces, quotes and control
    /// characters included, and a plain path stays unquoted.
    #[test]
    fn values_round_trip_for_every_path() {
        for path in [
            "/srv/src/billing",
            "/srv/my projects/billing service",
            "/srv/src/a -> b",
            "/srv/src/\"quoted\"",
            "\"/starts with a quote",
            "/srv/src/trailing space ",
            " /leading space",
            "/srv/src/tab\there",
            "/srv/src/line\nbreak",
            "/srv/src/caf\u{e9}",
            "/",
        ] {
            for digest in [
                Digest::Clean,
                Digest::Unknown,
                Digest::Changed("ab".repeat(32)),
            ] {
                let wanted = ack(path, digest);
                let value = wanted.value();
                assert!(!value.contains('\n'), "{value:?} stays on one line");
                assert_eq!(
                    Acknowledgement::parse(&value),
                    Some(wanted.clone()),
                    "{value}"
                );
                // Through a commit message and the trailer parser.
                let message = format_message(
                    "Subject",
                    &[
                        ("Request-Id".to_owned(), "r".to_owned()),
                        (ACKNOWLEDGED.to_owned(), value.clone()),
                    ],
                );
                let read: Vec<Acknowledgement> = trailers(&message)
                    .iter()
                    .filter(|(k, _)| k == ACKNOWLEDGED)
                    .filter_map(|(_, v)| Acknowledgement::parse(v))
                    .collect();
                assert_eq!(read, [wanted], "{message}");
            }
        }
        assert_eq!(
            ack("/srv/my projects/billing", Digest::Clean).value(),
            "0123456789abcdef0123456789abcdef01234567 clean /srv/my projects/billing"
        );
    }

    #[test]
    fn malformed_values_are_no_acknowledgement() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        for value in [
            "",
            commit,
            &format!("{commit} clean"),
            &format!("{commit} clean "),
            &format!("{commit} dirty /srv/src/app"),
            &format!("{} clean /srv/src/app", &commit[..39]),
            &format!("{} clean /srv/src/app", commit.to_uppercase()),
            &format!("{commit} {} /srv/src/app", "g".repeat(64)),
            &format!("{commit} clean \"unclosed"),
        ] {
            assert_eq!(Acknowledgement::parse(value), None, "{value:?}");
        }
        // A SHA-256 repository names its commits with 64 digits.
        let long = format!("{} unknown /srv/src/app", "a".repeat(64));
        assert!(Acknowledgement::parse(&long).is_some());
    }

    #[test]
    fn digests_and_paths() {
        assert_eq!(Digest::parse("clean"), Some(Digest::Clean));
        assert_eq!(Digest::parse("unknown"), Some(Digest::Unknown));
        assert_eq!(Digest::parse("CLEAN"), None);
        assert!(Digest::Clean.is_known() && !Digest::Unknown.is_known());
        assert_eq!(
            serde_json::to_string(&Digest::Changed("0".repeat(64))).unwrap(),
            format!("\"{}\"", "0".repeat(64))
        );
        assert_eq!(trimmed("/srv/src/app/"), "/srv/src/app");
        assert_eq!(trimmed("/srv/src/app//"), "/srv/src/app");
        assert_eq!(trimmed("/"), "/");
        assert_eq!(trimmed("relative/"), "relative");
        assert!(is_commit_id(&"a".repeat(40)) && is_commit_id(&"a".repeat(64)));
        assert!(!is_commit_id(&"a".repeat(41)) && !is_commit_id(&"A".repeat(40)));
    }
}
