//! Axis 2: the deterministic structural Markdown graph and Personalized PageRank.
//!
//! - Nodes: one `note` per indexed note and one `passage` per chunk.
//! - Edges, undirected and deduplicated: `contains` (note and each of its passages),
//!   `owned_by` (a note and its owner's hub) and body-only `references` (the passage holding a
//!   link and the note it resolves to: `place IS NULL AND resolved_path IS NOT NULL`, self links
//!   left out). Each edge is walked as two directed arcs.
//! - A query ranks over the subgraph its eligible notes induce: an arc counts only when both
//!   ends belong to eligible notes. The graph itself is loaded once per index identity
//!   (`vault_id`, `index_epoch`, `index_generation`); [`GraphCache`] holds a single entry, never
//!   one per scope.
//! - Seeds are positive reciprocal ranks of the top [`SEEDS`] lexical documents,
//!   `1 / (1 + rank)`, normalized to sum to 1 (raw `bm25()` is never a seed weight).
//! - Power iteration runs [`ITERATIONS`] times with [`DAMPING`]; the mass of dangling nodes goes
//!   back to the seeds.
//! - A breadth-first walk over document links, at most [`MAX_HOPS`] document hops from a seed,
//!   explains how a candidate was reached (`route`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension};
use sb_core::documents::place;
use serde::Serialize;

/// PPR damping factor.
pub const DAMPING: f64 = 0.85;
/// PPR power iterations.
pub const ITERATIONS: usize = 30;
/// How many lexical documents seed PPR.
pub const SEEDS: usize = 20;
/// The longest route, in document hops.
pub const MAX_HOPS: usize = 2;

/// The kind of an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeKind {
    Contains,
    OwnedBy,
    References,
}

/// The index state a graph was loaded from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Identity {
    pub vault_id: String,
    pub index_epoch: String,
    pub index_generation: String,
}

impl Identity {
    /// The identity of the index behind a connection.
    pub fn read(conn: &Connection) -> rusqlite::Result<Identity> {
        let meta = |key: &str| -> rusqlite::Result<String> {
            Ok(conn
                .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .optional()?
                .unwrap_or_default())
        };
        Ok(Identity {
            vault_id: meta("vault_id")?,
            index_epoch: meta("index_epoch")?,
            index_generation: meta("index_generation")?,
        })
    }
}

/// A note node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteNode {
    pub id: i64,
    pub path: String,
    pub revision: String,
}

/// A passage node: one chunk of a note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassageNode {
    pub note: usize,
    pub chunk_id: i64,
    pub start_line: i64,
    pub end_line: i64,
}

/// A link between two documents, with the document and line holding its evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DocLink {
    to: usize,
    holder: usize,
    line: i64,
    kind: EdgeKind,
}

/// One step of a route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RouteStep {
    pub path: String,
    pub revision: String,
    /// The line of the link this document holds on the route, else 1.
    pub line: i64,
}

/// The structural graph of one index state.
#[derive(Debug, Clone)]
pub struct Graph {
    pub identity: Identity,
    pub notes: Vec<NoteNode>,
    pub passages: Vec<PassageNode>,
    note_index: HashMap<i64, usize>,
    /// Undirected edges over node numbers (notes first, then passages), `a < b`.
    edges: Vec<(usize, usize, EdgeKind)>,
    /// Document links of each note, ordered by the neighbor's path.
    links: Vec<Vec<DocLink>>,
}

impl Graph {
    /// Loads the graph of every indexed note.
    pub fn load(conn: &Connection) -> rusqlite::Result<Graph> {
        let identity = Identity::read(conn)?;
        let mut notes = Vec::new();
        let mut note_index = HashMap::new();
        let mut by_path: HashMap<String, usize> = HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT id, path, revision FROM notes ORDER BY path")?;
            let rows = stmt.query_map([], |r| {
                Ok(NoteNode {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    revision: r.get(2)?,
                })
            })?;
            for row in rows {
                let node = row?;
                note_index.insert(node.id, notes.len());
                by_path.insert(node.path.clone(), notes.len());
                notes.push(node);
            }
        }
        let n = notes.len();
        let mut passages = Vec::new();
        let mut spans: Vec<Vec<usize>> = vec![Vec::new(); n];
        {
            let mut stmt = conn.prepare(
                "SELECT note_id, id, start_line, end_line FROM chunks ORDER BY note_id, ord",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (note_id, chunk_id, start_line, end_line) = row?;
                let Some(&note) = note_index.get(&note_id) else {
                    continue;
                };
                spans[note].push(passages.len());
                passages.push(PassageNode {
                    note,
                    chunk_id,
                    start_line,
                    end_line,
                });
            }
        }
        let mut edges: BTreeMap<(usize, usize), EdgeKind> = BTreeMap::new();
        let mut add = |a: usize, b: usize, kind: EdgeKind| {
            if a != b {
                edges.entry((a.min(b), a.max(b))).or_insert(kind);
            }
        };
        for (p, passage) in passages.iter().enumerate() {
            add(passage.note, n + p, EdgeKind::Contains);
        }
        let mut doc: BTreeMap<(usize, usize), DocLink> = BTreeMap::new();
        let mut link = |a: usize, b: usize, holder: usize, line: i64, kind: EdgeKind| {
            if a == b {
                return;
            }
            let key = (a.min(b), a.max(b));
            let better = |old: &DocLink| {
                (kind == EdgeKind::References && old.kind != EdgeKind::References)
                    || (kind == old.kind && (holder, line) < (old.holder, old.line))
            };
            if doc.get(&key).is_none_or(better) {
                doc.insert(
                    key,
                    DocLink {
                        to: 0,
                        holder,
                        line,
                        kind,
                    },
                );
            }
        };
        for (i, note) in notes.iter().enumerate() {
            let hub = place(&note.path).ok().and_then(|p| p.hub_path());
            if let Some(&h) = hub.as_ref().and_then(|h| by_path.get(h))
                && h != i
            {
                add(i, h, EdgeKind::OwnedBy);
                link(i, h, i, 1, EdgeKind::OwnedBy);
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT source, line, resolved_path FROM edges \
                 WHERE place IS NULL AND resolved_path IS NOT NULL AND resolved_path != source \
                 ORDER BY source, ordinal",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (source, line, target) = row?;
                let (Some(&s), Some(&t)) = (by_path.get(&source), by_path.get(&target)) else {
                    continue;
                };
                let holder = spans[s]
                    .iter()
                    .copied()
                    .find(|&p| passages[p].start_line <= line && line <= passages[p].end_line);
                if let Some(p) = holder {
                    add(n + p, t, EdgeKind::References);
                    link(s, t, s, line, EdgeKind::References);
                }
            }
        }
        let mut links: Vec<Vec<DocLink>> = vec![Vec::new(); n];
        for (&(a, b), l) in &doc {
            links[a].push(DocLink { to: b, ..*l });
            links[b].push(DocLink { to: a, ..*l });
        }
        for list in &mut links {
            list.sort_by(|x, y| notes[x.to].path.cmp(&notes[y.to].path));
        }
        Ok(Graph {
            identity,
            notes,
            passages,
            note_index,
            edges: edges.into_iter().map(|((a, b), k)| (a, b, k)).collect(),
            links,
        })
    }

    /// The node count (notes and passages).
    pub fn node_count(&self) -> usize {
        self.notes.len() + self.passages.len()
    }

    /// The undirected edge count.
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Edge counts by kind.
    pub fn edge_counts(&self) -> BTreeMap<EdgeKind, usize> {
        let mut out = BTreeMap::new();
        for (_, _, kind) in &self.edges {
            *out.entry(*kind).or_insert(0) += 1;
        }
        out
    }

    /// The note number of a note id.
    pub fn note_of(&self, id: i64) -> Option<usize> {
        self.note_index.get(&id).copied()
    }

    /// The eligibility mask of a set of note ids.
    pub fn mask(&self, ids: &crate::eligible::IdSet) -> Vec<bool> {
        self.notes.iter().map(|n| ids.contains(n.id)).collect()
    }

    fn active(&self, node: usize, eligible: &[bool]) -> bool {
        let n = self.notes.len();
        if node < n {
            eligible[node]
        } else {
            eligible[self.passages[node - n].note]
        }
    }

    /// Personalized PageRank over the subgraph of the eligible notes, from seed notes with
    /// positive weights. Returns the notes with a positive score, best first (`path ASC` on
    /// ties).
    pub fn rank(&self, seeds: &[(usize, f64)], eligible: &[bool]) -> Vec<(usize, f64)> {
        let total = self.node_count();
        let mut reset = vec![0.0f64; total];
        for &(note, weight) in seeds {
            if note < self.notes.len() && eligible[note] && weight > 0.0 {
                reset[note] += weight;
            }
        }
        let sum: f64 = reset.iter().sum();
        if sum <= 0.0 {
            return Vec::new();
        }
        for r in &mut reset {
            *r /= sum;
        }
        let mut arcs: Vec<(usize, usize)> = Vec::with_capacity(self.edges.len() * 2);
        let mut degree = vec![0usize; total];
        for &(a, b, _) in &self.edges {
            if self.active(a, eligible) && self.active(b, eligible) {
                arcs.push((a, b));
                arcs.push((b, a));
                degree[a] += 1;
                degree[b] += 1;
            }
        }
        let active: Vec<bool> = (0..total).map(|i| self.active(i, eligible)).collect();
        let mut scores = reset.clone();
        let mut incoming = vec![0.0f64; total];
        for _ in 0..ITERATIONS {
            incoming.iter_mut().for_each(|x| *x = 0.0);
            for &(o, t) in &arcs {
                incoming[t] += scores[o] / degree[o] as f64;
            }
            let dangling: f64 = (0..total)
                .filter(|&i| active[i] && degree[i] == 0)
                .map(|i| scores[i])
                .sum();
            for i in 0..total {
                scores[i] =
                    (1.0 - DAMPING) * reset[i] + DAMPING * (incoming[i] + dangling * reset[i]);
            }
        }
        let mut out: Vec<(usize, f64)> = (0..self.notes.len())
            .filter(|&i| eligible[i] && scores[i] > 0.0)
            .map(|i| (i, scores[i]))
            .collect();
        out.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| self.notes[a.0].path.cmp(&self.notes[b.0].path))
        });
        out
    }

    /// Routes from the seeds (in rank order) to every eligible note within [`MAX_HOPS`]
    /// document hops. Seeds themselves get no route.
    pub fn routes(&self, seeds: &[usize], eligible: &[bool]) -> HashMap<usize, Vec<RouteStep>> {
        let mut parent: HashMap<usize, Option<(usize, DocLink)>> = HashMap::new();
        let mut depth: HashMap<usize, usize> = HashMap::new();
        let mut queue = VecDeque::new();
        for &s in seeds {
            if s < self.notes.len() && eligible[s] && !parent.contains_key(&s) {
                parent.insert(s, None);
                depth.insert(s, 0);
                queue.push_back(s);
            }
        }
        while let Some(u) = queue.pop_front() {
            if depth[&u] >= MAX_HOPS {
                continue;
            }
            for l in &self.links[u] {
                if eligible[l.to] && !parent.contains_key(&l.to) {
                    parent.insert(l.to, Some((u, *l)));
                    depth.insert(l.to, depth[&u] + 1);
                    queue.push_back(l.to);
                }
            }
        }
        let mut out = HashMap::new();
        for (&target, p) in &parent {
            if p.is_none() {
                continue;
            }
            let mut chain = vec![target];
            let mut hops: Vec<DocLink> = Vec::new();
            let mut at = target;
            while let Some(Some((prev, l))) = parent.get(&at) {
                hops.push(*l);
                chain.push(*prev);
                at = *prev;
            }
            chain.reverse();
            hops.reverse();
            let mut lines: HashMap<usize, i64> = HashMap::new();
            for l in &hops {
                if l.kind == EdgeKind::References {
                    lines.entry(l.holder).or_insert(l.line);
                }
            }
            out.insert(
                target,
                chain
                    .iter()
                    .map(|&i| RouteStep {
                        path: self.notes[i].path.clone(),
                        revision: self.notes[i].revision.clone(),
                        line: lines.get(&i).copied().unwrap_or(1),
                    })
                    .collect(),
            );
        }
        out
    }
}

/// Positive reciprocal-rank seed weights of ranked notes: `1 / (1 + rank)` for 1-based ranks
/// of the first [`SEEDS`], normalized to sum to 1.
pub fn seed_weights(ranked: &[usize]) -> Vec<(usize, f64)> {
    let raw: Vec<(usize, f64)> = ranked
        .iter()
        .take(SEEDS)
        .enumerate()
        .map(|(i, &note)| (note, 1.0 / (1.0 + (i + 1) as f64)))
        .collect();
    let sum: f64 = raw.iter().map(|(_, w)| w).sum();
    raw.into_iter().map(|(n, w)| (n, w / sum)).collect()
}

/// A single-entry cache of the graph of the current index state.
#[derive(Debug, Default)]
pub struct GraphCache {
    slot: Mutex<Option<Arc<Graph>>>,
}

impl GraphCache {
    pub fn new() -> GraphCache {
        GraphCache::default()
    }

    /// The graph of the index behind `conn`, and whether it came from the cache.
    pub fn get(&self, conn: &Connection) -> rusqlite::Result<(Arc<Graph>, bool)> {
        let identity = Identity::read(conn)?;
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(graph) = slot.as_ref()
            && graph.identity == identity
        {
            return Ok((Arc::clone(graph), true));
        }
        let graph = Arc::new(Graph::load(conn)?);
        *slot = Some(Arc::clone(&graph));
        Ok((graph, false))
    }
}

/// Graph counts for `status` and `health`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GraphSummary {
    pub nodes: usize,
    pub edges: usize,
    /// Notes with no body link to or from another document (hubs, rules, `Accounts/` and
    /// `Life/` excepted), as `health` counts them.
    pub orphan_notes: usize,
    /// Links that resolve to no document.
    pub broken_links: usize,
}

/// The graph counts of the whole index.
pub fn summary(conn: &Connection) -> rusqlite::Result<GraphSummary> {
    let graph = Graph::load(conn)?;
    let count = |sql: &str| -> rusqlite::Result<usize> {
        conn.query_row(sql, [], |r| r.get::<_, i64>(0))
            .map(|n| n as usize)
    };
    Ok(GraphSummary {
        nodes: graph.node_count(),
        edges: graph.edge_count(),
        orphan_notes: count(
            "SELECT count(*) FROM notes n \
             WHERE n.role NOT IN ('hub', 'rules') AND n.area NOT IN ('Accounts', 'Life') \
               AND NOT EXISTS (SELECT 1 FROM edges e \
                    WHERE e.place IS NULL AND e.resolved_path IS NOT NULL \
                      AND e.resolved_path != e.source \
                      AND (e.source = n.path OR e.resolved_path = n.path))",
        )?,
        broken_links: count("SELECT count(*) FROM edges WHERE reason IS NOT NULL")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_are_positive_and_normalized() {
        let seeds = seed_weights(&(0..30).collect::<Vec<_>>());
        assert_eq!(seeds.len(), SEEDS);
        assert!(seeds.iter().all(|(_, w)| *w > 0.0));
        assert!((seeds.iter().map(|(_, w)| w).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(seeds[0].1 > seeds[1].1);
        assert!((seeds[0].1 / seeds[1].1 - 1.5).abs() < 1e-12);
    }
}
