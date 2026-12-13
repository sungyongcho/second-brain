//! Paged, source-addressable facts and the unresolved queue, with search's eligibility rules.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use sb_core::documents::time::Date;
use sb_core::timeline::{self, Entry, State};
use sb_core::turn::CoreOptions;
use sb_core::view::{self, IndexStatus};
use sb_core::{evidence, session};
use serde::Serialize;

use crate::eligible::{self, Filters, IdSet, SYSTEM};
use crate::fuse::Fused;
use crate::query::{self, Query};
use crate::search::{SearchError, validate_filters};

pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 100;
pub const VIEWS: [&str; 3] = ["current", "timeline", "queue"];

pub struct Request {
    pub key: Option<String>,
    pub as_of: Option<Date>,
    pub view: String,
    pub filters: Filters,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Serialize)]
pub struct Page {
    pub as_of: String,
    pub view: String,
    pub results: Vec<Entry>,
    pub total: usize,
    pub next_offset: Option<usize>,
    pub unsearched: BTreeMap<String, usize>,
    #[serde(flatten)]
    pub index: IndexStatus,
}

pub(crate) fn effective_day(as_of: Option<Date>) -> Date {
    as_of.unwrap_or_else(|| Date::utc(session::now()))
}

pub fn lookup(opts: &CoreOptions, req: &Request) -> Result<Page, SearchError> {
    validate_filters(&req.filters)?;
    if !VIEWS.contains(&req.view.as_str()) {
        return Err(SearchError::InvalidRequest(
            "view must be current, timeline or queue".into(),
        ));
    }
    if !(1..=MAX_LIMIT).contains(&req.limit) {
        return Err(SearchError::InvalidRequest(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    if let Some(key) = &req.key
        && !evidence::valid_key(key)
    {
        return Err(SearchError::InvalidRequest("invalid evidence key".into()));
    }
    let day = effective_day(req.as_of);
    let live = view::open_live(opts)?;
    let _snapshot = live.read_snapshot()?;
    let conn = live.search()?;
    let eligible = eligible::eligible(conn, &req.filters)?;
    let mut hidden = 0;
    let rows = evidence::load_key(conn, req.key.as_deref())?
        .into_iter()
        .filter(|r| {
            if eligible.system.contains(r.note_id) {
                hidden += 1;
            }
            eligible.notes.contains(r.note_id)
        });
    let mut entries = timeline::classify(rows, day);
    entries.retain(|e| match req.view.as_str() {
        "queue" => e.state.pending(),
        "current" => e.state.active(),
        _ => true,
    });
    let total = entries.len();
    let end = req.offset.saturating_add(req.limit);
    let mut unsearched = BTreeMap::new();
    if eligible.system_excluded {
        unsearched.insert(SYSTEM.to_owned(), hidden);
    }
    Ok(Page {
        as_of: day.to_string(),
        view: req.view.clone(),
        results: entries
            .into_iter()
            .skip(req.offset)
            .take(req.limit)
            .collect(),
        total,
        next_offset: (end < total).then_some(end),
        unsearched,
        index: live.observed_index()?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hint {
    pub key: String,
    pub line: usize,
    pub state: State,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preview {
    pub as_of: String,
    pub total: usize,
    pub records: Vec<Hint>,
}

pub(crate) struct Signals {
    pub previews: BTreeMap<String, Preview>,
    pub current: Vec<(i64, String)>,
}

/// Words match property keys. Only the effective day and the eligible claims determine
/// state. Neither an extra RRF vote nor the preview cut can settle a disagreement.
pub(crate) fn signals(
    conn: &Connection,
    q: &Query,
    day: Date,
    eligible: &IdSet,
    candidates: &[Fused],
) -> rusqlite::Result<Signals> {
    let words: BTreeSet<_> = q.lower().into_iter().collect();
    let ids = IdSet::new(candidates.iter().map(|f| f.note_id).collect());
    let mut boost = BTreeSet::new();
    let mut previews = BTreeMap::new();
    let rows = evidence::related(conn, &ids.json, &eligible.json)?;
    let mut entries = timeline::classify(rows, day);
    let relevant: BTreeSet<_> = entries
        .iter()
        .map(|e| &e.record.key)
        .filter(|key| query::tokenize(key).iter().all(|part| words.contains(part)))
        .cloned()
        .collect();
    entries.sort_by_key(|e| !relevant.contains(&e.record.key));
    for entry in entries {
        let key = entry.record.key;
        if relevant.contains(&key) && entry.state.asserts_value() {
            boost.insert(entry.path.clone());
        }
        let preview = previews.entry(entry.path).or_insert_with(|| Preview {
            as_of: day.to_string(),
            total: 0,
            records: Vec::new(),
        });
        preview.total += 1;
        if preview.records.len() < 3 {
            preview.records.push(Hint {
                key,
                line: entry.line,
                state: entry.state,
            });
        }
    }
    let current = candidates
        .iter()
        .filter(|f| boost.contains(&f.path))
        .map(|f| (f.note_id, f.path.clone()))
        .collect();
    Ok(Signals { previews, current })
}
