//! Verified findings a scheduled audit could not fix.
//!
//! A refusal ends one attempt, not the finding: the note still says what the provider found
//! wrong. Core records each refused fix itself, from the request it judged, so nothing depends on
//! what a provider writes in its summary. A run keeps its own refused fixes; the open ones of all
//! runs stand in `<state_path>/audit/refused.json`, first in the next prompt and in Health. One
//! leaves the file when the lines its fix would have replaced are gone from their notes, when an
//! applied fix of a run replaced one of them, or when someone dismisses it with a reason. While a
//! proposal on its notes waits for the owner, no run can fix them: the next prompts leave it out
//! and the file keeps it.
//!
//! The file holds the lines of a fix as digests, never as text.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{AuditError, PinnedDirs, read_root_json, write_json_at};
use crate::proposals::DiffManifest;
use crate::turn::request::replace_passages;
use crate::turn::{Change, Refusal, WriteRequest};
use crate::vault::revision;

/// The most open findings kept; the oldest go first.
const MAX_OPEN: usize = 200;

/// What a change set does to one note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unfixed {
    pub path: String,
    /// The revision of the note when the fix was refused, `None` when there was no such note.
    pub revision: Option<String>,
    /// Digests of the lines the fix would have replaced or removed.
    pub lines: Vec<String>,
    /// Digests of the lines it would have put in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
}

/// The text of a note as it stands, or as it was at a revision.
pub(super) type TextOf<'a> = &'a dyn Fn(&str, Option<&str>) -> Option<String>;

impl Unfixed {
    fn between(path: &str, revision: Option<String>, old: &str, new: &str) -> Unfixed {
        let (old, new) = (digests(old), digests(new));
        let more = |a: &BTreeMap<String, usize>, b: &BTreeMap<String, usize>| {
            a.iter()
                .filter(|(line, n)| **n > b.get(*line).copied().unwrap_or(0))
                .map(|(line, _)| line.clone())
                .collect()
        };
        Unfixed {
            path: path.to_owned(),
            revision,
            lines: more(&old, &new),
            added: more(&new, &old),
        }
    }

    /// What a request does to each note it names. Its lines are told from the text it was built
    /// on: what others wrote meanwhile is no part of it.
    pub(super) fn of_request(request: &WriteRequest, text_of: TextOf<'_>) -> Vec<Unfixed> {
        request
            .changes
            .iter()
            .map(|change| {
                let path = change.path();
                let held = text_of(path, None).map(|text| revision(text.as_bytes()));
                let read = change
                    .revision()
                    .and_then(|at| text_of(path, Some(at)))
                    .unwrap_or_default();
                let new = match change {
                    Change::Put { text, .. } => text.clone(),
                    // Passages that do not stand there would have replaced nothing.
                    Change::Replace { passages, .. } => {
                        replace_passages(&read, passages).unwrap_or_else(|_| read.clone())
                    }
                    Change::Move { .. } | Change::Delete { .. } => read.clone(),
                };
                Unfixed::between(path, held, &read, &new)
            })
            .collect()
    }

    /// What a proposal does to each note it writes.
    pub(super) fn of_proposal(manifest: &DiffManifest) -> Vec<Unfixed> {
        manifest
            .changes
            .iter()
            .filter_map(|change| {
                Some(Unfixed::between(
                    &change.path,
                    change.before_revision.clone(),
                    change.before_text.as_deref().unwrap_or_default(),
                    change.after_text.as_deref()?,
                ))
            })
            .collect()
    }

    /// Whether two changes of a note are about the same thing: they replace a line in common, or
    /// this one replaces none and they put in a line in common.
    fn meets(&self, other: &Unfixed) -> bool {
        let common = |a: &[String], b: &[String]| a.iter().any(|line| b.contains(line));
        self.path == other.path
            && (common(&self.lines, &other.lines)
                || (self.lines.is_empty() && common(&self.added, &other.added)))
    }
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
    /// The record of a refused request.
    pub(super) fn new(
        request: &WriteRequest,
        refusal: &Refusal,
        run_id: &str,
        day: &str,
        finding: String,
        text_of: TextOf<'_>,
    ) -> RefusedFix {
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
            notes: Unfixed::of_request(request, text_of),
        }
    }

    /// Whether the finding goes on to the next run and to Health. A dated claim that could not be
    /// settled is there already, as a conflict or an open question of its own.
    fn carried(&self) -> bool {
        self.rule != "evidence"
    }

    /// Whether a note still says what the fix would have changed. A fix that replaced no line, as
    /// one that only added text or moved the note, stands while the note is as it was then.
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

    /// Whether no run can fix it now: a proposal on each of its notes waits for the owner.
    pub(super) fn waits(&self, pending: &BTreeSet<String>) -> bool {
        !self.notes.is_empty() && self.notes.iter().all(|note| pending.contains(&note.path))
    }

    /// Whether one of `edits` took the finding up: it changes a line this fix would have changed,
    /// whatever else the fix held that was right before.
    fn answered_by(&self, edits: &[Unfixed]) -> bool {
        self.notes
            .iter()
            .any(|note| edits.iter().any(|edit| note.meets(edit)))
    }

    /// Whether two records are attempts at one finding.
    fn same_finding(&self, other: &RefusedFix) -> bool {
        let shared = self
            .notes
            .iter()
            .any(|note| other.notes.iter().any(|n| n.path == note.path));
        self.answered_by(&other.notes) || (shared && self.finding == other.finding)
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

/// The refused fixes one run reports: the last attempt at each finding that still stands and that
/// none of `edits`, the changes the run made or proposed, took up.
pub(super) fn of_run(
    refused: &[RefusedFix],
    edits: &[Unfixed],
    current: &dyn Fn(&str) -> Option<String>,
) -> Vec<RefusedFix> {
    let mut kept: Vec<RefusedFix> = Vec::new();
    for fix in refused {
        if fix.stands(current) && !fix.answered_by(edits) {
            kept.retain(|prior| !prior.same_finding(fix));
            kept.push(fix.clone());
        }
    }
    kept
}

/// The findings left open after a run: the earlier ones that still stand and that the provider
/// did not settle, then this run's, without those a change the run `applied` took up. A second
/// attempt at one finding replaces the first and keeps its day.
pub(super) fn merge(
    earlier: Vec<RefusedFix>,
    refused: &[RefusedFix],
    settled: &BTreeSet<String>,
    applied: &[Unfixed],
    current: &dyn Fn(&str) -> Option<String>,
) -> Vec<RefusedFix> {
    let open = |fix: &RefusedFix| fix.stands(current) && !fix.answered_by(applied);
    let mut kept: Vec<RefusedFix> = earlier
        .into_iter()
        .filter(|fix| !settled.contains(&fix.request_id) && open(fix))
        .collect();
    for fix in refused.iter().filter(|fix| fix.carried() && open(fix)) {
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
                revision: Some("read".into()),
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
            format!("Finding {id}"),
            &|_, _| Some(old.to_owned()),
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
        let open = merge(vec![count, color], &[again], &none, &[], &current);
        let shown: Vec<_> = open.iter().map(|f| (&*f.request_id, &*f.since)).collect();
        assert_eq!(shown, [("two", "2026-01-02"), ("three", "2026-01-02")]);
        // Settled by the provider, or corrected: closed.
        let settled = BTreeSet::from(["two".to_owned()]);
        let left = merge(open.clone(), &[], &settled, &[], &current);
        assert_eq!(left.len(), 1);
        let fixed = |_: &str| Some("# A\n\nThere are 225.\n\nIt is red.\n".to_owned());
        assert!(merge(open, &[], &none, &[], &fixed).is_empty());
    }

    /// A proposal on the note hides a finding from the next prompt and closes nothing.
    #[test]
    fn a_waiting_proposal_ends_no_finding() {
        let old = "# A\n\nIt has 223 items.\n";
        let mut found = fix("one", "2026-01-02", old, "# A\n\nIt has 225 items.\n");
        let pending = BTreeSet::from(["Notes/a.md".to_owned()]);
        assert!(found.waits(&pending) && !found.waits(&BTreeSet::new()));
        found
            .notes
            .push(Unfixed::between("Notes/b.md", None, "", "x"));
        assert!(!found.waits(&pending), "its other note is free");
        let kept = merge(vec![found], &[], &BTreeSet::new(), &[], &|_| {
            Some(old.to_owned())
        });
        assert_eq!(kept.len(), 1);
    }

    /// A refused fix can hold right lines beside the wrong one. It is over once a fix replaces the
    /// wrong one, in this run or for a finding of an earlier one.
    #[test]
    fn an_applied_fix_ends_the_finding_it_corrects() {
        let old = "# A\n\nIt has 223 items.\n\nIt is blue.\n";
        let new = "# A\n\nIt has 225 items.\n\nIt is blue.\n";
        let wide = fix("wide", "2026-01-02", old, "# A\n\nThere are 225.\n");
        assert_eq!(wide.notes[0].lines.len(), 2);
        let now = |_: &str| Some(new.to_owned());
        assert!(wide.stands(&now), "the right line is still there");
        let applied = Unfixed::of_request(&request("narrow", "Notes/a.md", new), &|_, _| {
            Some(old.to_owned())
        });
        assert!(of_run(std::slice::from_ref(&wide), &applied, &now).is_empty());
        let none = BTreeSet::new();
        assert!(merge(vec![wide.clone()], &[], &none, &applied, &now).is_empty());
        assert!(
            merge(
                Vec::new(),
                std::slice::from_ref(&wide),
                &none,
                &applied,
                &now
            )
            .is_empty()
        );
        // A fix of another line of the note ends nothing.
        let other = Unfixed::between("Notes/a.md", None, "It is green.", "It is red.");
        assert_eq!(of_run(&[wide], &[other], &now).len(), 1);
    }

    /// A fix refused as stale is told from the text it was built on, not from what others wrote.
    #[test]
    fn a_stale_fix_holds_none_of_the_lines_written_meanwhile() {
        let read = "# A\n\nIt has 223 items.\n";
        let now = "# A\n\nIt has 223 items.\n\nAdded by another session.\n";
        let refusal = Refusal::new(RefusalCode::Stale, "moved");
        let new = "# A\n\nIt has 225 items.\n";
        let found = RefusedFix::new(
            &request("one", "Notes/a.md", new),
            &refusal,
            "run",
            "2026-01-02",
            "The count is 225".into(),
            &|_, at| Some(if at.is_some() { read } else { now }.to_owned()),
        );
        assert_eq!(found.notes[0].lines, [digest("It has 223 items.")]);
        let fixed = now.replace("223", "225");
        assert!(!found.stands(&|_| Some(fixed.clone())));
    }

    /// A refused move or deletion has no lines and is on record all the same, and two fixes that
    /// each add something else to a note are two findings.
    #[test]
    fn fixes_without_a_replaced_line_stay_apart() {
        let old = "# A\n\nIt has 223 items.\n";
        let mut away = request("away", "Notes/a.md", "");
        away.changes = vec![Change::Delete {
            path: "Notes/a.md".into(),
            revision: "read".into(),
            successor: None,
        }];
        let refusal = Refusal::new(RefusalCode::Judged, "an inbound link");
        let gone = RefusedFix::new(
            &away,
            &refusal,
            "run",
            "2026-01-02",
            "Gone".into(),
            &|_, _| Some(old.to_owned()),
        );
        assert_eq!(gone.note_paths(), ["Notes/a.md"]);
        let add = |id: &str, line: &str| fix(id, "2026-01-02", old, &format!("{old}\n{line}\n"));
        let (one, two) = (add("one", "It is blue."), add("two", "It is large."));
        let again = add("again", "It is blue.");
        let current = |_: &str| Some(old.to_owned());
        let left = merge(
            Vec::new(),
            &[gone, one, two, again],
            &BTreeSet::new(),
            &[],
            &current,
        );
        let ids: Vec<_> = left.iter().map(|f| &*f.request_id).collect();
        assert_eq!(ids, ["away", "two", "again"]);
        let edited = |_: &str| Some(format!("{old}\nEdited.\n"));
        assert!(merge(left, &[], &BTreeSet::new(), &[], &edited).is_empty());
    }
}
