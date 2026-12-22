//! Vault health: errors, advisories and informational document sizes from the index.
//!
//! Health reads form, links, dates and states. Whether a statement is true is no part of it: a
//! report without an error says "no structural errors", counts the documents nobody ever checked,
//! and names what the scheduled audit verified as wrong and could not fix.
//!
//! Errors are what the Vault must not keep: the document judge's and the Plan Gate's rejecting
//! and blocking findings, a verbatim paragraph shared by two non-log documents when at least 40
//! characters of it stand outside its wikilinks (`note_paragraphs` hash join; a paragraph that
//! only links elsewhere is no copy), unresolved document links, the person's uncommitted edits
//! (`revision != head_revision`, and deletions), held saves (what Core wrote and a path does not
//! hold: a person saved it meanwhile, a later commit undid it, or it could not be published),
//! missing leads, and the walk's
//! unreadable, symlinked, unclean hidden and out-of-layout entries (`meta.survey_json`).
//!
//! Advisories are anti-rot hints: `date_passed` (a document that names its own `next_renewal` or
//! `expires_at`, whose day is over while its `status` is not an ended one), `stale_verified`
//! (`verified` older than `verified_days`, in a document without such a date), `refused_fix` (what
//! a scheduled audit found wrong and could not correct, while its note still says it),
//! `stale_running_slice` (a running slice whose last commit, `notes.committed_at` and never the
//! file's mtime, is older than `stale_slice_days`), `stale_todo_plan` (a `TODO.md` linking a
//! finished plan), `doc_soft_limit` (a document over the soft size that merits a responsibility review), `broken_anchor` (a
//! resolved link whose heading anchor is gone), `orphan_note` (no body link to or from another
//! document; hubs, rules, `Accounts/` and `Life/` excepted), `open_followups`, and the judge's
//! reporting findings (`document_report`), conflicting dated claims and unanswered questions.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value as Json;

use crate::config::Config;
use crate::documents::paragraphs::DUPLICATE_MIN_CHARS;
use crate::documents::size::{SizeLimits, SizeNotice, SizeReport};
use crate::documents::time::Date;
use crate::documents::{Area, Code, FileKind, SliceState, place};
use crate::timeline::{self, Entry, State};
use crate::turn::publish::stuck_swaps;
use crate::turn::{CoreOptions, held_saves};
use crate::vault::Vault;
use crate::view::{
    self, Followup, IndexStatus, QueryError, Settings, View, day_of, path_bounds, resolve_owner,
    within, within_bounds,
};
use crate::{evidence, session};

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Finding {
    pub kind: String,
    pub paths: Vec<String>,
    pub detail: String,
    pub next_step: String,
    /// The judge's or the Plan Gate's code, for findings that carry one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// The answer of `health`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HealthReport {
    pub owner: Option<String>,
    /// The error count in words: what health can say of a Vault, and no more.
    pub verdict: String,
    pub error_count: usize,
    pub advisory_count: usize,
    /// Current notes and account pages without a `verified` day, by area; `Life` is left out.
    pub never_checked: BTreeMap<String, usize>,
    pub errors: Vec<Finding>,
    pub advisories: Vec<Finding>,
    pub information_count: usize,
    pub information: Vec<SizeNotice>,
    #[serde(flatten)]
    pub index: IndexStatus,
}

/// What a count of errors means: health checks structure, so a clean report says only that.
pub fn verdict(errors: usize) -> String {
    match errors {
        0 => "no structural errors".to_owned(),
        1 => "1 error".to_owned(),
        n => format!("{n} errors"),
    }
}

/// The next step of what a cause outside Core keeps from being finished.
const RECOVER_NEXT_STEP: &str = "Remove the cause the detail names (ask the principal when it is \
     not yours to change), then run `second-brain recover`, which puts the file in place and ends \
     the finding. Until then nobody commits the file as it is.";

/// The next step of each kind of finding without a persisted one.
pub fn next_step(kind: &str) -> &'static str {
    match kind {
        "shared_paragraph" => {
            "Keep the paragraph in the document that owns its topic and replace it in the others \
             with a link to that document, using write."
        }
        "unresolved_link" => {
            "Change the link to the full Vault path of an existing document, or remove it, using \
             write."
        }
        "uncommitted" => {
            "Ask the principal to commit or discard the person's edit; sessions leave these bytes \
             alone until then."
        }
        "held_save" => {
            "Compare the held bytes with the document and ask the principal whether to restore \
             them; the finding ends when the principal restores or discards the holding."
        }
        "unclean_hidden_entry" => {
            "Ask the principal to remove or empty the hidden entry; Core never indexes it."
        }
        "unreadable" => {
            "Ask the principal to make the entry a regular, readable file inside the Vault's \
             filesystem; Core never follows symlinks."
        }
        "outside_layout" => {
            "Move the file to an allowed location in the Vault layout, or out of the Vault, with the principal."
        }
        "path_syntax" => {
            "Rename the file to a valid Vault path (NFC, no segment starting with a dot, no \
             wikilink delimiter), or move it out of the Vault, with the principal."
        }
        "stale_verified" => {
            "Check the document against its sources again and set verified to the day of that \
             check, using write."
        }
        "date_passed" => {
            "Check whether it renewed or ended. Then set the next date, or status ended with its \
             last day, using write; when no source shows it, say so and clear the date."
        }
        "refused_fix" => {
            "Correct the statement with write; the finding ends when no line is left that the \
             refused fix would have replaced. When what is left is right, `second-brain audit \
             dismiss <request-id> --reason <why>` closes it."
        }
        "stale_running_slice" => {
            "Record the slice's progress or move it to its next state with a State Changes \
             paragraph, using write."
        }
        "stale_todo_plan" => "Remove the finished plan from the TODO order, using write.",
        "broken_anchor" => {
            "Point the anchor at an existing heading of the target, or drop the anchor, using \
             write."
        }
        "orphan_note" => {
            "Link the note from the document that owns its topic, or link it to one, using write."
        }
        "open_followups" => "Finish or withdraw the refused request the followup names.",
        "evidence_conflict" => {
            "Compare `evidence --view current` for the key in the default scope and separately \
             with `--area System` when listed. A conflict across scopes can be absent from both \
             queues. Pull the cited lines; close a period only with a supported valid_to, \
             resolution and resolved_source."
        }
        "open_question" => {
            "Check the cited source. Absence there is not proof of global absence. Keep the gap \
             open until you can record valid_to, resolution and resolved_source."
        }
        "index_not_ready" => "Run `second-brain index` to build the index.",
        _ => "Fix the problem the detail names, using write.",
    }
}

fn finding(kind: &str, paths: Vec<String>, detail: String) -> Finding {
    Finding {
        kind: kind.to_owned(),
        paths,
        detail,
        next_step: next_step(kind).to_owned(),
        code: None,
    }
}

/// `health` of the Vault a configuration names, now.
pub fn health(config: &Config, owner: Option<&str>) -> Result<HealthReport, QueryError> {
    health_with(
        &CoreOptions::from_config(config)?,
        &Settings::from_config(config),
        owner,
        session::now(),
    )
}

/// `health` over a live view (stat refresh under a non-blocking writer lock), at `now`.
pub fn health_with(
    opts: &CoreOptions,
    settings: &Settings,
    owner: Option<&str>,
    now: f64,
) -> Result<HealthReport, QueryError> {
    let view = view::open_live(opts)?;
    report(&view, settings, owner, now)
}

/// `health` over the index-only read path: no Git mutation, stat walk, writer lock, or index write.
pub fn health_read_only(
    opts: &CoreOptions,
    settings: &Settings,
    owner: Option<&str>,
    now: f64,
) -> Result<HealthReport, QueryError> {
    let view = view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone())?;
    report(&view, settings, owner, now)
}

/// `health` over an open view.
pub fn report(
    view: &View,
    settings: &Settings,
    owner: Option<&str>,
    now: f64,
) -> Result<HealthReport, QueryError> {
    let mut report = report_with_followups(view, settings, owner, now, None, true)?;
    let owner = report.owner.clone();
    report
        .advisories
        .extend(refused_fixes(view).into_iter().filter(|f| {
            owner
                .as_deref()
                .is_none_or(|owner| f.paths.iter().any(|p| within(p, owner)))
        }));
    report.advisories.sort();
    report.advisory_count = report.advisories.len();
    Ok(report)
}

/// What a scheduled audit verified as wrong and could not fix, as long as a note it names still
/// says it. Only those notes are read, and nothing is written.
fn refused_fixes(view: &View) -> Vec<Finding> {
    // A record that cannot be read is the audit's to report, not a reason to answer nothing.
    let open = crate::audit::refused::load_open(&view.state_path).unwrap_or_default();
    if open.is_empty() {
        return Vec::new();
    }
    let Ok(vault) = Vault::open(&view.vault_path) else {
        return Vec::new();
    };
    let current = |path: &str| {
        let read = vault.read(path).ok()?;
        String::from_utf8(read.data).ok()
    };
    open.iter()
        .filter(|fix| fix.stands(&current))
        .map(|fix| {
            let mut found = finding(
                "refused_fix",
                fix.note_paths(),
                format!(
                    "The scheduled audit found this wrong on {} and its fix {} was refused ({}: \
                     {}): {}",
                    fix.since, fix.request_id, fix.rule, fix.reason, fix.finding
                ),
            );
            found.code = Some(fix.rule.clone());
            found
        })
        .collect()
}

/// [`report`] without the refused fixes, reusing already-loaded `followups` when a caller (such
/// as `context`) has read them from `state.sqlite` in the same turn. The audit builds its prompt
/// from this one, where the refused fixes stand apart.
pub(crate) fn report_with_followups(
    view: &View,
    settings: &Settings,
    owner: Option<&str>,
    now: f64,
    preloaded_followups: Option<&[Followup]>,
    include_split_hints: bool,
) -> Result<HealthReport, QueryError> {
    let _snapshot = view.read_snapshot()?;
    let owner = match (owner, view.index.index_ready) {
        (None, _) => None,
        (Some(name), true) => Some(resolve_owner(view.search()?, name)?),
        (Some(_), false) => return Err(QueryError::IndexNotReady),
    };
    let mut errors = Vec::new();
    let mut advisories = Vec::new();
    let mut information = Vec::new();
    let mut never_checked = BTreeMap::new();
    if let (Some(search), true) = (&view.search, view.index.index_ready) {
        never_checked = unchecked(search, owner.as_deref())?;
        persisted_errors(search, view, owner.as_deref(), &mut errors)?;
        persisted_advisories(search, settings, now, owner.as_deref(), &mut advisories)?;
        pending_evidence(search, now, owner.as_deref(), &mut advisories)?;
        let limits = SizeLimits::new(
            settings.soft_doc_chars,
            settings.max_doc_chars,
            settings.grace_doc_chars,
        );
        let sizes = document_sizes(search, limits, owner.as_deref(), &mut errors)?;
        information = sizes.information;
        let opts = crate::organize::OrganizeOptions::from_settings(settings);
        let mut splits = crate::organize::ReservedSplitPaths::default();
        for size in sizes.advisories {
            let detail = size.advisory_measurement(limits);
            let mut next_step = size.detail;
            if include_split_hints
                && let Some(plan) = splits.analyze_split(search, &size.path, opts)?
                && let Some(hint) = plan.extraction_hint()
            {
                next_step.push(' ');
                next_step.push_str(hint);
            }
            advisories.push(Finding {
                kind: "doc_soft_limit".into(),
                detail,
                paths: vec![size.path],
                next_step,
                code: None,
            });
        }
    } else {
        errors.push(finding(
            "index_not_ready",
            Vec::new(),
            "The index has not been built, so no document was checked.".to_owned(),
        ));
    }
    if let Some(dir) = &view.held_dir {
        let held = held_saves(dir);
        // A file that differs because Core could not publish its commit is no edit of a person,
        // and committing it would undo the commit.
        errors.retain(|f| {
            f.kind != "uncommitted"
                || !f
                    .paths
                    .iter()
                    .any(|path| held.iter().any(|save| save.explains(path)))
        });
        for swap in stuck_swaps(&view.vault_path, dir) {
            let mut found = finding("held_save", vec![swap.path.clone()], format!("{swap}."));
            found.next_step = RECOVER_NEXT_STEP.to_owned();
            errors.push(found);
        }
        for save in held {
            let mut found = finding(
                "held_save",
                vec![save.path.clone()],
                format!(
                    "What Core wrote to {} in commit {} is not at the path; it is held at {}: {}.",
                    save.path, save.commit, save.held, save.detail
                ),
            );
            if save.unpublished {
                found.next_step = RECOVER_NEXT_STEP.to_owned();
            }
            errors.push(found);
        }
    }
    let loaded;
    let followups: &[Followup] = match preloaded_followups {
        Some(items) => items,
        None => {
            loaded = view.live_followups(settings.followup_ttl_days, now)?;
            &loaded
        }
    };
    for f in followups {
        advisories.push(Finding {
            kind: "open_followups".to_owned(),
            paths: vec![f.path.clone()],
            detail: format!(
                "Session {} has an open {} refusal of request {} on {}.",
                f.session, f.code, f.request_id, f.path
            ),
            next_step: f.next_step.clone(),
            code: Some(f.code.clone()),
        });
    }
    if let Some(owner) = &owner {
        let keep = |f: &Finding| f.paths.iter().any(|p| within(p, owner));
        errors.retain(keep);
        advisories.retain(keep);
        information.retain(|entry| within(&entry.path, owner));
    }
    errors.sort();
    errors.dedup();
    advisories.sort();
    advisories.dedup();
    Ok(HealthReport {
        owner,
        verdict: verdict(errors.len()),
        error_count: errors.len(),
        advisory_count: advisories.len(),
        never_checked,
        information_count: information.len(),
        information,
        errors,
        advisories,
        index: view.observed_index()?,
    })
}

fn query<T>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, QueryError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, map)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The current notes and account pages nobody dated a check of, by area. `Life` keeps what its
/// owner enjoys, which no source confirms.
fn unchecked(
    search: &Connection,
    owner: Option<&str>,
) -> Result<BTreeMap<String, usize>, QueryError> {
    let (lo, hi) = path_bounds(owner);
    let rows = query(
        search,
        "SELECT area, count(*) FROM notes WHERE path >= ?1 AND path < ?2 \
             AND +role IN ('note', 'account') AND +standing = 'active' \
             AND verified_at IS NULL AND area <> ?3 GROUP BY area",
        rusqlite::params![lo, hi, Area::Life.as_str()],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)),
    )?;
    Ok(rows.into_iter().collect())
}

/// The days a document names for its own next check, `(property, value, day)`, and whether its
/// status says it is over.
fn own_dates(frontmatter: &str) -> (Vec<(&'static str, String, i64)>, bool) {
    let json: Json = serde_json::from_str(frontmatter).unwrap_or(Json::Null);
    let dates = ["next_renewal", "expires_at"]
        .into_iter()
        .filter_map(|key| {
            let text = json[key].as_str()?;
            Some((key, text.to_owned(), day_of(text)?))
        })
        .collect();
    let over = json["status"].as_str().is_some_and(|status| {
        matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "ended" | "expired" | "cancelled" | "canceled" | "closed"
        )
    });
    (dates, over)
}

fn link_place(place: &Option<String>, line: i64) -> String {
    match place {
        None => format!("on line {line} in the body"),
        Some(key) => format!("on line {line} in the property {key}"),
    }
}

fn shared_paragraphs(
    search: &Connection,
    owner: Option<&str>,
) -> Result<Vec<(String, String, i64)>, QueryError> {
    // Checking `count(*) > 1` lets SQLite satisfy the candidate check purely from the covering
    // `note_paragraphs_hash` index; same-note repeats are filtered by the caller (`paths.len() < 2`).
    let shared = |candidates: &str, params: &[&dyn rusqlite::ToSql]| {
        let sql = format!(
            "SELECT p.para_hash, n.path, p.start_line FROM note_paragraphs p \
             JOIN notes n ON n.id = p.note_id \
             WHERE n.role != 'log' AND NOT (n.role = 'slice' AND n.standing = 'finished') \
               AND p.para_hash IN ({candidates}) ORDER BY p.para_hash, n.path, p.start_line"
        );
        query(search, &sql, params, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
    };
    if let Some(owner) = owner {
        let (lo, hi) = within_bounds(owner);
        shared(
            "SELECT DISTINCT p1.para_hash FROM notes n1 \
             JOIN note_paragraphs p1 ON p1.note_id = n1.id \
             WHERE n1.path >= ?1 AND n1.path < ?2 AND +n1.role != 'log' \
               AND NOT (+n1.role = 'slice' AND +n1.standing = 'finished') \
               AND (SELECT count(*) FROM note_paragraphs p2 WHERE p2.para_hash = p1.para_hash) > 1",
            rusqlite::params![lo, hi],
        )
    } else {
        shared(
            "SELECT para_hash FROM note_paragraphs GROUP BY para_hash HAVING count(*) > 1",
            &[],
        )
    }
}

fn persisted_errors(
    search: &Connection,
    view: &View,
    owner: Option<&str>,
    errors: &mut Vec<Finding>,
) -> Result<(), QueryError> {
    let (lo, hi) = path_bounds(owner);
    // The judge's and the Plan Gate's rejecting and blocking findings.
    let rows = query(
        search,
        "SELECT n.path, f.severity, f.code, f.detail, f.next_step FROM note_findings f \
         JOIN notes n ON n.id = f.note_id WHERE f.severity IN ('reject', 'block') \
         ORDER BY n.path, f.ord",
        [],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        },
    )?;
    for (path, _severity, code, detail, next) in rows {
        // Links are reported from edges. Size is judged from the indexed count with the
        // current limits, including on an index-only read after a configuration change.
        if code == Code::LinkUnresolved.as_str() || code == Code::SizeExceeded.as_str() {
            continue;
        }
        let kind = if code == Code::LeadMissing.as_str() {
            "missing_lead"
        } else if Code::from_slug(&code).is_some_and(Code::is_gate) {
            "plan_gate"
        } else {
            "document_problem"
        };
        errors.push(Finding {
            kind: kind.to_owned(),
            paths: vec![path],
            detail: format!("{code}: {detail}"),
            next_step: next,
            code: Some(code),
        });
    }

    // Verbatim paragraphs shared across non-log documents (logs persist no hashes). A finished
    // slice is left out: the Plan Gate forbids changing it, so it cannot act on the finding.
    let mut shared: BTreeMap<String, Vec<(String, i64)>> = BTreeMap::new();
    for (hash, path, line) in shared_paragraphs(search, owner)? {
        shared.entry(hash).or_default().push((path, line));
    }
    for (_, places) in shared {
        let paths: BTreeSet<String> = places.iter().map(|(p, _)| p.clone()).collect();
        if paths.len() < 2 {
            continue;
        }
        let at: Vec<String> = places.iter().map(|(p, l)| format!("{p}:{l}")).collect();
        errors.push(finding(
            "shared_paragraph",
            paths.into_iter().collect(),
            format!(
                "A paragraph of at least {DUPLICATE_MIN_CHARS} characters stands verbatim at {}.",
                at.join(", ")
            ),
        ));
    }

    // Unresolved document links.
    let rows = query(
        search,
        "SELECT source, line, place, target, reason FROM edges WHERE resolved_path IS NULL \
         ORDER BY source, ordinal",
        [],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        },
    )?;
    for (source, line, place, target, reason) in rows {
        let why = match reason.as_deref() {
            Some("not_full_path") => "the link does not name a full Vault path",
            _ => "no file has this path",
        };
        errors.push(finding(
            "unresolved_link",
            vec![source],
            format!("[[{target}]] {}: {why}.", link_place(&place, line)),
        ));
    }

    // The person's uncommitted edits: changed or new documents, then deleted ones.
    let rows = query(
        search,
        "SELECT path, head_revision IS NULL FROM notes \
         WHERE path >= ?1 AND path < ?2 \
           AND (head_revision IS NULL OR revision != head_revision) ORDER BY path",
        [&lo, &hi],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
    )?;
    for (path, untracked) in rows {
        let detail = if untracked {
            "The document is not committed to Git."
        } else {
            "The current bytes differ from Git."
        };
        errors.push(finding("uncommitted", vec![path], detail.to_owned()));
    }
    let survey = view.survey()?;
    if let Some(tree) = &view.head_tree {
        let indexed: BTreeSet<String> = query(
            search,
            "SELECT path FROM notes WHERE path >= ?1 AND path < ?2",
            [&lo, &hi],
            |r| r.get(0),
        )?
        .into_iter()
        .collect();
        let present = |path: &str| {
            survey["rejected"].get(path).is_some()
                || survey["hidden"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|h| h.as_str() == Some(path)))
                || crate::index::survey_keys(&survey["outside"]).contains(path)
                || survey["skipped"].as_object().is_some_and(|m| {
                    m.keys()
                        .any(|d| d == path || path.starts_with(&format!("{d}/")))
                })
        };
        for path in tree.keys() {
            if path.as_str() < lo.as_str() || path.as_str() >= hi.as_str() {
                continue;
            }
            if place(path).is_ok_and(|p| p.kind == FileKind::Document)
                && !indexed.contains(path)
                && !present(path)
            {
                errors.push(finding(
                    "uncommitted",
                    vec![path.clone()],
                    "The person deleted this document without committing the deletion.".to_owned(),
                ));
            }
        }
    }

    // The walk's own findings.
    if let Some(hidden) = survey["hidden"].as_array() {
        for path in hidden.iter().filter_map(Json::as_str) {
            errors.push(finding(
                "unclean_hidden_entry",
                vec![path.to_owned()],
                format!("{path} is an unexpected hidden entry."),
            ));
        }
    }
    if let Some(skipped) = survey["skipped"].as_object() {
        for (path, why) in skipped {
            errors.push(finding(
                "unreadable",
                vec![path.clone()],
                format!(
                    "{path} was skipped by the walk ({}).",
                    why.as_str().unwrap_or("unreadable")
                ),
            ));
        }
    }
    if let Some(rejected) = survey["rejected"].as_object() {
        for (path, codes) in rejected {
            let codes: Vec<&str> = codes
                .as_array()
                .map(|a| a.iter().filter_map(Json::as_str).collect())
                .unwrap_or_default();
            let kind = if codes.contains(&Code::Unreadable.as_str()) {
                "unreadable"
            } else {
                "document_problem"
            };
            errors.push(Finding {
                kind: kind.to_owned(),
                paths: vec![path.clone()],
                detail: format!("The judge rejects the document: {}.", codes.join(", ")),
                next_step: next_step(kind).to_owned(),
                code: codes.first().map(|c| (*c).to_owned()),
            });
        }
    }
    // Each path refused before any read keeps its own problem: outside every area, or a name
    // that breaks the path rules (`path_syntax`, such as a name that is not NFC).
    for path in crate::index::survey_keys(&survey["outside"]) {
        let entry = &survey["outside"][path.as_str()];
        if entry["code"] == "path_syntax" {
            let detail = entry["detail"].as_str().unwrap_or_default();
            // The problem names the path first (`"<path>": <fault>`); the finding names it once.
            let prefix = format!("{}: ", crate::wording::quoted(&path));
            let fault = detail.strip_prefix(&prefix).unwrap_or(detail);
            let mut found = finding(
                "path_syntax",
                vec![path.clone()],
                format!("{path} breaks the Vault path rules: {fault}."),
            );
            found.code = Some("path_syntax".to_owned());
            errors.push(found);
        } else {
            errors.push(finding(
                "outside_layout",
                vec![path.clone()],
                format!(
                    "{path} falls outside the Vault layout ({}).",
                    entry["detail"].as_str().unwrap_or("invalid location")
                ),
            ));
        }
    }
    Ok(())
}

fn document_sizes(
    search: &Connection,
    limits: SizeLimits,
    owner: Option<&str>,
    errors: &mut Vec<Finding>,
) -> Result<SizeReport, QueryError> {
    let mut sizes = SizeReport::default();
    let (lo, hi) = path_bounds(owner);
    let rows = query(
        search,
        "SELECT n.path, n.char_count, c.text FROM notes n \
         LEFT JOIN chunks c ON c.note_id = n.id AND c.ord = 0 \
         WHERE n.path >= ?1 AND n.path < ?2 AND n.char_count > ?3 ORDER BY n.path",
        rusqlite::params![&lo, &hi, limits.soft as i64],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as usize,
                crate::index::read_header(r, 2)?,
            ))
        },
    )?;
    for (path, chars, header) in rows {
        if let Some(problem) =
            crate::documents::lint::measured_size_problem(&path, chars, limits.existing_max)
        {
            errors.push(Finding {
                kind: "document_problem".into(),
                detail: format!("{}: {}", problem.code, problem.detail),
                next_step: crate::index::sync::finding_next_step(&problem).into(),
                code: Some(problem.code.as_str().into()),
                paths: vec![path.clone()],
            });
        }
        let placed = place(&path).map_err(|e| QueryError::InvalidPath(e.to_string()))?;
        sizes.check(placed.role(), &path, header.as_ref(), chars, limits, true);
    }
    Ok(sizes)
}

fn pending_evidence(
    search: &Connection,
    now: f64,
    owner: Option<&str>,
    out: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let rows = evidence::load(search)?
        .into_iter()
        .filter(|r| owner.is_none_or(|name| within(&r.path, name)));
    let entries = timeline::classify(rows, Date::utc(now));
    let describe = |e: &Entry| {
        let r = &e.record;
        let claim = r
            .value
            .as_ref()
            .or(r.question.as_ref())
            .expect("fact or question");
        format!(
            "{}:{} ({} from {}, source: {}): {}",
            e.path,
            e.line,
            r.kind.as_deref().unwrap_or("question"),
            r.valid_from,
            r.source,
            claim
        )
    };
    for group in entries.chunk_by(|a, b| a.state == b.state && a.record.key == b.record.key) {
        let first = &group[0];
        let key = &first.record.key;
        if first.state == State::Conflict {
            let mut values = BTreeSet::new();
            let alternatives = group
                .iter()
                .filter(|e| values.insert(e.record.value.as_deref()))
                .map(describe)
                .collect::<Vec<_>>();
            let paths: BTreeSet<_> = group.iter().map(|e| e.path.clone()).collect();
            out.push(finding(
                "evidence_conflict",
                paths.into_iter().collect(),
                format!(
                    "{key}: {} active claims disagree. {}",
                    group.len(),
                    alternatives.join(" vs ")
                ),
            ));
        } else if first.state.pending() {
            for e in group {
                out.push(finding(
                    "open_question",
                    vec![e.path.clone()],
                    format!("{key}: {}", describe(e)),
                ));
            }
        }
    }
    Ok(())
}

fn persisted_advisories(
    search: &Connection,
    settings: &Settings,
    now: f64,
    owner: Option<&str>,
    advisories: &mut Vec<Finding>,
) -> Result<(), QueryError> {
    let (lo, hi) = path_bounds(owner);
    // The judge's reporting findings.
    let rows = query(
        search,
        "SELECT n.path, f.code, f.detail, f.next_step FROM note_findings f \
         JOIN notes n ON n.id = f.note_id WHERE f.severity = 'advisory' ORDER BY n.path, f.ord",
        [],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;
    for (path, code, detail, next) in rows {
        advisories.push(Finding {
            kind: "document_report".to_owned(),
            paths: vec![path],
            detail: format!("{code}: {detail}"),
            next_step: next,
            code: Some(code),
        });
    }

    let today = (now / 86_400.0).floor() as i64;
    for (path, verified, frontmatter) in query(
        search,
        "SELECT path, verified_at, frontmatter_json FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +role <> 'log' AND (verified_at IS NOT NULL \
             OR instr(frontmatter_json, 'next_renewal') OR instr(frontmatter_json, 'expires_at')) \
         ORDER BY path",
        [&lo, &hi],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )? {
        // A document that names its own day falls due on that day, not some days after a check.
        let (dates, over) = own_dates(&frontmatter);
        if !dates.is_empty() {
            for (key, text, day) in dates {
                if day < today && !over {
                    advisories.push(finding(
                        "date_passed",
                        vec![path.clone()],
                        format!("{key} {text} has passed and no ended status stands beside it."),
                    ));
                }
            }
            continue;
        }
        if let Some(verified) = verified
            && let Some(day) = day_of(&verified)
            && today - day > i64::from(settings.verified_days)
        {
            advisories.push(finding(
                "stale_verified",
                vec![path],
                format!(
                    "verified {verified} is {} days old, past {} days.",
                    today - day,
                    settings.verified_days
                ),
            ));
        }
    }

    let cutoff = now - f64::from(settings.stale_slice_days) * 86_400.0;
    for (path, frontmatter, committed_at) in query(
        search,
        "SELECT path, frontmatter_json, committed_at FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +role = 'slice' ORDER BY path",
        [&lo, &hi],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<f64>>(2)?,
            ))
        },
    )? {
        let state = serde_json::from_str::<Json>(&frontmatter)
            .ok()
            .and_then(|j| j["state"].as_str().and_then(SliceState::from_name));
        if let (Some(state), Some(at)) = (state, committed_at)
            && state.is_running()
            && at < cutoff
        {
            advisories.push(finding(
                "stale_running_slice",
                vec![path],
                format!(
                    "The slice is {} and its last commit is {} days old, past {} days.",
                    state.as_str(),
                    ((now - at) / 86_400.0).floor() as i64,
                    settings.stale_slice_days
                ),
            ));
        }
    }

    for (todo, plan) in query(
        search,
        "SELECT DISTINCT e.source, e.resolved_path FROM edges e \
         JOIN notes t ON t.path = e.source JOIN notes p ON p.path = e.resolved_path \
         WHERE t.role = 'todo' AND p.role = 'plan' AND p.standing = 'finished' \
         ORDER BY e.source, e.resolved_path",
        [],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )? {
        advisories.push(finding(
            "stale_todo_plan",
            vec![todo.clone(), plan.clone()],
            format!("{todo} still lists {plan}, whose every slice is finished."),
        ));
    }

    for (source, line, place, target, anchor, resolved) in query(
        search,
        "SELECT source, line, place, target, anchor, resolved_path FROM edges \
         WHERE source >= ?1 AND source < ?2 AND resolved_path IS NOT NULL AND anchor_valid = 0 \
         ORDER BY source, ordinal",
        [&lo, &hi],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
            ))
        },
    )? {
        let anchor = anchor.unwrap_or_default();
        advisories.push(finding(
            "broken_anchor",
            vec![source],
            format!(
                "[[{target}#{anchor}]] {} resolves to {resolved}, which has no anchor {anchor:?}.",
                link_place(&place, line)
            ),
        ));
    }

    for path in crate::documents::isolation::indexed_within(search, owner)? {
        advisories.push(finding(
            "orphan_note",
            vec![path],
            "No body link leads to or from another document.".to_owned(),
        ));
    }
    Ok(())
}

/// A bounded summary of a report: counts and the first findings, errors first.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HealthSummary {
    pub error_count: usize,
    pub advisory_count: usize,
    pub top: Vec<Finding>,
}

impl HealthReport {
    pub fn summary(&self, top: usize) -> HealthSummary {
        HealthSummary {
            error_count: self.error_count,
            advisory_count: self.advisory_count,
            top: self
                .errors
                .iter()
                .chain(&self.advisories)
                .take(top)
                .cloned()
                .collect(),
        }
    }
}
