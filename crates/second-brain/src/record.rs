//! `second-brain record {status, skip}`, and the reading both gates share.
//!
//! `record status` reads as a gate reads: the hubs from a read-only `search.sqlite`, the
//! acknowledgements from a read-only `state.sqlite` or, where that cache lags, from the Vault's
//! history, then bounded Git calls in the checkout. It takes no lock and writes nothing, so it
//! shows what a gate sees. `record skip` is a write turn ([`sb_core::turn::Core::record_skip`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sb_core::config::Config;
use sb_core::record::marks::{Mark, READ_BUSY, Reader};
use sb_core::record::registry::{self, Claim, Located};
use sb_core::record::standing::{self, Standing};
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

/// Every claim of the Vault's hubs, from the index, without a lock.
pub fn claims(config: &Config) -> Result<Vec<Claim>, Failure> {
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
    registry::claims_of_index(&search).map_err(|e| Failure::new("storage", e))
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

fn not_registered(dir: &Path) -> Output {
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

fn target(repo: Option<&Path>) -> Result<PathBuf, Failure> {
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
