//! Recorded or not: where a checkout stands against the acknowledgements of its repository.
//!
//! - **Unrecorded commits** are the commits reachable from `HEAD` and from no acknowledged
//!   commit: `git rev-list <HEAD> --not <every acknowledged commit>`. None means `HEAD` is an
//!   acknowledged commit or an ancestor of one. Every acknowledgement counts, not only the
//!   newest, so that two branches or two work trees never make each other unrecorded; an
//!   acknowledged commit the repository no longer holds is ignored (`--ignore-missing`).
//! - **Unrecorded edits** ([`edits_unrecorded`]): the digest of the uncommitted tracked
//!   changes is known and not `clean`, and either commits are unrecorded or no acknowledgement
//!   of exactly `HEAD` carries that digest. A clean tree is never edited, and an unknown digest
//!   on either side never makes work unrecorded by itself.
//! - A checkout is **recorded** when it has neither. A repository nothing acknowledges is
//!   unrecorded from its first commit: an acknowledgement is an act on record, never something
//!   a check supplies by itself.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use serde::Serialize;

use super::STATE_READ;
use super::author::{Authors, WALKED};
use super::marks::Mark;
use super::probe::{self, CheckoutState, GitEnv, ProbeError};
use super::trailer::Digest;

/// How many unrecorded commits and edited files an answer names.
pub const NAMED: usize = 10;

/// One unrecorded commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitLine {
    pub commit: String,
    pub subject: String,
}

/// Where a checkout stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Standing {
    /// The commit `HEAD` names; `None` when the repository has no commit yet.
    pub head: Option<String>,
    /// The digest of the uncommitted tracked changes.
    pub digest: Digest,
    /// The newest acknowledgement of the repository.
    pub mark: Option<Mark>,
    /// How many commits are unrecorded.
    pub unrecorded_commits: usize,
    /// The newest of them, at most [`NAMED`].
    pub first_commits: Vec<CommitLine>,
    /// How many tracked files differ from `HEAD`.
    pub edited_files: usize,
    /// The first of them, at most [`NAMED`].
    pub first_files: Vec<String>,
    /// Whether those edits are unrecorded.
    pub edits_unrecorded: bool,
    pub recorded: bool,
}

/// Whether the uncommitted tracked changes of a checkout are unrecorded: `digest` is the
/// checkout's, `unrecorded_commits` how many commits are, and `at_head` the digests of the
/// acknowledgements of exactly `HEAD`.
pub fn edits_unrecorded(digest: &Digest, unrecorded_commits: usize, at_head: &[&Digest]) -> bool {
    match digest {
        Digest::Clean | Digest::Unknown => false,
        Digest::Changed(_) => {
            unrecorded_commits > 0
                || !at_head
                    .iter()
                    .any(|acknowledged| *acknowledged == digest || !acknowledged.is_known())
        }
    }
}

/// The commits of a `git log -z --format='%H %s'`.
pub(super) fn commit_lines(out: &[u8]) -> Vec<CommitLine> {
    String::from_utf8_lossy(out)
        .split('\0')
        .filter_map(|record| {
            let record = record.trim_start_matches('\n');
            let (commit, subject) = record.split_once(' ').unwrap_or((record, ""));
            (!commit.is_empty()).then(|| CommitLine {
                commit: commit.to_owned(),
                subject: subject.to_owned(),
            })
        })
        .collect()
}

/// The commits reachable from `tip` and from none of `acknowledged` and `also`: how many, and
/// the newest [`NAMED`]. A commit that replaced an acknowledged one, by the notes of `authors`,
/// is none of them.
pub fn unrecorded(
    env: &GitEnv,
    checkout: &Path,
    tip: &str,
    acknowledged: &BTreeSet<String>,
    also: &[String],
    authors: &Authors,
    deadline: Instant,
) -> Result<(usize, Vec<CommitLine>), ProbeError> {
    let mut input = format!("{tip}\n");
    for commit in acknowledged.iter().chain(also) {
        input.push_str(&format!("^{commit}\n"));
    }
    // Past [`WALKED`] commits the count holds a rewritten one too.
    let rewritten = authors.rewrites();
    let limit = if rewritten { WALKED } else { NAMED + 1 }.to_string();
    let out = probe::git(
        env,
        checkout,
        &[
            "log",
            "--ignore-missing",
            "--stdin",
            "-z",
            "-n",
            &limit,
            "--format=%H %s",
        ],
        Some(input.as_bytes()),
        deadline,
    )?;
    let mut lines = commit_lines(&out);
    if rewritten {
        let ids: Vec<String> = lines.iter().map(|line| line.commit.clone()).collect();
        let settled = authors.settled(env, checkout, &ids, acknowledged, deadline)?;
        lines.retain(|line| !settled.contains(&line.commit));
    }
    let listed = lines.len();
    lines.truncate(NAMED);
    if listed <= NAMED || (rewritten && listed < WALKED) {
        return Ok((listed, lines));
    }
    let out = probe::git(
        env,
        checkout,
        &["rev-list", "--count", "--ignore-missing", "--stdin"],
        Some(input.as_bytes()),
        deadline,
    )?;
    let text = String::from_utf8_lossy(&out);
    let count = text
        .trim()
        .parse::<usize>()
        .map_err(|_| ProbeError::Invalid(format!("unexpected commit count {:?}", text.trim())))?;
    Ok((count, lines))
}

/// Where a state stands against the acknowledgements of its repository, given its unrecorded
/// commits.
pub fn judge(
    state: &CheckoutState,
    marks: &[Mark],
    unrecorded_commits: usize,
    first_commits: Vec<CommitLine>,
) -> Standing {
    let at_head: Vec<&Digest> = marks
        .iter()
        .filter(|m| Some(&m.commit) == state.head.as_ref())
        .map(|m| &m.digest)
        .collect();
    let edits = edits_unrecorded(&state.digest, unrecorded_commits, &at_head);
    Standing {
        head: state.head.clone(),
        digest: state.digest.clone(),
        mark: marks.last().cloned(),
        unrecorded_commits,
        first_commits,
        edited_files: state.edited.len(),
        first_files: state.edited.iter().take(NAMED).cloned().collect(),
        edits_unrecorded: edits,
        recorded: unrecorded_commits == 0 && !edits,
    }
}

/// Reads the checkout at `checkout` and judges it against `marks`, the acknowledgements of
/// its repository in history order. A repository without a commit has nothing to record.
pub fn assess(
    env: &GitEnv,
    checkout: &Path,
    marks: &[Mark],
    authors: &Authors,
    deadline: Instant,
) -> Result<Standing, ProbeError> {
    let state = probe::read_state(env, checkout, deadline.min(Instant::now() + STATE_READ))?;
    let (count, first) = if let Some(head) = &state.head
        && !marks.iter().rev().any(|m| &m.commit == head)
    {
        let acknowledged = marks.iter().map(|m| m.commit.clone()).collect();
        unrecorded(env, checkout, head, &acknowledged, &[], authors, deadline)?
    } else {
        (0, Vec::new())
    };
    Ok(judge(&state, marks, count, first))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::marks::Kind;

    fn changed(seed: &str) -> Digest {
        Digest::Changed(seed.repeat(64))
    }

    #[test]
    fn a_clean_or_unread_tree_is_never_edited() {
        for digest in [Digest::Clean, Digest::Unknown] {
            assert!(!edits_unrecorded(&digest, 0, &[]));
            assert!(!edits_unrecorded(&digest, 3, &[]));
            assert!(!edits_unrecorded(&digest, 0, &[&changed("a")]));
        }
    }

    #[test]
    fn edits_are_recorded_only_by_an_acknowledgement_of_head_with_their_digest() {
        let mine = changed("a");
        // The acknowledgement of HEAD carries this digest.
        assert!(!edits_unrecorded(&mine, 0, &[&mine]));
        assert!(!edits_unrecorded(&mine, 0, &[&Digest::Clean, &mine]));
        // It carries another one, or none stands at HEAD.
        assert!(edits_unrecorded(&mine, 0, &[&changed("b")]));
        assert!(edits_unrecorded(&mine, 0, &[&Digest::Clean]));
        assert!(edits_unrecorded(&mine, 0, &[]));
        // An acknowledgement whose digest was not read never makes edits unrecorded.
        assert!(!edits_unrecorded(&mine, 0, &[&Digest::Unknown]));
        // Edits on top of unrecorded commits are unrecorded, whatever was acknowledged.
        assert!(edits_unrecorded(&mine, 1, &[&mine]));
        assert!(edits_unrecorded(&mine, 1, &[&Digest::Unknown]));
    }

    fn mark(commit: &str, digest: Digest) -> Mark {
        Mark {
            repository: "/srv/src/app".into(),
            commit: commit.into(),
            digest,
            vault_commit: "v".into(),
            kind: Kind::Record,
            subject: "Record".into(),
            at: 0,
        }
    }

    fn state(head: Option<&str>, digest: Digest, edited: &[&str]) -> CheckoutState {
        CheckoutState {
            head: head.map(str::to_owned),
            digest,
            edited: edited.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    #[test]
    fn a_checkout_is_recorded_without_unrecorded_commits_and_edits() {
        let marks = [mark("c1", Digest::Clean), mark("c2", changed("a"))];
        // HEAD is acknowledged and clean.
        let s = judge(&state(Some("c1"), Digest::Clean, &[]), &marks, 0, vec![]);
        assert!(s.recorded && !s.edits_unrecorded);
        assert_eq!(s.mark.as_ref().map(|m| m.commit.as_str()), Some("c2"));
        // HEAD is acknowledged with these edits.
        let s = judge(
            &state(Some("c2"), changed("a"), &["src/a.rs"]),
            &marks,
            0,
            vec![],
        );
        assert!(s.recorded);
        assert_eq!((s.edited_files, s.first_files.len()), (1, 1));
        // The same commit with other edits.
        let s = judge(
            &state(Some("c2"), changed("b"), &["src/a.rs"]),
            &marks,
            0,
            vec![],
        );
        assert!(!s.recorded && s.edits_unrecorded);
        // An ancestor of an acknowledged commit, edited: nothing acknowledges that state.
        let s = judge(
            &state(Some("c0"), changed("a"), &["src/a.rs"]),
            &marks,
            0,
            vec![],
        );
        assert!(!s.recorded && s.edits_unrecorded);
        // Commits past every acknowledgement.
        let line = CommitLine {
            commit: "c3".into(),
            subject: "Add the parser".into(),
        };
        let s = judge(
            &state(Some("c3"), Digest::Clean, &[]),
            &marks,
            1,
            vec![line],
        );
        assert!(!s.recorded && !s.edits_unrecorded);
        // Nothing acknowledges the repository: its commits are unrecorded.
        let s = judge(&state(Some("c1"), Digest::Clean, &[]), &[], 4, vec![]);
        assert!(!s.recorded);
        assert_eq!(s.mark, None);
        // No commit yet: nothing to record.
        let s = judge(&state(None, Digest::Clean, &[]), &[], 0, vec![]);
        assert!(s.recorded);
    }
}
