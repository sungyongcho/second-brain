//! Verified findings a scheduled audit could not fix.
//!
//! A refusal ends one attempt, not the finding: the note still says what the provider found
//! wrong. Core records each refused fix itself, from the request it judged, so nothing depends on
//! what a provider writes in its summary. A run keeps its own refused fixes; the open ones of all
//! runs stand in `<state_path>/audit/refused.json`, first in the next prompt and in Health, until
//! the wrong lines are gone from their notes or someone dismisses the finding with a reason.
//!
//! The file holds the lines a fix would have replaced as digests, never as text.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{AuditError, PinnedDirs, read_root_json, write_json_at};
use crate::turn::request::replace_passages;
use crate::turn::{Change, Refusal, WriteRequest};
use crate::vault::revision;

/// The most open findings kept; the oldest go first.
const MAX_OPEN: usize = 200;

/// One note a refused fix would have changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unfixed {
    pub path: String,
    /// The revision the fix was built on, `None` for a new note.
    pub revision: Option<String>,
    /// Digests of the lines the fix would have replaced or removed.
    pub lines: Vec<String>,
}

/// One finding a run verified and could not fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedFix {
    pub request_id: String,
    /// The run that met it last, and the UTC day of the first one that did.
    pub run_id: String,
    pub since: String,
    /// What was wrong, as the request said.
    pub finding: String,
    /// The maintenance rule the fix broke, or the refusal code.
    pub rule: String,
    pub reason: String,
    /// The paths the refusal blamed.
    pub paths: Vec<String>,
    pub notes: Vec<Unfixed>,
}

fn digest(line: &str) -> String {
    Sha256::digest(line.trim_end().as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn digests(text: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        *found.entry(digest(line)).or_insert(0) += 1;
    }
    found
}

impl RefusedFix {
    /// The record of a refused request. `current` gives the text a path holds now.
    pub(super) fn new(
        request: &WriteRequest,
        refusal: &Refusal,
        run_id: &str,
        day: &str,
        finding: String,
        current: &dyn Fn(&str) -> Option<String>,
    ) -> RefusedFix {
        let notes = request
            .changes
            .iter()
            .filter_map(|change| match change {
                Change::Put { path, .. } | Change::Replace { path, .. } => {
                    let old = current(path);
                    let text = match change {
                        Change::Put { text, .. } => text.clone(),
                        // Passages that do not stand there would have replaced nothing.
                        Change::Replace { passages, .. } => {
                            let old = old.clone().unwrap_or_default();
                            replace_passages(&old, passages).unwrap_or(old)
                        }
                        _ => String::new(),
                    };
                    let mut left = digests(old.as_deref().unwrap_or_default());
                    for (line, n) in digests(&text) {
                        if let Some(count) = left.get_mut(&line) {
                            *count = count.saturating_sub(n);
                        }
                    }
                    Some(Unfixed {
                        path: path.clone(),
                        revision: old.map(|t| revision(t.as_bytes())),
                        lines: left
                            .into_iter()
                            .filter(|(_, n)| *n > 0)
                            .map(|(line, _)| line)
                            .collect(),
                    })
                }
                Change::Move { .. } | Change::Delete { .. } => None,
            })
            .collect();
        // A rule names itself at the head of the detail; the judge's problems say more than its
        // detail does.
        let named = refusal
            .detail
            .split_once(": ")
            .filter(|(rule, _)| super::guard::RULES.contains(rule));
        let (rule, mut reason) = match named {
            Some((rule, reason)) => (rule.to_owned(), reason.to_owned()),
            None => (refusal.code.as_str().to_owned(), refusal.detail.clone()),
        };
        for problem in refusal.problems.iter().take(3) {
            reason.push_str(&format!("; {problem}"));
        }
        RefusedFix {
            request_id: request.request_id.clone(),
            run_id: run_id.to_owned(),
            since: day.to_owned(),
            finding,
            rule,
            reason,
            paths: refusal.paths.clone(),
            notes,
        }
    }

    /// Whether the finding goes on to the next run and to Health. A dated claim that could not be
    /// settled is there already, as a conflict or an open question of its own.
    fn carried(&self) -> bool {
        self.rule != "evidence"
    }

    /// Whether a note still says what the fix would have changed. A fix that only added text
    /// stands while its note is the one it was built on.
    pub(crate) fn stands(&self, current: &dyn Fn(&str) -> Option<String>) -> bool {
        self.notes.iter().any(|note| {
            let Some(text) = current(&note.path) else {
                return note.revision.is_none();
            };
            if note.lines.is_empty() {
                return note.revision.as_deref() == Some(revision(text.as_bytes()).as_str());
            }
            let now = digests(&text);
            note.lines.iter().any(|line| now.contains_key(line))
        })
    }

    /// Whether the finding still needs someone: it stands, and no proposal before the owner covers
    /// all of its notes.
    fn open(&self, pending: &BTreeSet<String>, current: &dyn Fn(&str) -> Option<String>) -> bool {
        self.stands(current) && !self.notes.iter().all(|note| pending.contains(&note.path))
    }

    /// Whether two records are attempts at one finding: they would replace a line in common, or
    /// add to the same notes.
    fn same_finding(&self, other: &RefusedFix) -> bool {
        let lines = |fix: &RefusedFix| -> BTreeSet<(String, String)> {
            fix.notes
                .iter()
                .flat_map(|n| {
                    let all = if n.lines.is_empty() {
                        vec![String::new()]
                    } else {
                        n.lines.clone()
                    };
                    all.into_iter().map(|line| (n.path.clone(), line))
                })
                .collect()
        };
        !lines(self).is_disjoint(&lines(other))
    }

    /// Every note the fix would have changed.
    pub fn note_paths(&self) -> Vec<String> {
        self.notes.iter().map(|n| n.path.clone()).collect()
    }
}

/// The open findings of every run, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenFindings {
    pub open: Vec<RefusedFix>,
}

const FILE: &str = "refused.json";

/// Loads `<state_path>/audit/refused.json`; a missing file holds none.
pub fn load_open(state_path: &Path) -> Result<Vec<RefusedFix>, AuditError> {
    Ok(read_root_json::<OpenFindings>(state_path, FILE)?.open)
}

pub(super) fn save_open(dirs: &PinnedDirs, open: &[RefusedFix]) -> Result<(), AuditError> {
    use std::os::fd::AsRawFd;
    let skip = open.len().saturating_sub(MAX_OPEN);
    write_json_at(
        dirs.audit.as_raw_fd(),
        FILE,
        &OpenFindings {
            open: open[skip..].to_vec(),
        },
        &dirs.root.join(FILE),
    )
}

/// The refused fixes one run reports: the last attempt at each finding that still stands and does
/// not wait before the owner.
pub(super) fn of_run(
    refused: &[RefusedFix],
    pending: &BTreeSet<String>,
    current: &dyn Fn(&str) -> Option<String>,
) -> Vec<RefusedFix> {
    let mut kept: Vec<RefusedFix> = Vec::new();
    for fix in refused.iter().filter(|fix| fix.open(pending, current)) {
        kept.retain(|prior| !prior.same_finding(fix));
        kept.push(fix.clone());
    }
    kept
}

/// The findings left open after a run: the earlier ones that still stand and were not settled,
/// then this run's. A second attempt at one finding replaces the first and keeps its day; one
/// whose notes wait before the owner is in the proposal now.
pub(super) fn merge(
    earlier: Vec<RefusedFix>,
    refused: &[RefusedFix],
    settled: &BTreeSet<String>,
    pending: &BTreeSet<String>,
    current: &dyn Fn(&str) -> Option<String>,
) -> Vec<RefusedFix> {
    let mut kept: Vec<RefusedFix> = earlier
        .into_iter()
        .filter(|fix| !settled.contains(&fix.request_id) && fix.open(pending, current))
        .collect();
    let carried = |fix: &&RefusedFix| fix.carried() && fix.open(pending, current);
    for fix in refused.iter().filter(carried) {
        let mut fix = fix.clone();
        kept.retain(|prior| {
            let same = prior.same_finding(&fix);
            if same && prior.since < fix.since {
                fix.since.clone_from(&prior.since);
            }
            !same
        });
        kept.push(fix);
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::RefusalCode;

    fn request(id: &str, path: &str, text: &str) -> WriteRequest {
        WriteRequest {
            request_id: id.into(),
            reason: "The count is 225".into(),
            observed: None,
            sources: Vec::new(),
            changes: vec![Change::Put {
                path: path.into(),
                revision: None,
                text: text.into(),
            }],
        }
    }

    fn fix(id: &str, day: &str, old: &str, new: &str) -> RefusedFix {
        let refusal =
            Refusal::new(RefusalCode::Judged, "growth: too much").paths(["Notes/a.md".to_owned()]);
        RefusedFix::new(
            &request(id, "Notes/a.md", new),
            &refusal,
            "run",
            day,
            "The count is 225".into(),
            &|_| Some(old.to_owned()),
        )
    }

    /// A finding is open while a line it would replace stands, however the rest of the note
    /// changes, and ends when the line is corrected or the note is gone.
    #[test]
    fn a_finding_stands_with_the_lines_it_would_replace() {
        let old = "# A\n\nIt has 223 items.\n\nOther text.\n";
        let found = fix(
            "one",
            "2026-01-02",
            old,
            "# A\n\nIt has 225 items.\n\nOther text.\n",
        );
        assert_eq!((&*found.rule, &*found.reason), ("growth", "too much"));
        assert_eq!(found.notes[0].lines.len(), 1);
        assert!(!serde_json::to_string(&found).unwrap().contains("223"));
        let stands = |text: Option<&str>| found.stands(&|_| text.map(str::to_owned));
        assert!(stands(Some(old)));
        assert!(stands(Some("# A\n\nIt has 223 items.\n\nRewritten.\n")));
        assert!(!stands(Some("# A\n\nIt has 225 items.\n\nOther text.\n")));
        assert!(!stands(None));
        // Text that was only to be added: the finding lasts as long as the note does not move.
        let added = fix("two", "2026-01-02", "# A\n", "# A\n\nMissing.\n");
        assert!(added.notes[0].lines.is_empty());
        assert!(added.stands(&|_| Some("# A\n".into())));
        assert!(!added.stands(&|_| Some("# A\n\nEdited.\n".into())));
    }

    #[test]
    fn a_second_attempt_replaces_the_first_and_keeps_its_day() {
        let old = "# A\n\nIt has 223 items.\n\nIt is blue.\n";
        let count = fix(
            "one",
            "2026-01-02",
            old,
            "# A\n\nIt has 225 items.\n\nIt is blue.\n",
        );
        let color = fix(
            "two",
            "2026-01-02",
            old,
            "# A\n\nIt has 223 items.\n\nIt is red.\n",
        );
        let again = fix(
            "three",
            "2026-01-03",
            old,
            "# A\n\nThere are 225.\n\nIt is blue.\n",
        );
        let none = BTreeSet::new();
        let current = |_: &str| Some(old.to_owned());
        let open = merge(vec![count, color], &[again], &none, &none, &current);
        let shown: Vec<_> = open.iter().map(|f| (&*f.request_id, &*f.since)).collect();
        assert_eq!(shown, [("two", "2026-01-02"), ("three", "2026-01-02")]);
        // Settled by the provider, waiting before the owner, or corrected: closed.
        let settled = BTreeSet::from(["two".to_owned()]);
        let left = merge(open.clone(), &[], &settled, &none, &current);
        assert_eq!(left.len(), 1);
        let pending = BTreeSet::from(["Notes/a.md".to_owned()]);
        assert!(merge(open.clone(), &[], &none, &pending, &current).is_empty());
        let fixed = |_: &str| Some("# A\n\nThere are 225.\n\nIt is red.\n".to_owned());
        assert!(merge(open, &[], &none, &none, &fixed).is_empty());
    }
}
