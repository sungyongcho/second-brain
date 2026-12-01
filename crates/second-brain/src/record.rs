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
use sb_core::record::{self, Kind};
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
    let stands = standing::assess(&[], &located.checkout, &known, deadline)
        .map_err(|e| Failure::new("repository_unread", e))?;
    let reasons = known
        .into_iter()
        .rev()
        .filter(|m| m.kind == Kind::Reason)
        .take(REASONS)
        .collect();
    Ok((stands, reasons))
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
pub fn status(config: &Config, repo: Option<&Path>, all: bool) -> Result<Output, Failure> {
    let claims = claims(config)?;
    if !all {
        let dir = target(repo)?;
        let Some(located) = locate(config, &claims, &dir) else {
            return Ok(not_registered(&dir));
        };
        let (stands, reasons) = assess(config, &located, Instant::now() + STATUS_BUDGET)?;
        let mut out = standing_json(&located, &stands, &reasons);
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

/// The two ways out of a refusal.
fn ways_out(owner: &str) -> String {
    format!(
        "\nEither record the work from this repository: with the second-brain MCP tool `write` \
         of a session that works here, change a document under {owner} (a log, a note, a \
         plan, a slice or the hub), after `rules` for its path. Commit first: a record \
         acknowledges the commit `HEAD` names when it is written, in the checkout its writer \
         works in and nowhere else.\n\
         Or, when nothing needs recording or the record was written from elsewhere, say so in \
         one line, run in this repository:\n\
         second-brain record skip --reason \"why, in 10 to 200 characters\"\n\
         `second-brain record status` shows this again.\n"
    )
}

/// What the stop gate says about a checkout that holds unrecorded work: the commits, the
/// edited files and the two ways out. Text from the repository is data: its control
/// characters are written as escapes.
pub fn message(located: &Located, stands: &Standing) -> String {
    let mut out = String::new();
    let owner = &located.claim.owner;
    let _ = writeln!(
        out,
        "Second Brain: {} holds work that no record and no reason acknowledges (owner {owner}).",
        located.checkout.display()
    );
    if stands.unrecorded_commits > 0 {
        let commits = plural(stands.unrecorded_commits, "commit is", "commits are");
        let _ = match &stands.mark {
            None => writeln!(
                out,
                "\nNothing acknowledges this repository yet: {commits} unrecorded. The newest:"
            ),
            Some(mark) => writeln!(
                out,
                "\n{commits} unrecorded (the newest acknowledgement, of {}, names {}):",
                &record::utc(mark.at)[..10],
                short(&mark.commit)
            ),
        };
        list_commits(&mut out, stands.unrecorded_commits, &stands.first_commits);
    }
    if stands.edits_unrecorded {
        let _ = writeln!(
            out,
            "\n{} edited and not acknowledged:",
            plural(stands.edited_files, "tracked file is", "tracked files are")
        );
        for file in &stands.first_files {
            let _ = writeln!(out, "- {}", escape_controls(file));
        }
        if stands.edited_files > stands.first_files.len() {
            let more = stands.edited_files - stands.first_files.len();
            let _ = writeln!(out, "- and {more} more");
        }
    }
    out.push_str(&ways_out(owner));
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
    out.push_str(&ways_out(owner));
    out.push_str(
        "A reason acknowledges the commit `HEAD` names: for another ref, check it out first.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use sb_core::record::{Digest, Kind};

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

    fn stands(mark: Option<Mark>, commits: usize, files: usize) -> Standing {
        Standing {
            head: Some("f".repeat(40)),
            digest: Digest::Clean,
            mark,
            unrecorded_commits: commits,
            first_commits: (0..commits.min(2))
                .map(|i| CommitLine {
                    commit: format!("{i}").repeat(40),
                    subject: format!("Subject {i} \u{1b}[2J"),
                })
                .collect(),
            edited_files: files,
            first_files: (0..files.min(2)).map(|i| format!("src/f{i}.rs")).collect(),
            edits_unrecorded: files > 0,
            recorded: commits == 0 && files == 0,
        }
    }

    #[test]
    fn the_message_names_the_work_and_both_ways_out() {
        let mark = Mark {
            repository: "/srv/src/billing".into(),
            commit: "a".repeat(40),
            digest: Digest::Clean,
            vault_commit: "b".repeat(40),
            kind: Kind::Record,
            subject: "Record the parser".into(),
            at: 1_767_225_600,
        };
        let text = message(&located(), &stands(Some(mark), 3, 1));
        assert!(text.starts_with(
            "Second Brain: /srv/src/billing holds work that no record and no reason \
             acknowledges (owner Projects/billing)."
        ));
        assert!(text.contains("3 commits are unrecorded (the newest acknowledgement, of 2026-01-01, names aaaaaaaaaaaa):"));
        assert!(text.contains("- 000000000000 Subject 0 "), "{text}");
        assert!(text.contains("- and 1 more"));
        assert!(text.contains("1 tracked file is edited and not acknowledged:\n- src/f0.rs"));
        assert!(text.contains("MCP tool `write`") && text.contains("under Projects/billing"));
        assert!(
            text.contains("second-brain record skip --reason \"why, in 10 to 200 characters\"")
        );
        assert!(!text.chars().any(|c| c == '\u{1b}'), "controls are escaped");

        let never = message(&located(), &stands(None, 1, 0));
        assert!(
            never.contains("Nothing acknowledges this repository yet: 1 commit is unrecorded.")
        );
        assert!(!never.contains("edited and not acknowledged"));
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
