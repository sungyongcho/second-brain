//! Stage 1, `search_vault`: the 3-axis hybrid pipeline over one read snapshot, returning
//! compact previews: metadata and, on the top five hits, a bounded winning-chunk
//! excerpt of at most 320 Unicode scalar values plus an optional ellipsis.
//!
//! 1. Normalize the query; a query with no token returns no result.
//! 2. Compute the eligible set once ([`crate::eligible`]).
//! 3. Run the lexical lanes (Axis 1) and fuse them into the lexical ranking that seeds PPR.
//! 4. Rank the structural graph from the top lexical documents (Axis 2) and route the
//!    expanded candidates.
//! 5. Score the eligible chunks' vectors when a query vector is supplied (Axis 3).
//! 6. Fuse the candidates, add a bounded current-state signal, then diversify and build previews.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use sb_core::documents::time::Date;
use serde::Serialize;

use crate::eligible::{self, Eligible, Filters, IdSet, SYSTEM};
use crate::evidence;
use crate::fuse::{self, Fused, Lane};
use crate::graph::{self, Graph, GraphCache, RouteStep};
use crate::lexical::{self, LaneHit};
use crate::query::{self, Query};

/// The default number of results.
pub const DEFAULT_LIMIT: usize = 5;
/// The most results one search returns.
pub const MAX_LIMIT: usize = 12;
/// The most outbound links a preview names.
pub const OUTBOUND_LINKS: usize = 3;
/// The number of top hits that carry an excerpt.
pub const EXCERPT_HITS: usize = 5;
/// The most documents a search names that the index cannot hold.
pub const UNINDEXED_SHOWN: usize = 5;
/// The most Unicode scalar values in an excerpt before its ellipsis.
pub const MAX_EXCERPT_CHARS: usize = 320;

/// The values the `area` filter takes: every layout area, and `root` for the Vault's top level.
pub fn area_names() -> Vec<&'static str> {
    sb_core::documents::Area::ALL
        .iter()
        .map(|a| a.as_str())
        .chain(["root"])
        .collect()
}

/// The values the `role` filter takes: every document role.
pub fn role_names() -> Vec<&'static str> {
    sb_core::documents::Role::ALL
        .iter()
        .map(|r| r.as_str())
        .collect()
}

/// Why a search or a pull failed.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error(transparent)]
    Query(#[from] sb_core::view::QueryError),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Unreadable(String),
}

impl From<rusqlite::Error> for SearchError {
    fn from(e: rusqlite::Error) -> SearchError {
        SearchError::Query(e.into())
    }
}

impl From<sb_core::storage::StorageError> for SearchError {
    fn from(e: sb_core::storage::StorageError) -> SearchError {
        SearchError::Query(e.into())
    }
}

impl SearchError {
    pub fn code(&self) -> &'static str {
        match self {
            SearchError::Query(e) => e.code(),
            SearchError::InvalidRequest(_) => "invalid_request",
            SearchError::Unreadable(_) => "unreadable",
        }
    }
}

/// A search request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRequest {
    pub query: String,
    pub as_of: Option<Date>,
    pub filters: Filters,
    pub limit: usize,
}

impl SearchRequest {
    pub fn new(query: &str) -> SearchRequest {
        SearchRequest {
            query: query.to_owned(),
            as_of: None,
            filters: Filters::default(),
            limit: DEFAULT_LIMIT,
        }
    }
}

/// A span of a note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Section {
    pub breadcrumb: String,
    pub start_line: i64,
    pub end_line: i64,
}

/// One preview.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hit {
    pub path: String,
    pub revision: String,
    pub title: String,
    pub role: String,
    pub area: String,
    pub scope: String,
    pub standing: String,
    /// The day in the document's file name: it is a record of that day, not of the present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dated: Option<String>,
    pub verified_at: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<evidence::Preview>,
    pub best_section: Option<Section>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    pub score: f64,
    pub route: Vec<RouteStep>,
    pub outbound_links: Vec<String>,
    /// The 1-based rank of the document in each lane that holds it (not serialized).
    #[serde(skip)]
    pub lanes: BTreeMap<Lane, usize>,
}

/// Measurements of one search (not serialized).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub eligible: usize,
    pub graph_cached: bool,
    pub graph_load: Duration,
    pub graph_rank: Duration,
    pub vector_rows: usize,
    /// The lexical documents that seeded PPR, best first.
    pub seeds: Vec<String>,
}

/// The answer of a search.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchResponse {
    /// The day this search ranked by, `YYYY-MM-DD`: the request's `as_of`, else today in UTC.
    /// Every dated hint in `results` was judged on it.
    pub as_of: String,
    pub results: Vec<Hit>,
    /// Matching documents left out by default, by area (`System`).
    pub unsearched: BTreeMap<String, usize>,
    /// Whether the vector lane compared at least one eligible stored vector with the query
    /// vector. A stored vector of another dimension is not one.
    pub vectors_used: bool,
    pub index_stale: bool,
    /// Set when no searched document holds every word of the query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<Partial>,
    /// Documents in the searched scope that the index cannot hold, such as a note whose
    /// frontmatter broke: no search finds them, and `health` says what is wrong. At most
    /// [`UNINDEXED_SHOWN`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unindexed: Vec<String>,
    #[serde(skip)]
    pub stats: Stats,
}

/// The sign of a weak answer: the results hold some of the query's words only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Partial {
    pub detail: &'static str,
    /// The words no searched document holds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<String>,
}

/// What a ranking may use beyond `search.sqlite`.
#[derive(Default)]
pub struct RankContext<'a> {
    /// The graph cache; without one the graph is loaded for this query alone.
    pub graph: Option<&'a GraphCache>,
    /// The query vector and store of Axis 3.
    #[cfg(feature = "embed")]
    pub vectors: Option<crate::vectors::VectorQuery<'a>>,
}

impl<'a> RankContext<'a> {
    /// A context with a graph cache and no vector lane.
    pub fn with_graph(graph: &'a GraphCache) -> RankContext<'a> {
        RankContext {
            graph: Some(graph),
            #[cfg(feature = "embed")]
            vectors: None,
        }
    }
}

fn validate(req: &SearchRequest) -> Result<(), SearchError> {
    if !(1..=MAX_LIMIT).contains(&req.limit) {
        return Err(SearchError::InvalidRequest(format!(
            "limit must be between 1 and {MAX_LIMIT}, not {}",
            req.limit
        )));
    }
    validate_filters(&req.filters)
}

pub(crate) fn validate_filters(filters: &Filters) -> Result<(), SearchError> {
    if let Some(scope) = &filters.scope {
        let scope = eligible::clean_scope(Some(scope))
            .ok_or_else(|| SearchError::InvalidRequest("scope must name a Vault path".into()))?;
        sb_core::documents::check_syntax(&scope)
            .map_err(|e| SearchError::InvalidRequest(e.to_string()))?;
    }
    // A filter value no document can carry is an input error, never an empty answer.
    for (name, value, allowed) in [
        ("area", &filters.area, area_names()),
        ("role", &filters.role, role_names()),
    ] {
        if let Some(value) = value.as_deref()
            && !allowed.contains(&value.trim())
        {
            return Err(SearchError::InvalidRequest(format!(
                "{name} must be one of {}, not {value:?}",
                allowed.join(", ")
            )));
        }
    }
    Ok(())
}

fn docs(hits: &[LaneHit]) -> Vec<(i64, String)> {
    hits.iter().map(|h| (h.note_id, h.path.clone())).collect()
}

/// Ranks a request over the index behind `conn`, inside one read transaction.
pub fn rank(
    conn: &Connection,
    req: &SearchRequest,
    ctx: &RankContext<'_>,
) -> Result<SearchResponse, SearchError> {
    validate(req)?;
    let day = evidence::effective_day(req.as_of);
    let q = query::normalize(&req.query);
    // Live searches hold the snapshot through the freshness check, too.
    let _snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let eligible = eligible::eligible(conn, &req.filters)?;
    let mut stats = Stats {
        eligible: eligible.notes.ids.len(),
        ..Stats::default()
    };
    let unsearched = unsearched(conn, &q, &eligible)?;
    let unindexed = unindexed(conn, &req.filters)?;
    if q.is_empty() {
        return Ok(SearchResponse {
            as_of: day.to_string(),
            results: Vec::new(),
            unsearched,
            vectors_used: false,
            index_stale: false,
            partial: None,
            unindexed,
            stats,
        });
    }
    let lanes = lexical::lanes(conn, &q, &eligible.notes, req.limit)?;
    let covered = lexical::coverage(conn, &q, &eligible.notes)?;
    let partial = (!covered.complete).then_some(Partial {
        detail: "No searched document holds every word of the query, so these results match it in \
                 part: read them before relying on one, and take a gap for possible.",
        absent: covered.absent,
    });
    let mut chunk_of: HashMap<(Lane, i64), i64> = HashMap::new();
    let mut lists: Vec<(Lane, Vec<(i64, String)>)> = Vec::new();
    for (lane, hits) in [
        (Lane::Notes, &lanes.notes),
        (Lane::Chunks, &lanes.chunks),
        (Lane::Prefix, &lanes.prefix),
        (Lane::Exact, &lanes.exact),
    ] {
        for h in hits {
            if let Some(c) = h.chunk_id {
                chunk_of.insert((lane, h.note_id), c);
            }
        }
        lists.push((lane, docs(hits)));
    }
    let lexical = fuse::fuse(&lists);
    // Axis 2.
    let mut routes: HashMap<i64, Vec<RouteStep>> = HashMap::new();
    if !lexical.is_empty() {
        let started = Instant::now();
        let (graph, cached) = match ctx.graph {
            Some(cache) => cache.get(conn)?,
            None => (std::sync::Arc::new(Graph::load(conn)?), false),
        };
        stats.graph_load = started.elapsed();
        stats.graph_cached = cached;
        let started = Instant::now();
        let mask = graph.mask(&eligible.notes);
        let seeds: Vec<usize> = lexical
            .iter()
            .filter_map(|f| graph.note_of(f.note_id))
            .take(graph::SEEDS)
            .collect();
        stats.seeds = seeds.iter().map(|&s| graph.notes[s].path.clone()).collect();
        let ranked = graph.rank(&graph::seed_weights(&seeds), &mask);
        for (note, steps) in graph.routes(&seeds, &mask) {
            routes.insert(graph.notes[note].id, steps);
        }
        stats.graph_rank = started.elapsed();
        // PPR mass also flows through passage nodes and long chains; a note the lexical lanes
        // did not find enters only with a route of at most `MAX_HOPS` document hops, so every
        // graph-only hit can show why it was reached.
        let found: std::collections::HashSet<i64> = lexical.iter().map(|f| f.note_id).collect();
        lists.push((
            Lane::Ppr,
            ranked
                .iter()
                .filter(|(n, _)| {
                    let id = graph.notes[*n].id;
                    found.contains(&id) || routes.contains_key(&id)
                })
                .take(lexical::DEPTH)
                .map(|(n, _)| (graph.notes[*n].id, graph.notes[*n].path.clone()))
                .collect(),
        ));
    }
    // Axis 3.
    #[cfg(feature = "embed")]
    let vectors_used = match &ctx.vectors {
        Some(vq) => match crate::vectors::vector_lane(conn, vq, &eligible.notes) {
            Ok(found) => {
                stats.vector_rows = found.rows_loaded;
                for h in &found.hits {
                    if let Some(c) = h.chunk_id {
                        chunk_of.insert((Lane::Vec, h.note_id), c);
                    }
                }
                if !found.hits.is_empty() {
                    lists.push((Lane::Vec, docs(&found.hits)));
                }
                found.scored > 0
            }
            Err(_) => false,
        },
        None => false,
    };
    #[cfg(not(feature = "embed"))]
    let vectors_used = false;
    let mut fused = fuse::fuse(&lists);
    let mut signals = evidence::signals(conn, &q, day, &eligible.notes, &fused)?;
    if !signals.current.is_empty() {
        lists.push((Lane::Current, signals.current));
        fused = fuse::fuse(&lists);
    }
    let dated = if eligible::asks_for_records(&req.filters) {
        usize::MAX
    } else {
        fuse::DATED_SLOTS
    };
    let fused = fuse::diversify(fused, req.limit, dated);
    let mut results = Vec::with_capacity(fused.len());
    for (rank, f) in fused.iter().enumerate() {
        let mut hit = preview(
            conn,
            f,
            &chunk_of,
            &routes,
            &eligible.notes,
            rank < EXCERPT_HITS,
        )?;
        hit.evidence = signals.previews.remove(&f.path);
        results.push(hit);
    }
    Ok(SearchResponse {
        as_of: day.to_string(),
        results,
        unsearched,
        vectors_used,
        index_stale: false,
        partial,
        unindexed,
        stats,
    })
}

/// The documents the last walk found and the judge kept out of the index, as far as the request's
/// filters would have searched them.
fn unindexed(conn: &Connection, filters: &Filters) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT r.key FROM meta m, json_each(m.value, '$.rejected') r \
         WHERE m.key = 'survey_json' ORDER BY r.key",
    )?;
    let mut out = Vec::new();
    for path in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let path = path?;
        if eligible::admits(filters, &path) {
            out.push(path);
            if out.len() == UNINDEXED_SHOWN {
                break;
            }
        }
    }
    Ok(out)
}

fn unsearched(
    conn: &Connection,
    q: &Query,
    eligible: &Eligible,
) -> Result<BTreeMap<String, usize>, SearchError> {
    let mut out = BTreeMap::new();
    if eligible.system_excluded {
        out.insert(
            SYSTEM.to_owned(),
            lexical::match_count(conn, q, &eligible.system)?,
        );
    }
    Ok(out)
}

fn section_of(
    conn: &Connection,
    chunk: i64,
    include_text: bool,
) -> rusqlite::Result<Option<(Section, String)>> {
    conn.query_row(
        "SELECT breadcrumb, start_line, end_line, CASE WHEN ?2 THEN text ELSE '' END \
         FROM chunks WHERE id = ?1",
        params![chunk, include_text],
        |r| {
            Ok((
                Section {
                    breadcrumb: r.get(0)?,
                    start_line: r.get(1)?,
                    end_line: r.get(2)?,
                },
                r.get(3)?,
            ))
        },
    )
    .optional()
}

/// The lead chunk of a note: `ord = 1`, else its first chunk.
fn lead_section(
    conn: &Connection,
    note: i64,
    include_text: bool,
) -> rusqlite::Result<Option<(Section, String)>> {
    conn.query_row(
        "SELECT breadcrumb, start_line, end_line, CASE WHEN ?2 THEN text ELSE '' END \
         FROM chunks WHERE note_id = ?1 ORDER BY ord = 1 DESC, ord LIMIT 1",
        params![note, include_text],
        |r| {
            Ok((
                Section {
                    breadcrumb: r.get(0)?,
                    start_line: r.get(1)?,
                    end_line: r.get(2)?,
                },
                r.get(3)?,
            ))
        },
    )
    .optional()
}

fn clean_excerpt(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut start = 0;
    let mut end = lines.len();
    while start < end && lines[start].trim().is_empty() {
        start += 1;
    }
    while end > start && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let mut kept = Vec::with_capacity(end - start);
    let mut blank = false;
    for line in &lines[start..end] {
        if line.trim().is_empty() {
            if blank {
                continue;
            }
            blank = true;
            kept.push("");
        } else {
            blank = false;
            kept.push(*line);
        }
    }
    let cleaned = kept.join("\n");
    if cleaned.is_empty() {
        return None;
    }
    Some(cap_excerpt(&cleaned))
}

fn cap_excerpt(text: &str) -> String {
    if text.chars().count() <= MAX_EXCERPT_CHARS {
        return text.to_owned();
    }
    let byte_cap = text
        .char_indices()
        .nth(MAX_EXCERPT_CHARS)
        .map_or(text.len(), |(i, _)| i);
    let prefix = &text[..byte_cap];
    let mut cut = byte_cap;
    if let Some((at, _)) = prefix
        .char_indices()
        .rev()
        .take(80)
        .find(|(_, c)| c.is_whitespace())
        && at > 0
    {
        cut = at;
    }
    let mut out = prefix[..cut].trim_end().to_owned();
    if out.is_empty() {
        out = prefix.trim_end().to_owned();
    }
    out.push('…');
    out
}

/// Up to [`OUTBOUND_LINKS`] distinct eligible documents a note links to, in link order.
pub fn outbound_links(
    conn: &Connection,
    path: &str,
    eligible: &IdSet,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT e.resolved_path FROM edges e JOIN notes t ON t.path = e.resolved_path \
         WHERE e.source = ?1 AND e.resolved_path != e.source \
           AND t.id IN (SELECT value FROM json_each(?2)) \
         GROUP BY e.resolved_path ORDER BY min(e.ordinal) LIMIT ?3",
    )?;
    stmt.query_map(params![path, eligible.json, OUTBOUND_LINKS as i64], |r| {
        r.get(0)
    })?
    .collect()
}

fn preview(
    conn: &Connection,
    f: &Fused,
    chunk_of: &HashMap<(Lane, i64), i64>,
    routes: &HashMap<i64, Vec<RouteStep>>,
    eligible: &IdSet,
    with_excerpt: bool,
) -> Result<Hit, SearchError> {
    let mut hit = conn.query_row(
        "SELECT path, revision, title, role, area, scope, standing, verified_at, summary \
         FROM notes WHERE id = ?1",
        [f.note_id],
        |r| {
            Ok(Hit {
                path: r.get(0)?,
                revision: r.get(1)?,
                title: r.get(2)?,
                role: r.get(3)?,
                area: r.get(4)?,
                scope: r.get(5)?,
                standing: r.get(6)?,
                dated: fuse::file_date(&f.path).map(str::to_owned),
                verified_at: r.get(7)?,
                summary: r.get(8)?,
                evidence: None,
                best_section: None,
                excerpt: None,
                score: (f.score * 1e6).round() / 1e6,
                route: Vec::new(),
                outbound_links: Vec::new(),
                lanes: f.ranks.clone(),
            })
        },
    )?;
    let chunk = [Lane::Chunks, Lane::Prefix, Lane::Exact, Lane::Vec]
        .iter()
        .find_map(|lane| chunk_of.get(&(*lane, f.note_id)).copied());
    let winning = match chunk {
        Some(c) => section_of(conn, c, with_excerpt)?,
        None => lead_section(conn, f.note_id, with_excerpt)?,
    };
    if let Some((section, text)) = winning {
        hit.best_section = Some(section);
        if with_excerpt {
            hit.excerpt = clean_excerpt(&text);
        }
    }
    hit.route = routes.get(&f.note_id).cloned().unwrap_or_default();
    hit.outbound_links = outbound_links(conn, &hit.path, eligible)?;
    Ok(hit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_trim_and_collapse_blank_lines() {
        assert_eq!(
            clean_excerpt("\n\nAlpha\n\n\n\nBeta\n\n"),
            Some("Alpha\n\nBeta".to_owned())
        );
        assert_eq!(clean_excerpt(" \n\t\n"), None);
    }

    #[test]
    fn excerpts_cap_scalar_values_and_end_with_an_ellipsis() {
        let exact = "a".repeat(MAX_EXCERPT_CHARS);
        assert_eq!(clean_excerpt(&exact), Some(exact));
        let long = format!("{}{}", "a".repeat(MAX_EXCERPT_CHARS), "b".repeat(20));
        let excerpt = clean_excerpt(&long).unwrap();
        assert!(excerpt.ends_with('…'));
        assert_eq!(excerpt.chars().count(), MAX_EXCERPT_CHARS + 1);

        let unicode = format!(
            "{}{}{}",
            "a".repeat(MAX_EXCERPT_CHARS - 2),
            '\u{10348}',
            "bbbb"
        );
        let excerpt = clean_excerpt(&unicode).unwrap();
        assert!(excerpt.ends_with('…'));
        assert!(excerpt.chars().count() <= MAX_EXCERPT_CHARS + 1);
        assert!(std::str::from_utf8(excerpt.as_bytes()).is_ok());
    }

    #[test]
    fn excerpts_prefer_a_nearby_whitespace_boundary() {
        let long = format!("{} {}", "word ".repeat(70), "tail".repeat(100));
        let excerpt = clean_excerpt(&long).unwrap();
        assert!(excerpt.ends_with('…'));
        assert!(!excerpt.trim_end_matches('…').ends_with("wor"));
        assert!(excerpt.chars().count() <= MAX_EXCERPT_CHARS + 1);
    }
}
