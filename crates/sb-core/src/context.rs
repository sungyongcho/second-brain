//! Bounded `context`: the owners of the Vault, or one owner's working set.
//!
//! Without an owner: every registered owner (its hub's folder) with its status, repositories,
//! running slices and note count, the pending proposals, the open followups of the session and
//! in total, and how current the index is.
//!
//! With an owner: its hub, running slices, open plans in `TODO.md` order, and by path and title its
//! notes, its most recent logs (at most `context_max_logs`) and the deployments that link into it,
//! with a summary of its persisted health. It names what there is and leaves the reading to
//! `pull_note`. Logs and notes fill the answer up to `context_max_bytes` of JSON, the newest logs
//! first and then the notes by path; `logs_truncated` and `notes_truncated` say when any was left
//! out. The rest is named whatever the limit.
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
    self, Followup, IndexStatus, QueryError, Settings, View, pending_proposals, resolve_owner,
    within, within_bounds,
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

/// A document an owner's context names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Named {
    pub path: String,
    pub title: String,
}

impl From<NoteRef> for Named {
    fn from(note: NoteRef) -> Named {
        Named {
            path: note.path,
            title: note.title,
        }
    }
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

/// `context` of one owner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OwnerContext {
    pub owner: String,
    pub hub: Hub,
    pub running_slices: Vec<RunningSlice>,
    pub plans: Vec<OpenPlan>,
    pub notes: Vec<Named>,
    pub notes_total: usize,
    pub notes_truncated: bool,
    /// The newest first.
    pub logs: Vec<Named>,
    pub logs_total: usize,
    pub logs_truncated: bool,
    pub deployments: Vec<Named>,
    pub health: HealthSummary,
    pub open_followups: FollowupCounts,
    #[serde(flatten)]
    pub index: IndexStatus,
}

/// The owner context rendered by `hook session-start`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HookContext {
    pub owner: String,
    pub hub: Hub,
    pub running_slices: Vec<RunningSlice>,
    pub plans: Vec<OpenPlan>,
    pub logs: Vec<NoteRef>,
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
    let _snapshot = view.read_snapshot()?;
    let Some(name) = owner else {
        let followups = view.live_followups(settings.followup_ttl_days, now)?;
        let owners = match (&view.search, view.index.index_ready) {
            (Some(search), true) => owners(search)?,
            _ => Vec::new(),
        };
        return Ok(Context::Overview(Overview {
            owners,
            pending_proposals: pending_proposals(view.state.as_ref())?,
            open_followups: followup_counts(&followups, session, None),
            index: view.index.clone(),
        }));
    };
    // SQLite's negative LIMIT returns all summaries so full context can report logs_total.
    let base = owner_base(view, settings, name, session, now, -1)?;
    let search = view.search()?;
    let (lo, hi) = within_bounds(&base.owner);
    let notes = refs_in(
        search,
        "SELECT path, title, summary FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +scope = ?3 AND +role = 'note' ORDER BY path",
        [&lo, &hi, &base.owner],
    )?;
    let named = |refs: Vec<NoteRef>| refs.into_iter().map(Named::from).collect::<Vec<_>>();
    let logs_total = base.logs.len();
    let deployments = named(deployments(search, &base.owner, &base.hub.path)?);
    let mut answer = OwnerContext {
        owner: base.owner,
        hub: base.hub,
        running_slices: base.running_slices,
        plans: base.plans,
        notes: Vec::new(),
        notes_total: notes.len(),
        notes_truncated: false,
        logs: Vec::new(),
        logs_total,
        logs_truncated: false,
        deployments,
        health: base.health,
        open_followups: base.open_followups,
        index: base.index,
    };
    let mut room = (settings.context_max_bytes as usize).saturating_sub(json_len(&answer));
    let mut fill = |all: Vec<NoteRef>, most: usize| -> Vec<Named> {
        let fits = |one: &Named| {
            let bytes = json_len(one) + 1;
            let fits = bytes <= room;
            room = if fits { room - bytes } else { 0 };
            fits
        };
        named(all).into_iter().take(most).take_while(fits).collect()
    };
    answer.logs = fill(base.logs, settings.context_max_logs as usize);
    answer.notes = fill(notes, usize::MAX);
    answer.logs_truncated = answer.logs.len() < logs_total;
    answer.notes_truncated = answer.notes.len() < answer.notes_total;
    Ok(Context::Owner(Box::new(answer)))
}

fn json_len(value: &impl Serialize) -> usize {
    serde_json::to_string(value).map_or(0, |text| text.len())
}

/// Owner context for `hook session-start`, with up to the smaller of `max_logs` and
/// `context_max_logs` recent log summaries.
pub fn hook_owner(
    view: &View,
    settings: &Settings,
    owner: &str,
    session: Option<&str>,
    now: f64,
    max_logs: usize,
) -> Result<HookContext, QueryError> {
    let _snapshot = view.read_snapshot()?;
    let cap = max_logs.min(settings.context_max_logs as usize);
    owner_base(view, settings, owner, session, now, cap as i64)
}

fn followup_counts(
    followups: &[Followup],
    session: Option<&str>,
    owner: Option<&str>,
) -> FollowupCounts {
    let mut counts = FollowupCounts {
        session: session.map(str::to_owned),
        for_session: 0,
        total: 0,
    };
    for followup in followups
        .iter()
        .filter(|f| owner.is_none_or(|o| within(&f.path, o)))
    {
        counts.total += 1;
        if Some(followup.session.as_str()) == session {
            counts.for_session += 1;
        }
    }
    counts
}

fn owner_base(
    view: &View,
    settings: &Settings,
    name: &str,
    session: Option<&str>,
    now: f64,
    log_limit: i64,
) -> Result<HookContext, QueryError> {
    let search = view.search()?;
    let owner = resolve_owner(search, name)?;
    let hub = hub(search, &owner)?;
    let slices = slices(search, &owner)?;
    let running_slices = running_of(&slices);
    let plans = plans(search, &owner, &slices)?;
    let (lo, hi) = within_bounds(&owner);
    let logs = refs_in(
        search,
        "SELECT path, title, summary FROM notes \
         WHERE path >= ?1 AND path < ?2 AND +scope = ?3 AND +role = 'log' \
         ORDER BY stem DESC, path DESC LIMIT ?4",
        rusqlite::params![lo, hi, owner, log_limit],
    )?;
    let followups = view.live_followups(settings.followup_ttl_days, now)?;
    let open_followups = followup_counts(&followups, session, Some(&owner));
    let health =
        health::report_with_followups(view, settings, Some(&owner), now, Some(&followups), false)?
            .summary(HEALTH_TOP);
    Ok(HookContext {
        owner,
        hub,
        running_slices,
        plans,
        logs,
        health,
        open_followups,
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
    params: impl rusqlite::Params,
) -> Result<Vec<NoteRef>, QueryError> {
    let mut stmt = search.prepare(sql)?;
    let rows = stmt.query_map(params, |r| {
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
        [lo.as_str(), hi.as_str(), owner],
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
