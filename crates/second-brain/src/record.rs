//! `second-brain record {status, skip}`, and the reading both gates share.
//!
//! `record status` reads as a gate reads: the hubs from a read-only `search.sqlite`, the
//! acknowledgements from a read-only `state.sqlite` or, where that cache lags, from the Vault's
//! history, then bounded Git calls in the checkout. It takes no lock and writes nothing, so it
//! shows what a gate sees. `record skip` is a write turn ([`sb_core::turn::Core::record_skip`]).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sb_core::config::Config;
use sb_core::proposals::escape_controls;
use sb_core::record::marks::{Mark, READ_BUSY, Reader};
use sb_core::record::registry::{self, Claim, Located};
use sb_core::record::standing::{self, CommitLine, Standing};
use sb_core::record::{self, Authors, Caller, Kind};
use sb_core::storage::{self, Db};
use sb_core::turn::{Core, Skip, SkipOutcome};
use sb_core::view::{fs_git_dirs, stored_vault_id};
use serde_json::{Value as Json, json};

use crate::tools::{Ctx, Failure, Output};

/// How long `record status` may take for one repository.
const STATUS_BUDGET: Duration = Duration::from_secs(15);

/// How many reasons `record status` lists for a repository.
const REASONS: usize = 5;

/// How many characters of a commit id a message shows.
const SHORT: usize = 12;

/// The index, read-only and without a lock; an error when it was never built.
pub fn open_search(config: &Config) -> Result<rusqlite::Connection, Failure> {
    let not_built = || {
        Failure::new(
            "index_not_ready",
            "the index of this Vault has not been built; run `second-brain index`",
        )
    };
    let (_, common) = fs_git_dirs(&config.vault_path).ok_or_else(|| {
        Failure::new(
            "vault",
            format!("{} is not a Git work tree", config.vault_path.display()),
        )
    })?;
    let id = stored_vault_id(&common).ok_or_else(not_built)?;
    if !config.state_path.join(Db::Search.file_name()).is_file() {
        return Err(not_built());
    }
    let search = storage::open_read_only_within(&config.state_path, Db::Search, &id, READ_BUSY)
        .map_err(|e| Failure::new(e.code(), e))?;
    let indexed = sb_core::index::meta(&search, "indexed_commit")
        .map_err(|e| Failure::new("storage", e))?
        .unwrap_or_default();
    if indexed.is_empty() {
        return Err(not_built());
    }
    Ok(search)
}

/// Every claim of the Vault's hubs, from the index, without a lock.
pub fn claims(config: &Config) -> Result<Vec<Claim>, Failure> {
    registry::claims_of_index(&open_search(config)?).map_err(|e| Failure::new("storage", e))
}

/// The checkout `dir` lies in, when a hub claims its repository.
pub fn locate(config: &Config, claims: &[Claim], dir: &Path) -> Option<Located> {
    registry::locate(claims, dir, &config.vault_path)
}

/// Where a located checkout stands, and the latest reasons given for its repository.
pub fn assess(
    config: &Config,
    located: &Located,
    deadline: Instant,
) -> Result<(Standing, Vec<Mark>), Failure> {
    let reader = Reader::open(&[], &config.vault_path, &config.state_path, deadline)
        .map_err(|e| Failure::new("record_unread", e))?;
    let known = reader
        .of(&located.claim.repository)
        .map_err(|e| Failure::new("record_unread", e))?;
    let authors = Authors::load(&config.state_path, &located.checkout);
    let stands = standing::assess(&[], &located.checkout, &known, &authors, deadline)
        .map_err(|e| Failure::new("repository_unread", e))?;
    let reasons = known
        .into_iter()
        .rev()
        .filter(|m| m.kind == Kind::Reason)
        .take(REASONS)
        .collect();
    Ok((stands, reasons))
}

/// The commits a session is asked for at the end of its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// Whether the commit hooks note who made each commit here: the commits are then the
    /// session's own, in every work tree of the repository. Without them they are the unrecorded
    /// ones of the checkout, whoever made them.
    pub own: bool,
    pub count: usize,
    /// The newest: all of the session's own, or at most [`standing::NAMED`] of a checkout's.
    pub lines: Vec<CommitLine>,
    /// The commits to remember as asked for: the session's own, or the `HEAD` of a checkout.
    pub commits: Vec<String>,
}

impl Asked {
    /// The newest commits a message or `record status` names.
    fn first(&self) -> &[CommitLine] {
        &self.lines[..self.lines.len().min(standing::NAMED)]
    }

    /// Without the commits of its own that the session was asked for before. A checkout is asked
    /// about as a whole.
    pub fn only(mut self, new: &[String]) -> Asked {
        self.commits.retain(|commit| new.contains(commit));
        if self.own {
            self.lines.retain(|line| new.contains(&line.commit));
            self.count = self.lines.len();
        }
        self
    }
}

/// What `caller` owes a record or a reason for in the repository of a located checkout.
pub fn asked(
    config: &Config,
    located: &Located,
    caller: &Caller,
    deadline: Instant,
) -> Result<Asked, Failure> {
    let reader = Reader::open(&[], &config.vault_path, &config.state_path, deadline)
        .map_err(|e| Failure::new("record_unread", e))?;
    let known = reader
        .of(&located.claim.repository)
        .map_err(|e| Failure::new("record_unread", e))?;
    let unread = |e| Failure::new("repository_unread", e);
    let authors = Authors::load(&config.state_path, &located.checkout);
    if authors.known() {
        let owed = authors
            .owed(&[], &located.checkout, &known, caller, deadline)
            .map_err(unread)?;
        return Ok(Asked {
            own: true,
            count: owed.len(),
            commits: owed.iter().map(|line| line.commit.clone()).collect(),
            lines: owed,
        });
    }
    let stands =
        standing::assess(&[], &located.checkout, &known, &authors, deadline).map_err(unread)?;
    Ok(Asked {
        own: false,
        count: stands.unrecorded_commits,
        commits: stands
            .head
            .filter(|_| stands.unrecorded_commits > 0)
            .into_iter()
            .collect(),
        lines: stands.first_commits,
    })
}

fn mark_json(mark: &Mark) -> Json {
    json!({
        "commit": mark.commit,
        "digest": mark.digest,
        "when": record::utc(mark.at),
        "by": mark.kind.as_str(),
        "subject": mark.subject,
        "vault_commit": mark.vault_commit,
    })
}

/// One repository's answer of `record status`.
fn standing_json(located: &Located, stands: &Standing, reasons: &[Mark]) -> Json {
    json!({
        "owner": located.claim.owner,
        "repository": located.claim.repository,
        "checkout": located.checkout,
        "recorded": stands.recorded,
        "mark": stands.mark.as_ref().map(mark_json),
        "head": stands.head,
        "unrecorded_commits": {
            "count": stands.unrecorded_commits,
            "first": stands.first_commits,
        },
        "edited": stands.edited_files > 0,
        "edited_files": {
            "count": stands.edited_files,
            "first": stands.first_files,
            "unrecorded": stands.edits_unrecorded,
        },
        "reasons": reasons.iter().map(|m| json!({
            "when": record::utc(m.at),
            "reason": m.subject,
            "commit": m.commit,
            "vault_commit": m.vault_commit,
        })).collect::<Vec<_>>(),
    })
}

/// The refusal of a directory that lies in no registered repository.
pub fn not_registered(dir: &Path) -> Output {
    Output::Refused(json!({
        "status": "refused",
        "code": "not_registered",
        "detail": format!(
            "{} lies in no repository that an active or planned hub lists",
            dir.display()
        ),
        "next_step": "Run the command inside a registered repository or name one with --repo; \
                      `second-brain project list` shows them, and `second-brain project add \
                      <slug> --repo <path>` registers one.",
    }))
}

/// The directory a command is about: `--repo`, taken from the working directory when it is
/// relative, else the working directory.
pub fn target(repo: Option<&Path>) -> Result<PathBuf, Failure> {
    match repo {
        Some(path) if path.is_absolute() => Ok(path.to_owned()),
        Some(path) => Ok(std::env::current_dir()
            .map_err(|e| Failure::new("io", e))?
            .join(path)),
        None => std::env::current_dir().map_err(|e| Failure::new("io", e)),
    }
}

/// `record status [--repo <path> | --all]`.
pub fn status(
    config: &Config,
    repo: Option<&Path>,
    all: bool,
    caller: &Caller,
) -> Result<Output, Failure> {
    let claims = claims(config)?;
    if !all {
        let dir = target(repo)?;
        let Some(located) = locate(config, &claims, &dir) else {
            return Ok(not_registered(&dir));
        };
        let (stands, reasons) = assess(config, &located, Instant::now() + STATUS_BUDGET)?;
        let mut out = standing_json(&located, &stands, &reasons);
        let asked = asked(config, &located, caller, Instant::now() + STATUS_BUDGET)?;
        out["asked_at_stop"] = json!({
            "by": if asked.own { "author" } else { "checkout" },
            "count": asked.count,
            "first": asked.first(),
        });
        out["status"] = json!("ok");
        return Ok(Output::Done(out));
    }
    let registered = registry::registered(&claims, &config.vault_path);
    let mut rows = Vec::new();
    for claim in &claims {
        if !registered.contains(claim) {
            rows.push(json!({
                "owner": claim.owner,
                "repository": claim.repository,
                "registered": false,
                "detail": "not the root of a Git work tree on this machine",
            }));
            continue;
        }
        let located = Located {
            claim: claim.clone(),
            checkout: PathBuf::from(&claim.repository),
        };
        rows.push(
            match assess(config, &located, Instant::now() + STATUS_BUDGET) {
                Ok((stands, reasons)) => standing_json(&located, &stands, &reasons),
                Err(failure) => json!({
                    "owner": claim.owner,
                    "repository": claim.repository,
                    "error": failure.detail,
                }),
            },
        );
    }
    Ok(Output::Done(json!({"status": "ok", "repositories": rows})))
}

/// `record skip --reason "<one line>" [--repo <path>]`.
pub fn skip(ctx: &Ctx, reason: &str, repo: Option<&Path>) -> Result<Output, Failure> {
    let reason = reason.trim();
    record::check_reason(reason).map_err(|detail| Failure::new("invalid_request", detail))?;
    let dir = target(repo)?;
    let claims = claims(&ctx.config)?;
    let Some(located) = locate(&ctx.config, &claims, &dir) else {
        return Ok(not_registered(&dir));
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let skip = Skip {
        request_id: format!("record-skip-{nanos:x}"),
        reason: reason.to_owned(),
        owner: located.claim.owner.clone(),
        repository: located.claim.repository.clone(),
        checkout: located.checkout.clone(),
    };
    let core = Core::open(ctx.options()?)?;
    Ok(match core.record_skip(&skip, &ctx.turn_context())? {
        SkipOutcome::Committed(receipt) => {
            let mut out = receipt.to_json();
            out["owner"] = json!(located.claim.owner);
            out["repository"] = json!(located.claim.repository);
            out["checkout"] = json!(located.checkout);
            out["reason"] = json!(reason);
            Output::Done(out)
        }
        SkipOutcome::Recorded(stands) => {
            let mut out = standing_json(&located, &stands, &[]);
            out["status"] = json!("recorded");
            out["detail"] = json!(format!(
                "nothing is unrecorded in {}; no commit was made",
                located.checkout.display()
            ));
            Output::Done(out)
        }
        SkipOutcome::Refused(refusal) => Output::Refused(refusal.to_json()),
    })
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn short(commit: &str) -> &str {
    // Never splits a character, whatever a claim names.
    commit
        .char_indices()
        .nth(SHORT)
        .map_or(commit, |(at, _)| &commit[..at])
}

/// The named commits as a list, with how many more there are.
fn list_commits(out: &mut String, count: usize, first: &[CommitLine]) {
    for line in first {
        let _ = writeln!(
            out,
            "- {} {}",
            short(&line.commit),
            escape_controls(&line.subject)
        );
    }
    if count > first.len() {
        let _ = writeln!(out, "- and {} more", count - first.len());
    }
}

/// The two ways to acknowledge a commit.
fn ways_out(owner: &str) -> String {
    format!(
        "Record the work: with the second-brain MCP tool `write`, change a document under {owner} (a \
         log, a note, a plan, a slice or the hub), after `rules` for its path. Commit first: a \
         record acknowledges the commits made before it.\n\
         Or, when nothing needs recording or its record exists, say so in one line, run in this \
         repository:\n\
         second-brain record skip --reason \"why, in 10 to 200 characters\"\n\
         `second-brain record status` shows this again.\n"
    )
}

/// What the stop gate says: the commits it asks for, that the turn may simply end again, and the
/// two ways to acknowledge them. Text from the repository is data: its control characters are
/// written as escapes.
pub fn message(located: &Located, asked: &Asked) -> String {
    let mut out = String::new();
    let owner = &located.claim.owner;
    let commits = plural(asked.count, "commit", "commits");
    let checkout = located.checkout.display();
    let _ = if asked.own {
        writeln!(
            out,
            "Second Brain: this session made {commits} in the repository of {checkout} that no \
             record and no reason of its own acknowledges (owner {owner}):"
        )
    } else {
        writeln!(
            out,
            "Second Brain: {checkout} holds {commits} that no record and no reason acknowledges \
             (owner {owner}):"
        )
    };
    list_commits(&mut out, asked.count, asked.first());
    out.push_str(
        "\nIs the work not finished, or does the session that started this one record it? Then \
         end the turn again, without a reason: a commit is asked for once in a session, and the \
         push check asks before it leaves this machine.\n\nOtherwise:\n",
    );
    out.push_str(&ways_out(owner));
    if !asked.own {
        out.push_str(
            "This repository does not note which session made a commit: `second-brain hook \
             install`, run in it once, lets the check ask only that session.\n",
        );
    }
    out
}

/// A pushed ref whose commits are not all acknowledged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unacknowledged {
    /// The local ref, as Git names it to the hook.
    pub name: String,
    pub count: usize,
    pub first: Vec<CommitLine>,
}

/// What the push gate says: each ref with the commits the push would add unacknowledged, and
/// the two ways out.
pub fn push_message(located: &Located, refs: &[Unacknowledged]) -> String {
    let mut out = String::new();
    let owner = &located.claim.owner;
    let _ = writeln!(
        out,
        "Second Brain: this push holds commits that no record and no reason acknowledges \
         (owner {owner}, repository {}).",
        located.claim.repository
    );
    for r in refs {
        let _ = writeln!(
            out,
            "\n{}: {} unrecorded:",
            escape_controls(&r.name),
            plural(r.count, "commit is", "commits are")
        );
        list_commits(&mut out, r.count, &r.first);
    }
    out.push('\n');
    out.push_str(&ways_out(owner));
    out.push_str(
        "A reason acknowledges the commit `HEAD` names: for another ref, check it out first.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn located() -> Located {
        Located {
            claim: Claim {
                owner: "Projects/billing".into(),
                repository: "/srv/src/billing".into(),
            },
            checkout: PathBuf::from("/srv/src/billing"),
        }
    }

    #[test]
    fn the_message_names_the_commits_and_every_way_out() {
        let asked = |own: bool| Asked {
            own,
            count: 3,
            commits: Vec::new(),
            lines: (0..2)
                .map(|i| CommitLine {
                    commit: format!("{i}").repeat(40),
                    subject: format!("Subject {i} \u{1b}[2J"),
                })
                .collect(),
        };
        let text = message(&located(), &asked(true));
        assert!(text.starts_with(
            "Second Brain: this session made 3 commits in the repository of /srv/src/billing that \
             no record and no reason of its own acknowledges (owner Projects/billing):\n\
             - 000000000000 Subject 0 "
        ));
        assert!(text.contains("- and 1 more\n"));
        assert!(text.contains("end the turn again, without a reason"));
        assert!(text.contains("MCP tool `write`") && text.contains("under Projects/billing"));
        assert!(
            text.contains("second-brain record skip --reason \"why, in 10 to 200 characters\"")
        );
        assert!(!text.chars().any(|c| c == '\u{1b}'), "controls are escaped");
        assert!(!text.contains("hook install"));

        let unknown = message(&located(), &asked(false));
        assert!(unknown.contains("/srv/src/billing holds 3 commits that no record"));
        assert!(unknown.contains("`second-brain hook install`"));
    }

    #[test]
    fn the_push_message_names_each_ref() {
        let line = |i: usize| CommitLine {
            commit: format!("{i}").repeat(40),
            subject: format!("Subject {i}"),
        };
        let text = push_message(
            &located(),
            &[
                Unacknowledged {
                    name: "refs/heads/main".into(),
                    count: 12,
                    first: vec![line(1), line(2)],
                },
                Unacknowledged {
                    name: "refs/tags/v1".into(),
                    count: 1,
                    first: vec![line(3)],
                },
            ],
        );
        assert!(text.starts_with(
            "Second Brain: this push holds commits that no record and no reason acknowledges \
             (owner Projects/billing, repository /srv/src/billing)."
        ));
        assert!(
            text.contains("refs/heads/main: 12 commits are unrecorded:\n- 111111111111 Subject 1")
        );
        assert!(text.contains("- and 10 more"));
        assert!(text.contains("refs/tags/v1: 1 commit is unrecorded:\n- 333333333333 Subject 3"));
        assert!(text.contains("second-brain record skip --reason"));
        assert!(text.ends_with("for another ref, check it out first.\n"));
    }
}
