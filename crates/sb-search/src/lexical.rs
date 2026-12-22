//! Axis 1: the multi-lane FTS5 BM25 lexical lanes over the eligible set.
//!
//! - Lane 1A `notes` and `chunks`: quoted Porter terms with explicit `bm25()` column weights
//!   ([`NOTES_WEIGHTS`], [`CHUNKS_WEIGHTS`]).
//! - Lane 1B `prefix`: the same with a trailing `*` on ASCII tokens of at least 3 characters and
//!   non-ASCII tokens of at least 2 scalar values, over both FTS tables.
//! - Lane 1C `exact`: unstemmed, case-insensitive bounded literals over `notes.path`,
//!   `notes.stem`, `notes.title` and chunk text, telling Porter-conflated pairs apart (`organ`
//!   and `organization`, `foo-bar` and `foo bar`).
//!
//! Each FTS lane runs AND first and falls back to OR when AND finds fewer documents than the
//! search limit (AND hits first, OR hits after). Chunk hits collapse to the best chunk per note
//! before a lane is cut to [`DEPTH`] documents. Every lane orders `score` best first, then
//! `path ASC`.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use crate::eligible::IdSet;
use crate::query::{Combine, Query, contains_bounded};

/// Candidate depth of every lane, in distinct documents.
pub const DEPTH: usize = 50;
/// `bm25()` weights of `notes_fts`: title, summary, path, aliases_text, tags_text.
pub const NOTES_WEIGHTS: [f64; 5] = [10.0, 4.0, 6.0, 8.0, 5.0];
/// `bm25()` weights of `chunks_fts`: breadcrumb, text.
pub const CHUNKS_WEIGHTS: [f64; 2] = [6.0, 1.0];
/// The most documents the exact lane verifies literally.
pub const EXACT_CANDIDATES: usize = 500;
/// Exact-lane credit of a literal in a note's path, stem or title.
const EXACT_META: f64 = 3.0;
/// Exact-lane credit of a literal in a chunk.
const EXACT_TEXT: f64 = 1.0;
/// Multiplier of the whole-phrase literal.
const EXACT_PHRASE: f64 = 2.0;

/// One document a lane ranks.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneHit {
    pub note_id: i64,
    pub path: String,
    /// The best chunk, for chunk-level lanes.
    pub chunk_id: Option<i64>,
    /// The lane's own score: `bm25()` (lower is better) for FTS lanes, credit for `exact`.
    pub score: f64,
}

/// The four lexical lanes of one query.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lanes {
    pub notes: Vec<LaneHit>,
    pub chunks: Vec<LaneHit>,
    pub prefix: Vec<LaneHit>,
    pub exact: Vec<LaneHit>,
}

fn notes_sql() -> String {
    let [a, b, c, d, e] = NOTES_WEIGHTS;
    format!(
        "SELECT n.id, n.path, bm25(notes_fts, {a:.1}, {b:.1}, {c:.1}, {d:.1}, {e:.1}) AS s \
         FROM notes_fts JOIN notes n ON n.id = notes_fts.rowid \
         WHERE notes_fts MATCH ?1 AND n.id IN (SELECT value FROM json_each(?2)) \
         ORDER BY s, n.path LIMIT {DEPTH}"
    )
}

fn chunks_sql() -> String {
    let [a, b] = CHUNKS_WEIGHTS;
    format!(
        "SELECT c.note_id, n.path, c.id, bm25(chunks_fts, {a:.1}, {b:.1}) AS s \
         FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid \
         JOIN notes n ON n.id = c.note_id \
         WHERE chunks_fts MATCH ?1 AND c.note_id IN (SELECT value FROM json_each(?2)) \
         ORDER BY s, n.path, c.ord"
    )
}

/// `notes_fts` hits of an expression.
fn notes_fts(conn: &Connection, expr: &str, ids: &IdSet) -> rusqlite::Result<Vec<LaneHit>> {
    let mut stmt = conn.prepare(&notes_sql())?;
    let rows = stmt.query_map(params![expr, ids.json], |r| {
        Ok(LaneHit {
            note_id: r.get(0)?,
            path: r.get(1)?,
            chunk_id: None,
            score: r.get(2)?,
        })
    })?;
    rows.collect()
}

/// `chunks_fts` hits of an expression, collapsed to the best chunk per note, cut to `depth`.
fn chunks_fts(
    conn: &Connection,
    expr: &str,
    ids: &IdSet,
    depth: usize,
) -> rusqlite::Result<Vec<LaneHit>> {
    let mut stmt = conn.prepare(&chunks_sql())?;
    let rows = stmt.query_map(params![expr, ids.json], |r| {
        Ok(LaneHit {
            note_id: r.get(0)?,
            path: r.get(1)?,
            chunk_id: Some(r.get(2)?),
            score: r.get(3)?,
        })
    })?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in rows {
        let hit = row?;
        if seen.insert(hit.note_id) {
            out.push(hit);
            if out.len() == depth {
                break;
            }
        }
    }
    Ok(out)
}

/// Appends the hits of `more` whose note is not yet in `hits`, up to [`DEPTH`].
fn extend_unseen(hits: &mut Vec<LaneHit>, more: Vec<LaneHit>) {
    let mut seen: BTreeSet<i64> = hits.iter().map(|h| h.note_id).collect();
    for hit in more {
        if hits.len() >= DEPTH {
            break;
        }
        if seen.insert(hit.note_id) {
            hits.push(hit);
        }
    }
}

/// Runs a lane AND first, falling back to OR when AND finds fewer than `limit` documents.
fn and_then_or(
    q: &Query,
    limit: usize,
    expr: impl Fn(&Query, Combine) -> Option<String>,
    run: impl Fn(&str) -> rusqlite::Result<Vec<LaneHit>>,
) -> rusqlite::Result<Vec<LaneHit>> {
    let Some(and) = expr(q, Combine::And) else {
        return Ok(Vec::new());
    };
    let mut hits = run(&and)?;
    if hits.len() < limit
        && q.tokens.len() > 1
        && let Some(or) = expr(q, Combine::Or)
    {
        extend_unseen(&mut hits, run(&or)?);
    }
    Ok(hits)
}

/// Merges two ranked lists of one lane by rank: each note at its best rank in either list
/// (ties `path ASC`), keeping the chunk of the chunk list.
fn merge_by_rank(notes: Vec<LaneHit>, chunks: Vec<LaneHit>) -> Vec<LaneHit> {
    let mut best: BTreeMap<i64, (usize, LaneHit)> = BTreeMap::new();
    for (rank, hit) in notes.into_iter().enumerate() {
        best.entry(hit.note_id).or_insert((rank, hit));
    }
    for (rank, hit) in chunks.into_iter().enumerate() {
        match best.get_mut(&hit.note_id) {
            Some((r, kept)) => {
                *r = (*r).min(rank);
                kept.chunk_id = hit.chunk_id;
            }
            None => {
                best.insert(hit.note_id, (rank, hit));
            }
        }
    }
    let mut out: Vec<(usize, LaneHit)> = best.into_values().collect();
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
    out.into_iter().take(DEPTH).map(|(_, h)| h).collect()
}

/// The notes any FTS table matches with the OR form of `expr`, restricted to `ids`.
pub fn matching_notes(
    conn: &Connection,
    q: &Query,
    ids: &IdSet,
    expr: impl Fn(&Query, Combine) -> Option<String>,
    cap: usize,
) -> rusqlite::Result<Vec<i64>> {
    let Some(or) = expr(q, Combine::Or) else {
        return Ok(Vec::new());
    };
    let mut found: Vec<i64> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stmt = conn.prepare(
        "SELECT n.id FROM notes_fts JOIN notes n ON n.id = notes_fts.rowid \
         WHERE notes_fts MATCH ?1 AND n.id IN (SELECT value FROM json_each(?2)) \
         ORDER BY bm25(notes_fts), n.path",
    )?;
    for id in stmt.query_map(params![or, ids.json], |r| r.get::<_, i64>(0))? {
        let id = id?;
        if seen.insert(id) {
            found.push(id);
        }
    }
    for hit in chunks_fts(conn, &or, ids, cap)? {
        if seen.insert(hit.note_id) {
            found.push(hit.note_id);
        }
    }
    found.truncate(cap);
    Ok(found)
}

struct ExactNote {
    path: String,
    stem: String,
    title: String,
}

/// Lane 1C over the notes the FTS tables match.
fn exact_lane(conn: &Connection, q: &Query, ids: &IdSet) -> rusqlite::Result<Vec<LaneHit>> {
    let mut needles: Vec<(String, f64)> = q.lower().into_iter().map(|t| (t, 1.0)).collect();
    if let Some(phrase) = q.phrase() {
        needles.push((phrase, EXACT_PHRASE));
    }
    let candidates = matching_notes(conn, q, ids, Query::exact, EXACT_CANDIDATES)?;
    let mut note_stmt = conn.prepare("SELECT path, stem, title FROM notes WHERE id = ?1")?;
    let mut chunk_stmt =
        conn.prepare("SELECT id, text FROM chunks WHERE note_id = ?1 ORDER BY ord")?;
    let mut hits = Vec::new();
    for id in candidates {
        let note = note_stmt.query_row([id], |r| {
            Ok(ExactNote {
                path: r.get(0)?,
                stem: r.get(1)?,
                title: r.get(2)?,
            })
        })?;
        let meta = [
            note.path.to_lowercase(),
            note.stem.to_lowercase(),
            note.title.to_lowercase(),
        ];
        let chunks: Vec<(i64, String)> = chunk_stmt
            .query_map([id], |r| {
                Ok((r.get(0)?, r.get::<_, String>(1)?.to_lowercase()))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut score = 0.0;
        let mut per_chunk: Vec<usize> = vec![0; chunks.len()];
        for (needle, weight) in &needles {
            let in_meta = meta.iter().any(|m| contains_bounded(m, needle));
            let mut in_text = false;
            for (i, (_, text)) in chunks.iter().enumerate() {
                if contains_bounded(text, needle) {
                    per_chunk[i] += 1;
                    in_text = true;
                }
            }
            if in_meta {
                score += EXACT_META * weight;
            } else if in_text {
                score += EXACT_TEXT * weight;
            }
        }
        if score > 0.0 {
            let best = per_chunk
                .iter()
                .enumerate()
                .filter(|(_, n)| **n > 0)
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(i, _)| chunks[i].0);
            hits.push(LaneHit {
                note_id: id,
                path: note.path,
                chunk_id: best,
                score,
            });
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    hits.truncate(DEPTH);
    Ok(hits)
}

/// Runs the four lexical lanes over the eligible notes.
pub fn lanes(conn: &Connection, q: &Query, ids: &IdSet, limit: usize) -> rusqlite::Result<Lanes> {
    if q.is_empty() || ids.is_empty() {
        return Ok(Lanes::default());
    }
    let notes = and_then_or(q, limit, Query::exact, |e| notes_fts(conn, e, ids))?;
    let chunks = and_then_or(q, limit, Query::exact, |e| chunks_fts(conn, e, ids, DEPTH))?;
    let prefix_notes = and_then_or(q, limit, Query::prefix, |e| notes_fts(conn, e, ids))?;
    let prefix_chunks = and_then_or(q, limit, Query::prefix, |e| chunks_fts(conn, e, ids, DEPTH))?;
    Ok(Lanes {
        notes,
        chunks,
        prefix: merge_by_rank(prefix_notes, prefix_chunks),
        exact: exact_lane(conn, q, ids)?,
    })
}

/// What the words of a query find on their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Whether one note holds every word, wherever in it.
    pub complete: bool,
    /// The words no note holds, as typed.
    pub absent: Vec<String>,
}

/// Looks each word up on its own over the notes of `ids`, as a stem or as the start of a word:
/// the AND form of a lane sees one chunk at a time, and a note may hold the words apart.
pub fn coverage(conn: &Connection, q: &Query, ids: &IdSet) -> rusqlite::Result<Coverage> {
    let mut common: Option<BTreeSet<i64>> = None;
    let mut absent = Vec::new();
    for token in &q.tokens {
        let word = Query {
            tokens: vec![token.clone()],
        };
        let mut found: BTreeSet<i64> = BTreeSet::new();
        for expr in [word.exact(Combine::And), word.prefix(Combine::And)]
            .into_iter()
            .flatten()
        {
            for table in [
                "SELECT n.id FROM notes_fts JOIN notes n ON n.id = notes_fts.rowid \
                 WHERE notes_fts MATCH ?1 AND n.id IN (SELECT value FROM json_each(?2))",
                "SELECT DISTINCT c.note_id FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid \
                 WHERE chunks_fts MATCH ?1 AND c.note_id IN (SELECT value FROM json_each(?2))",
            ] {
                let mut stmt = conn.prepare(table)?;
                for id in stmt.query_map(params![expr, ids.json], |r| r.get(0))? {
                    found.insert(id?);
                }
            }
        }
        if found.is_empty() {
            absent.push(token.clone());
        }
        common = Some(match common {
            None => found,
            Some(so_far) => so_far.intersection(&found).copied().collect(),
        });
    }
    Ok(Coverage {
        complete: common.is_some_and(|notes| !notes.is_empty()),
        absent,
    })
}

/// How many notes of `ids` the query matches lexically (lanes 1A and 1B, OR form).
pub fn match_count(conn: &Connection, q: &Query, ids: &IdSet) -> rusqlite::Result<usize> {
    if q.is_empty() || ids.is_empty() {
        return Ok(0);
    }
    let mut all: BTreeSet<i64> = matching_notes(conn, q, ids, Query::exact, usize::MAX)?
        .into_iter()
        .collect();
    all.extend(matching_notes(conn, q, ids, Query::prefix, usize::MAX)?);
    Ok(all.len())
}
