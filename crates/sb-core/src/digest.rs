//! The canonical `input_digest` of a change request.
//!
//! The digest is the SHA-256 hex of the UTF-8 canonical JSON of `{reason, sources, observed,
//! changes}`: keys sorted, `,` and `:` separators, non-ASCII written raw, and the string escapes
//! of [`crate::wording::json_escape`]. `observed` is always present (null when absent); each
//! change carries its lower-case `kind`; a delete's `successor` is omitted when null. The request
//! id and the session are not part of it, so a replay with another request id digests the same.

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::wording::json_string;

/// One change of a request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Change {
    /// Writes `text` at `path`; `revision` is the revision the writer read, null for a new file.
    /// It is required: a request must say which it means, so a missing one is an input error.
    Put {
        path: String,
        #[serde(deserialize_with = "present")]
        revision: Option<String>,
        text: String,
    },
    /// Replaces exact passages of `path` as it stands at `revision`, and leaves the rest of it.
    Replace {
        path: String,
        revision: String,
        passages: Vec<Passage>,
    },
    /// Deletes `path`, optionally naming the document that succeeds it.
    Delete {
        path: String,
        revision: String,
        #[serde(default)]
        successor: Option<String>,
    },
    /// Moves `path` to `to`.
    Move {
        path: String,
        to: String,
        revision: String,
    },
}

/// One exact passage of a document and the text that takes its place.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Passage {
    /// It must stand in the document exactly once.
    pub old: String,
    pub new: String,
}

/// A field that must be present and may be null (serde treats a missing `Option` as null).
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(d)
}

/// The digested part of a change request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChangeRequest {
    pub reason: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub observed: Option<String>,
    pub changes: Vec<Change>,
}

fn optional(value: &Option<String>) -> String {
    value
        .as_deref()
        .map_or_else(|| "null".to_owned(), json_string)
}

fn change_json(change: &Change) -> String {
    // Keys in sorted order: kind, passages, path, revision, successor, text, to.
    match change {
        Change::Put {
            path,
            revision,
            text,
        } => format!(
            "{{\"kind\":\"put\",\"path\":{},\"revision\":{},\"text\":{}}}",
            json_string(path),
            optional(revision),
            json_string(text)
        ),
        Change::Replace {
            path,
            revision,
            passages,
        } => {
            let passages: Vec<String> = passages
                .iter()
                .map(|p| {
                    format!(
                        "{{\"new\":{},\"old\":{}}}",
                        json_string(&p.new),
                        json_string(&p.old)
                    )
                })
                .collect();
            format!(
                "{{\"kind\":\"replace\",\"passages\":[{}],\"path\":{},\"revision\":{}}}",
                passages.join(","),
                json_string(path),
                json_string(revision)
            )
        }
        Change::Delete {
            path,
            revision,
            successor,
        } => {
            let successor = successor
                .as_deref()
                .map(|s| format!(",\"successor\":{}", json_string(s)))
                .unwrap_or_default();
            format!(
                "{{\"kind\":\"delete\",\"path\":{},\"revision\":{}{successor}}}",
                json_string(path),
                json_string(revision)
            )
        }
        Change::Move { path, to, revision } => format!(
            "{{\"kind\":\"move\",\"path\":{},\"revision\":{},\"to\":{}}}",
            json_string(path),
            json_string(revision),
            json_string(to)
        ),
    }
}

/// The canonical JSON a request digests.
pub fn canonical_json(request: &ChangeRequest) -> String {
    let changes: Vec<String> = request.changes.iter().map(change_json).collect();
    let sources: Vec<String> = request.sources.iter().map(|s| json_string(s)).collect();
    format!(
        "{{\"changes\":[{}],\"observed\":{},\"reason\":{},\"sources\":[{}]}}",
        changes.join(","),
        optional(&request.observed),
        json_string(&request.reason),
        sources.join(",")
    )
}

/// The request's `input_digest`: SHA-256 hex of its canonical JSON.
pub fn input_digest(request: &ChangeRequest) -> String {
    Sha256::digest(canonical_json(request).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &str, text: &str) -> Change {
        Change::Put {
            path: path.into(),
            revision: None,
            text: text.into(),
        }
    }

    #[test]
    fn canonical_form() {
        let request = ChangeRequest {
            reason: "r".into(),
            sources: vec![],
            observed: None,
            changes: vec![
                put("Notes/a.md", "caf\u{e9}\t\"q\"\\\u{1}"),
                Change::Delete {
                    path: "Notes/b.md".into(),
                    revision: "0".repeat(64),
                    successor: None,
                },
            ],
        };
        let json = canonical_json(&request);
        assert!(json.starts_with(
            "{\"changes\":[{\"kind\":\"put\",\"path\":\"Notes/a.md\",\"revision\":null,\"text\":\"caf\u{e9}\\t\\\"q\\\"\\\\\\u0001\"}"
        ));
        assert!(!json.contains("successor"));
        assert!(json.ends_with("\"observed\":null,\"reason\":\"r\",\"sources\":[]}"));
        assert_eq!(input_digest(&request).len(), 64);
    }

    #[test]
    fn a_replacement_digests_its_passages_in_order() {
        let request = |passages: &[(&str, &str)]| ChangeRequest {
            reason: "r".into(),
            sources: vec![],
            observed: None,
            changes: vec![Change::Replace {
                path: "Notes/a.md".into(),
                revision: "0".repeat(64),
                passages: passages
                    .iter()
                    .map(|(old, new)| Passage {
                        old: (*old).into(),
                        new: (*new).into(),
                    })
                    .collect(),
            }],
        };
        let one = request(&[("223", "225"), ("red", "blue")]);
        assert!(canonical_json(&one).starts_with(
            "{\"changes\":[{\"kind\":\"replace\",\"passages\":[{\"new\":\"225\",\"old\":\"223\"},{\"new\":\"blue\",\"old\":\"red\"}],\"path\":\"Notes/a.md\",\"revision\":\"0000"
        ));
        let other = request(&[("red", "blue"), ("223", "225")]);
        assert_ne!(input_digest(&one), input_digest(&other));
    }

    #[test]
    fn order_of_changes_matters() {
        let a = ChangeRequest {
            reason: "r".into(),
            sources: vec![],
            observed: None,
            changes: vec![put("Notes/x.md", "x"), put("Notes/y.md", "y")],
        };
        let mut b = a.clone();
        b.changes.reverse();
        assert_ne!(input_digest(&a), input_digest(&b));
    }
}
