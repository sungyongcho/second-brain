//! Bounded `context`: the owners of the Vault, or one owner's working set.
//!
//! Without an owner: every registered owner (its hub's folder) with its status, repositories,
//! running slices and note count, the pending proposals, the open followups of the session and
//! in total, and how current the index is.
//!
//! With an owner: its hub, running slices, open plans in `TODO.md` order, knowledge notes, the
//! most recent logs (at most `context_max_logs` of them and `context_max_bytes` of JSON, with
//! `logs_truncated` set when any was left out), the deployments that link into the owner, and a
//! summary of its persisted health.
//!
//! `index_only` reads `search.sqlite` and `state.sqlite` read-only and nothing else: no Git
//! call, no stat walk, no writer lock (the `hook session-start` path).

use std::collections::BTreeSet;

use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value as Json;

use crate::config::Config;
use crate::documents::SliceState;
use crate::health::{self, HealthSummary};
use crate::plan_gate::states;
use crate::session;
use crate::turn::CoreOptions;
use crate::view::{
    self, IndexStatus, QueryError, Settings, View, live_followups, pending_proposals,
    resolve_owner, within, within_bounds,
};

/// How many findings the health summary of an owner carries.
pub const HEALTH_TOP: usize = 5;

/// One owner in the overview.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OwnerSummary {
    pub owner: String,
    pub hub: String,
    pub status: Option<String>,
    pub repositories: Vec<String>,
    pub running_slices: usize,
    pub notes: usize,
}

/// Open followups, for the session and in total.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FollowupCounts {
    pub session: Option<String>,
    pub for_session: usize,
    pub total: usize,
}

/// `context` without an owner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Overview {
    pub owners: Vec<OwnerSummary>,
    pub pending_proposals: i64,
    pub open_followups: FollowupCounts,
    #[serde(flatten)]
    pub index: IndexStatus,
}

/// A document named in a context.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NoteRef {
    pub path: String,
    pub title: String,
    pub summary: String,
}

/// The owner's hub.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hub {
    pub path: String,
    pub title: String,
    pub summary: String,
    pub status: Option<String>,
    pub repositories: Vec<String>,
    pub revision: String,
}

/// A running slice.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunningSlice {
    pub path: String,
    pub title: String,
    pub state: String,
    pub plan: String,
    pub committed_at: Option<f64>,
}

/// A slice of an open plan.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanSlice {
    pub path: String,
    pub state: Option<String>,
}

/// An open plan.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OpenPlan {
    pub path: String,
    pub title: String,
    pub summary: String,
    /// Whether `TODO.md` lists the plan in its `order`.
    pub ordered: bool,
    pub slices: Vec<PlanSlice>,
}

/// A recent log, with its indexed text.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecentLog {
    pub path: String,
    pub title: String,
    pub summary: String,
    pub text: String,
}

/// `context` of one owner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OwnerContext {
    pub owner: String,
    pub hub: Hub,
    pub running_slices: Vec<RunningSlice>,
    pub plans: Vec<OpenPlan>,
    pub notes: Vec<NoteRef>,
    pub logs: Vec<RecentLog>,
    pub logs_total: usize,
    pub logs_truncated: bool,
    pub deployments: Vec<NoteRef>,
    pub health: HealthSummary,
    pub open_followups: FollowupCounts,
    #[serde(flatten)]
    pub index: IndexStatus,
}

/// The answer of `context`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Context {
    Overview(Overview),
    Owner(Box<OwnerContext>),
}

/// `context` of the Vault a configuration names, now.
pub fn context(
    config: &Config,
    owner: Option<&str>,
    session: Option<&str>,
    index_only: bool,
) -> Result<Context, QueryError> {
    context_with(
        &CoreOptions::from_config(config)?,
        &Settings::from_config(config),
        owner,
        session,
        index_only,
        session::now(),
    )
}

/// `context` at `now`.
pub fn context_with(
    opts: &CoreOptions,
    settings: &Settings,
    owner: Option<&str>,
    session: Option<&str>,
    index_only: bool,
    now: f64,
) -> Result<Context, QueryError> {
    let view = if index_only {
        view::open_index_only(&opts.vault_path, &opts.state_path, opts.proc.clone())?
    } else {
        view::open_live(opts)?
    };
    answer(&view, settings, owner, session, now)
}

/// `context` over an open view.
pub fn answer(
    view: &View,
    settings: &Settings,
    owner: Option<&str>,
    session: Option<&str>,
    now: f64,
) -> Result<Context, QueryError> {
    let _snapshot = match &view.search {
        Some(search) if search.is_autocommit() => Some(search.unchecked_transaction()?),
        _ => None,
    };
    let followups = live_followups(
        view.state.as_ref(),
        &view.proc,
        settings.followup_ttl_days,
        now,
    )?;
    let counts = |owner: Option<&str>| FollowupCounts {
        session: session.map(str::to_owned),
        for_session: followups
            .iter()
            .filter(|f| Some(f.session.as_str()) == session)
            .filter(|f| owner.is_none_or(|o| within(&f.path, o)))
            .count(),
        total: followups
            .iter()
            .filter(|f| owner.is_none_or(|o| within(&f.path, o)))
            .count(),
    };
    let Some(name) = owner else {
        let owners = match (&view.search, view.index.index_ready) {
            (Some(search), true) => owners(search)?,
            _ => Vec::new(),
        };
        return Ok(Context::Overview(Overview {
            owners,
            pending_proposals: pending_proposals(view.state.as_ref())?,
            open_followups: counts(None),
            index: view.index.clone(),
        }));
    };
    let search = view.search()?;
    let owner = resolve_owner(search, name)?;
    let hub = hub(search, &owner)?;
    let slices = slices(search, &owner)?;
    let running_slices = running_of(&slices);
    let plans = plans(search, &owner, &slices)?;
    let (lo, hi) = within_bounds(&owner);
    let notes = refs_in(
        search,
        "SELECT path, title, summary FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +scope = ?3 AND +role = 'note' ORDER BY path",
        &lo,
        &hi,
        &owner,
    )?;
    let (logs, logs_total, logs_truncated) = logs(search, &owner, settings)?;
    let deployments = deployments(search, &owner, &hub.path)?;
    let health =
        health::report_with_followups(view, settings, Some(&owner), now, Some(&followups))?
            .summary(HEALTH_TOP);
    Ok(Context::Owner(Box::new(OwnerContext {
        open_followups: counts(Some(&owner)),
        owner,
        hub,
        running_slices,
        plans,
        notes,
        logs,
        logs_total,
        logs_truncated,
        deployments,
        health,
        index: view.index.clone(),
    })))
}

/// Compact owner context for `hook session-start`: loads only the hub, running slices, open
/// plans, up to `max_logs` recent log summaries (without reading `chunks`), owner health summary
/// and open followup counts, skipping `notes`, `deployments` and log bodies that the hook does
/// not render.
pub fn hook_owner(
    view: &View,
    settings: &Settings,
    owner: &str,
    session: Option<&str>,
    now: f64,
    max_logs: usize,
) -> Result<OwnerContext, QueryError> {
    let search = view.search()?;
    let _snapshot = if search.is_autocommit() {
        Some(search.unchecked_transaction()?)
    } else {
        None
    };
    let followups = live_followups(
        view.state.as_ref(),
        &view.proc,
        settings.followup_ttl_days,
        now,
    )?;
    let owner = resolve_owner(search, owner)?;
    let hub = hub(search, &owner)?;
    let slices = slices(search, &owner)?;
    let running_slices = running_of(&slices);
    let plans = plans(search, &owner, &slices)?;
    let cap = max_logs.min(settings.context_max_logs as usize);
    let (lo, hi) = within_bounds(&owner);
    let mut stmt = search.prepare(
        "SELECT path, title, summary FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +scope = ?3 AND +role = 'log' \
         ORDER BY stem DESC, path DESC LIMIT ?4",
    )?;
    let logs: Vec<RecentLog> = stmt
        .query_map(rusqlite::params![&lo, &hi, &owner, cap as i64], |r| {
            Ok(RecentLog {
                path: r.get(0)?,
                title: r.get(1)?,
                summary: r.get(2)?,
                text: String::new(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let health =
        health::report_with_followups(view, settings, Some(&owner), now, Some(&followups))?
            .summary(HEALTH_TOP);
    let open_followups = FollowupCounts {
        session: session.map(str::to_owned),
        for_session: followups
            .iter()
            .filter(|f| Some(f.session.as_str()) == session && within(&f.path, &owner))
            .count(),
        total: followups.iter().filter(|f| within(&f.path, &owner)).count(),
    };
    let logs_total = logs.len();
    Ok(OwnerContext {
        open_followups,
        owner,
        hub,
        running_slices,
        plans,
        notes: Vec::new(),
        logs,
        logs_total,
        logs_truncated: false,
        deployments: Vec::new(),
        health,
        index: view.index.clone(),
    })
}

fn running_of(slices: &[SliceRow]) -> Vec<RunningSlice> {
    slices
        .iter()
        .filter(|s| {
            s.state
                .as_deref()
                .and_then(SliceState::from_name)
                .is_some_and(SliceState::is_running)
        })
        .map(|s| RunningSlice {
            path: s.path.clone(),
            title: s.title.clone(),
            state: s.state.clone().unwrap_or_default(),
            plan: states::plan_of(&s.path),
            committed_at: s.committed_at,
        })
        .collect()
}

fn frontmatter(text: &str) -> Json {
    serde_json::from_str(text).unwrap_or(Json::Null)
}

fn status(fm: &Json) -> Option<String> {
    fm["status"].as_str().map(str::to_owned)
}

fn repositories(fm: &Json) -> Vec<String> {
    fm["repositories"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| r["local"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn count(search: &Connection, sql: &str, owner: &str) -> Result<usize, QueryError> {
    Ok(search.query_row(sql, [owner], |r| r.get::<_, i64>(0))? as usize)
}

fn owners(search: &Connection) -> Result<Vec<OwnerSummary>, QueryError> {
    let mut stmt = search.prepare(
        "SELECT scope, path, frontmatter_json FROM notes WHERE role = 'hub' ORDER BY scope",
    )?;
    let hubs: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut found = Vec::new();
    for (owner, hub, fm) in hubs {
        let fm = frontmatter(&fm);
        let running = slices(search, &owner)?
            .iter()
            .filter(|s| {
                s.state
                    .as_deref()
                    .and_then(SliceState::from_name)
                    .is_some_and(SliceState::is_running)
            })
            .count();
        found.push(OwnerSummary {
            notes: count(
                search,
                "SELECT count(*) FROM notes WHERE scope = ?1",
                &owner,
            )?,
            owner,
            hub,
            status: status(&fm),
            repositories: repositories(&fm),
            running_slices: running,
        });
    }
    Ok(found)
}

fn hub(search: &Connection, owner: &str) -> Result<Hub, QueryError> {
    Ok(search.query_row(
        "SELECT path, title, summary, frontmatter_json, revision FROM notes \
         WHERE role = 'hub' AND +scope = ?1",
        [owner],
        |r| {
            let fm = frontmatter(&r.get::<_, String>(3)?);
            Ok(Hub {
                path: r.get(0)?,
                title: r.get(1)?,
                summary: r.get(2)?,
                status: status(&fm),
                repositories: repositories(&fm),
                revision: r.get(4)?,
            })
        },
    )?)
}

struct SliceRow {
    path: String,
    title: String,
    state: Option<String>,
    committed_at: Option<f64>,
}

fn slices(search: &Connection, owner: &str) -> Result<Vec<SliceRow>, QueryError> {
    let (lo, hi) = within_bounds(owner);
    let mut stmt = search.prepare(
        "SELECT path, title, frontmatter_json, committed_at FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +scope = ?3 AND +role = 'slice' ORDER BY path",
    )?;
    let rows = stmt.query_map([&lo, &hi, owner], |r| {
        Ok(SliceRow {
            path: r.get(0)?,
            title: r.get(1)?,
            state: frontmatter(&r.get::<_, String>(2)?)["state"]
                .as_str()
                .map(str::to_owned),
            committed_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn refs_in(
    search: &Connection,
    sql: &str,
    lo: &str,
    hi: &str,
    owner: &str,
) -> Result<Vec<NoteRef>, QueryError> {
    let mut stmt = search.prepare(sql)?;
    let rows = stmt.query_map([lo, hi, owner], |r| {
        Ok(NoteRef {
            path: r.get(0)?,
            title: r.get(1)?,
            summary: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn plans(
    search: &Connection,
    owner: &str,
    slices: &[SliceRow],
) -> Result<Vec<OpenPlan>, QueryError> {
    let todo = format!("{owner}/TODO.md");
    let mut stmt = search.prepare(
        "SELECT resolved_path FROM edges WHERE source = ?1 AND place = 'order' \
         AND resolved_path IS NOT NULL ORDER BY ordinal",
    )?;
    let order: Vec<String> = stmt
        .query_map([&todo], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (lo, hi) = within_bounds(owner);
    let open = refs_in(
        search,
        "SELECT path, title, summary FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +scope = ?3 \
           AND +role = 'plan' AND +standing = 'active' ORDER BY path",
        &lo,
        &hi,
        owner,
    )?;
    let mut seen = BTreeSet::new();
    let mut ranked: Vec<(bool, NoteRef)> = Vec::new();
    for path in &order {
        if let Some(plan) = open.iter().find(|p| &p.path == path)
            && seen.insert(path.clone())
        {
            ranked.push((true, plan.clone()));
        }
    }
    for plan in open {
        if seen.insert(plan.path.clone()) {
            ranked.push((false, plan));
        }
    }
    Ok(ranked
        .into_iter()
        .map(|(ordered, plan)| OpenPlan {
            slices: slices
                .iter()
                .filter(|s| states::plan_of(&s.path) == plan.path)
                .map(|s| PlanSlice {
                    path: s.path.clone(),
                    state: s.state.clone(),
                })
                .collect(),
            path: plan.path,
            title: plan.title,
            summary: plan.summary,
            ordered,
        })
        .collect())
}

/// The newest logs (by their dated name) that fit both caps.
fn logs(
    search: &Connection,
    owner: &str,
    settings: &Settings,
) -> Result<(Vec<RecentLog>, usize, bool), QueryError> {
    let (lo, hi) = within_bounds(owner);
    let all = refs_in(
        search,
        "SELECT path, title, summary FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +scope = ?3 AND +role = 'log' \
         ORDER BY stem DESC, path DESC",
        &lo,
        &hi,
        owner,
    )?;
    let total = all.len();
    let mut text_of = search.prepare(
        "SELECT c.text FROM chunks c JOIN notes n ON n.id = c.note_id WHERE n.path = ?1 \
         ORDER BY c.ord",
    )?;
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for log in all {
        if kept.len() >= settings.context_max_logs as usize {
            break;
        }
        let parts: Vec<String> = text_of
            .query_map([&log.path], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let entry = RecentLog {
            path: log.path,
            title: log.title,
            summary: log.summary,
            text: parts.join("\n\n"),
        };
        let size = serde_json::to_string(&entry).map(|s| s.len()).unwrap_or(0);
        if bytes + size > settings.context_max_bytes as usize {
            break;
        }
        bytes += size;
        kept.push(entry);
    }
    let truncated = kept.len() < total;
    Ok((kept, total, truncated))
}

fn deployments(search: &Connection, owner: &str, hub: &str) -> Result<Vec<NoteRef>, QueryError> {
    let mut stmt = search.prepare(
        "SELECT DISTINCT n.path, n.title, n.summary, e.resolved_path FROM notes n \
         JOIN edges e ON e.source = n.path \
         WHERE n.area = 'Deployments' AND e.resolved_path IS NOT NULL ORDER BY n.path",
    )?;
    let rows: Vec<(NoteRef, String)> = stmt
        .query_map([], |r| {
            Ok((
                NoteRef {
                    path: r.get(0)?,
                    title: r.get(1)?,
                    summary: r.get(2)?,
                },
                r.get(3)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut found: Vec<NoteRef> = Vec::new();
    for (note, target) in rows {
        if (target == hub || within(&target, owner)) && !found.iter().any(|f| f.path == note.path) {
            found.push(note);
        }
    }
    Ok(found)
}
