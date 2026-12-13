//! Axis 3 (`embed` feature): the pure-Rust BLOB vector store in `vectors.sqlite`.
//!
//! - `vec_chunks` keys a vector by `(chunk_hash, embed_model)`, so models coexist; a vector is
//!   a little-endian `f32` BLOB, encoded and decoded with `to_le_bytes`/`from_le_bytes` (no
//!   `sqlite-vec` extension, no `unsafe` transmute).
//! - [`embed_pending`] reads the index epoch and the distinct body chunks absent for the model,
//!   encodes them outside every SQLite transaction, writes each batch in a short
//!   `BEGIN IMMEDIATE` transaction (`ON CONFLICT(chunk_hash, embed_model) DO NOTHING`), and
//!   garbage-collects vectors of chunks no longer indexed only after re-verifying that
//!   `search.sqlite` is not empty and still has the epoch and generation observed before the
//!   scan (an `index --rebuild` or any index write in between leaves every vector alone). The
//!   candidate keys are captured before the live hashes are read, so a vector another process
//!   inserts meanwhile is never deleted.
//! - [`vector_lane`] loads only the BLOBs of the query's eligible chunks (the hash list goes to
//!   SQL), scores exact cosine similarity in Rust, and keeps the best chunk per note.
//! - [`TextEmbedder`] abstracts the encoder: [`SyntheticEmbedder`] is a deterministic hashing
//!   encoder for offline tests; [`FastEmbedder`] runs `multilingual-e5-small` (384 dimensions)
//!   through `fastembed`, with `passage: ` and `query: ` prefixes, and never downloads a model
//!   while serving a query: the query encoder loads only from a complete local snapshot (weights
//!   and every tokenizer file) through `try_new_from_user_defined`.
//!
//! Enabling `embed = true` loads the ONNX query encoder into interactive search processes
//! (roughly 300–600 MB RSS); the default build stays near 25 MB.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use sb_core::storage::{self, Db, StorageError, with_immediate_tx};
use serde::Serialize;

use crate::eligible::IdSet;
use crate::lexical::{DEPTH, LaneHit};

/// The production embedding model.
pub const MODEL: &str = "multilingual-e5-small";
/// Its dimension.
pub const DIM: usize = 384;
/// The most characters of one encoder input, prefix included.
pub const MAX_INPUT_CHARS: usize = 2_000;
/// The default number of chunks encoded per batch.
pub const DEFAULT_BATCH_SIZE: usize = 32;
/// The Hugging Face repository `fastembed` loads the model from.
pub const MODEL_REPO: &str = "intfloat/multilingual-e5-small";

/// Why a vector operation failed.
#[derive(Debug, thiserror::Error)]
pub enum VectorError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("the embedding model is not available: {0}")]
    ModelUnavailable(String),
    #[error("the encoder failed: {0}")]
    Embed(String),
    #[error("the encoder returned {found} dimensions; {model} has {expected}")]
    Dimension {
        model: String,
        expected: usize,
        found: usize,
    },
    #[error("the index of this Vault has not been built; run `second-brain index`")]
    IndexNotReady,
}

impl From<rusqlite::Error> for VectorError {
    fn from(e: rusqlite::Error) -> VectorError {
        VectorError::Storage(e.into())
    }
}

impl VectorError {
    pub fn code(&self) -> &'static str {
        match self {
            VectorError::Storage(e) => e.code(),
            VectorError::ModelUnavailable(_) => "model_unavailable",
            VectorError::Embed(_) => "embed_failed",
            VectorError::Dimension { .. } => "embed_dimension",
            VectorError::IndexNotReady => "index_not_ready",
        }
    }
}

/// A text encoder.
pub trait TextEmbedder: Send + Sync {
    /// The model name stored in `vec_chunks.embed_model`.
    fn model(&self) -> &str;
    /// The vector dimension.
    fn dim(&self) -> usize;
    /// Encodes passages (`<breadcrumb>\n<text>`).
    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError>;
    /// Encodes one query.
    fn embed_query(&self, text: &str) -> Result<Vec<f32>, VectorError>;
}

/// The first `max` Unicode scalar values of a text, cut on a character boundary.
pub fn truncate_chars(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// `prefix + text`, truncated to [`MAX_INPUT_CHARS`].
pub fn prefixed(prefix: &str, text: &str) -> String {
    truncate_chars(&format!("{prefix}{text}"), MAX_INPUT_CHARS).to_owned()
}

/// The passage input of a chunk.
pub fn passage_text(breadcrumb: &str, text: &str) -> String {
    format!("{breadcrumb}\n{text}")
}

/// A vector as a little-endian `f32` BLOB.
pub fn encode(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// A little-endian `f32` BLOB as a vector; `None` when its length is no multiple of 4.
pub fn decode(blob: &[u8]) -> Option<Vec<f32>> {
    if !blob.len().is_multiple_of(4) {
        return None;
    }
    let (words, _) = blob.as_chunks::<4>();
    Some(words.iter().map(|b| f32::from_le_bytes(*b)).collect())
}

/// Cosine similarity; 0 when either vector is zero or the lengths differ.
pub fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// A deterministic offline encoder: signed feature hashing of lowercase tokens. Vectors are
/// L2-normalized.
#[derive(Debug, Clone)]
pub struct SyntheticEmbedder {
    model: String,
    dim: usize,
}

impl SyntheticEmbedder {
    /// A 384-dimension synthetic encoder named `synthetic-384`.
    pub fn new() -> SyntheticEmbedder {
        SyntheticEmbedder::named("synthetic-384", DIM)
    }

    pub fn named(model: &str, dim: usize) -> SyntheticEmbedder {
        SyntheticEmbedder {
            model: model.to_owned(),
            dim,
        }
    }

    fn vector(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0.0f32; self.dim];
        for token in crate::query::tokenize(truncate_chars(text, MAX_INPUT_CHARS)) {
            // FNV-1a, 64-bit.
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in token.to_lowercase().bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            let slot = (h % self.dim as u64) as usize;
            v[slot] += if h >> 63 == 0 { 1.0 } else { -1.0 };
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            v.iter_mut().for_each(|x| *x /= norm);
        }
        v
    }
}

impl Default for SyntheticEmbedder {
    fn default() -> SyntheticEmbedder {
        SyntheticEmbedder::new()
    }
}

impl TextEmbedder for SyntheticEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        Ok(texts.iter().map(|t| self.vector(t)).collect())
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, VectorError> {
        Ok(self.vector(text))
    }
}

/// `multilingual-e5-small` through `fastembed` (ONNX Runtime).
pub struct FastEmbedder {
    inner: Mutex<fastembed::TextEmbedding>,
}

impl std::fmt::Debug for FastEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FastEmbedder")
            .field("model", &MODEL)
            .finish()
    }
}

/// Every file the encoder needs, relative to a model snapshot directory.
pub const MODEL_FILES: [&str; 5] = [
    "onnx/model.onnx",
    "tokenizer.json",
    "config.json",
    "special_tokens_map.json",
    "tokenizer_config.json",
];

/// The cached snapshot directory holding every file in [`MODEL_FILES`], if any.
pub fn local_snapshot(cache_dir: &Path) -> Option<PathBuf> {
    let snapshots = cache_dir
        .join(format!("models--{}", MODEL_REPO.replace('/', "--")))
        .join("snapshots");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&snapshots)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|dir| MODEL_FILES.iter().all(|f| dir.join(f).is_file()))
        .collect();
    found.sort();
    found.pop()
}

/// Whether the complete model (weights and tokenizer files) is in a `fastembed` cache
/// directory.
pub fn model_cached(cache_dir: &Path) -> bool {
    local_snapshot(cache_dir).is_some()
}

/// The model cache directory under a state directory.
pub fn model_dir(state_path: &Path) -> PathBuf {
    state_path.join("models")
}

impl FastEmbedder {
    /// Loads the model from `cache_dir`. With `offline`, a missing model is
    /// [`VectorError::ModelUnavailable`] and nothing is downloaded.
    pub fn load(
        cache_dir: &Path,
        offline: bool,
        max_threads: Option<usize>,
    ) -> Result<FastEmbedder, VectorError> {
        if offline {
            return FastEmbedder::load_local(cache_dir, max_threads);
        }
        let mut options =
            fastembed::TextInitOptions::new(fastembed::EmbeddingModel::MultilingualE5Small)
                .with_cache_dir(cache_dir.to_owned())
                .with_show_download_progress(false);
        if let Some(n) = max_threads {
            options = options.with_intra_threads(n.max(1));
        }
        let inner = fastembed::TextEmbedding::try_new(options)
            .map_err(|e| VectorError::ModelUnavailable(e.to_string()))?;
        Ok(FastEmbedder {
            inner: Mutex::new(inner),
        })
    }

    /// Loads the model from local files only: every file in [`MODEL_FILES`] must be in the
    /// cache, and the encoder is built from their bytes (`try_new_from_user_defined`), so no
    /// Hugging Face Hub call can happen.
    pub fn load_local(
        cache_dir: &Path,
        max_threads: Option<usize>,
    ) -> Result<FastEmbedder, VectorError> {
        let Some(dir) = local_snapshot(cache_dir) else {
            return Err(VectorError::ModelUnavailable(format!(
                "{MODEL_REPO} is not complete in {} (it needs {}); run `second-brain \
                 embed-pending` to fetch it",
                cache_dir.display(),
                MODEL_FILES.join(", ")
            )));
        };
        let read = |name: &str| {
            std::fs::read(dir.join(name))
                .map_err(|e| VectorError::ModelUnavailable(format!("{name}: {e}")))
        };
        let tokenizer = fastembed::TokenizerFiles {
            tokenizer_file: read("tokenizer.json")?,
            config_file: read("config.json")?,
            special_tokens_map_file: read("special_tokens_map.json")?,
            tokenizer_config_file: read("tokenizer_config.json")?,
        };
        let model = fastembed::UserDefinedEmbeddingModel::new(read("onnx/model.onnx")?, tokenizer)
            .with_pooling(fastembed::Pooling::Mean);
        let mut options = fastembed::InitOptionsUserDefined::new();
        if let Some(n) = max_threads {
            options = options.with_intra_threads(n.max(1));
        }
        let inner = fastembed::TextEmbedding::try_new_from_user_defined(model, options)
            .map_err(|e| VectorError::ModelUnavailable(e.to_string()))?;
        Ok(FastEmbedder {
            inner: Mutex::new(inner),
        })
    }

    fn run(&self, inputs: Vec<String>) -> Result<Vec<Vec<f32>>, VectorError> {
        let mut model = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        model
            .embed(inputs, None)
            .map_err(|e| VectorError::Embed(e.to_string()))
    }
}

impl TextEmbedder for FastEmbedder {
    fn model(&self) -> &str {
        MODEL
    }

    fn dim(&self) -> usize {
        DIM
    }

    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        self.run(texts.iter().map(|t| prefixed("passage: ", t)).collect())
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, VectorError> {
        self.run(vec![prefixed("query: ", text)])?
            .pop()
            .ok_or_else(|| VectorError::Embed("no query vector".to_owned()))
    }
}

/// Opens `vectors.sqlite` for writing and records the active model.
pub fn open_store(
    storage: &storage::Storage,
    embedder: &dyn TextEmbedder,
) -> Result<Connection, VectorError> {
    let mut conn = storage.open(Db::Vectors)?;
    with_immediate_tx(&mut conn, |tx| {
        for (key, value) in [
            ("active_model", embedder.model().to_owned()),
            ("active_dim", embedder.dim().to_string()),
        ] {
            tx.execute(
                "INSERT INTO meta(key, value) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        Ok(())
    })?;
    Ok(conn)
}

/// What [`embed_pending`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EmbedReport {
    pub model: String,
    pub index_epoch: String,
    /// Distinct body chunks in the index.
    pub chunks: usize,
    /// Chunks that had no vector of the model's dimension for the model.
    pub pending: usize,
    pub inserted: usize,
    pub batches: usize,
    pub removed: usize,
    /// Why garbage collection did not run, if it did not.
    pub gc_skipped: Option<String>,
}

struct Pending {
    hash: String,
    breadcrumb: String,
    text: String,
}

fn search_meta(conn: &Connection, key: &str) -> Result<String, VectorError> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()?
        .unwrap_or_default())
}

/// The index epoch and generation: together they name one state of `search.sqlite`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexMark {
    epoch: String,
    generation: String,
}

fn index_mark(conn: &Connection) -> Result<IndexMark, VectorError> {
    Ok(IndexMark {
        epoch: search_meta(conn, "index_epoch")?,
        generation: search_meta(conn, "index_generation")?,
    })
}

/// The mark, body-chunk count and distinct body-chunk hashes of the index, in one snapshot.
fn live_hashes(
    storage: &storage::Storage,
) -> Result<(IndexMark, usize, HashSet<String>), VectorError> {
    let conn = storage.open_read_only(Db::Search)?;
    let tx = conn.unchecked_transaction()?;
    let mark = index_mark(&tx)?;
    let count: i64 = tx.query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))?;
    let mut stmt = tx.prepare("SELECT DISTINCT chunk_hash FROM chunks WHERE ord > 0")?;
    let hashes = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    Ok((mark, count as usize, hashes))
}

/// The garbage collection of [`embed_pending`]: removes the model's vectors of chunks the
/// index no longer holds. The candidate keys are captured *before* the live hashes are read,
/// so a vector another process inserts meanwhile is never a candidate; and the index mark
/// (epoch and generation) must still be the one observed before the scan.
fn collect_garbage(
    storage: &storage::Storage,
    vectors: &mut Connection,
    model: &str,
    observed: &IndexMark,
    hook: &dyn Fn(),
) -> Result<Result<usize, String>, VectorError> {
    let candidates: Vec<String> = {
        let mut stmt =
            vectors.prepare("SELECT chunk_hash FROM vec_chunks WHERE embed_model = ?1")?;
        stmt.query_map([model], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    hook();
    let (mark, count, live) = live_hashes(storage)?;
    if count == 0 {
        return Ok(Err("search_index_empty".to_owned()));
    }
    if mark.epoch != observed.epoch {
        return Ok(Err("index_epoch_changed".to_owned()));
    }
    if mark.generation != observed.generation {
        return Ok(Err("index_generation_changed".to_owned()));
    }
    let removed = with_immediate_tx(vectors, |tx| {
        let mut del =
            tx.prepare("DELETE FROM vec_chunks WHERE chunk_hash = ?1 AND embed_model = ?2")?;
        let mut n = 0;
        for hash in candidates.iter().filter(|h| !live.contains(*h)) {
            n += del.execute(params![hash, model])?;
        }
        Ok(n)
    })?;
    Ok(Ok(removed))
}

/// Encodes every indexed body chunk the model has no vector of its dimension for, then prunes
/// stale vectors. A row stored under the model's name with another dimension is encoded again.
pub fn embed_pending(
    storage: &storage::Storage,
    embedder: &dyn TextEmbedder,
    batch_size: usize,
) -> Result<EmbedReport, VectorError> {
    embed_pending_with(storage, embedder, batch_size, &|| {})
}

/// [`embed_pending`] with a hook run inside garbage collection, after the candidate keys are
/// captured and before the live hashes are read (tests inject a concurrent writer there).
#[doc(hidden)]
pub fn embed_pending_with(
    storage: &storage::Storage,
    embedder: &dyn TextEmbedder,
    batch_size: usize,
    gc_hook: &dyn Fn(),
) -> Result<EmbedReport, VectorError> {
    let batch_size = batch_size.max(1);
    if !storage.state_path.join(Db::Search.file_name()).is_file() {
        return Err(VectorError::IndexNotReady);
    }
    // 1. One read snapshot of the index: its mark and its distinct body chunks.
    let (mark, chunks) = {
        let conn = storage.open_read_only(Db::Search)?;
        let tx = conn.unchecked_transaction()?;
        let mark = index_mark(&tx)?;
        let mut stmt = tx.prepare(
            "SELECT chunk_hash, breadcrumb, text FROM chunks WHERE id IN \
             (SELECT min(id) FROM chunks WHERE ord > 0 GROUP BY chunk_hash) \
             ORDER BY chunk_hash",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Pending {
                    hash: r.get(0)?,
                    breadcrumb: r.get(1)?,
                    text: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        (mark, rows)
    };
    let epoch = mark.epoch.clone();
    let mut vectors = open_store(storage, embedder)?;
    // A row of another dimension cannot be compared with a query vector, so it is not coverage.
    let existing: HashSet<String> = {
        let mut stmt = vectors.prepare(
            "SELECT chunk_hash FROM vec_chunks WHERE embed_model = ?1 AND embed_dim = ?2",
        )?;
        stmt.query_map(params![embedder.model(), embedder.dim() as i64], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let pending: Vec<&Pending> = chunks
        .iter()
        .filter(|c| !existing.contains(&c.hash))
        .collect();
    let mut report = EmbedReport {
        model: embedder.model().to_owned(),
        index_epoch: epoch.clone(),
        chunks: chunks.len(),
        pending: pending.len(),
        ..EmbedReport::default()
    };
    // 2. Encode outside any transaction; write each batch in a short IMMEDIATE transaction.
    for batch in pending.chunks(batch_size) {
        let inputs: Vec<String> = batch
            .iter()
            .map(|c| passage_text(&c.breadcrumb, &c.text))
            .collect();
        let encoded = embedder.embed_passages(&inputs)?;
        if encoded.len() != batch.len() {
            return Err(VectorError::Embed(format!(
                "{} vectors for {} inputs",
                encoded.len(),
                batch.len()
            )));
        }
        for v in &encoded {
            if v.len() != embedder.dim() {
                return Err(VectorError::Dimension {
                    model: embedder.model().to_owned(),
                    expected: embedder.dim(),
                    found: v.len(),
                });
            }
        }
        report.inserted += with_immediate_tx(&mut vectors, |tx| {
            let mut stmt = tx.prepare(
                "INSERT INTO vec_chunks(chunk_hash, embed_model, embed_dim, embedding) \
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(chunk_hash, embed_model) DO UPDATE SET \
                 embed_dim = excluded.embed_dim, embedding = excluded.embedding, \
                 created_at = unixepoch('subsec') \
                 WHERE vec_chunks.embed_dim != excluded.embed_dim",
            )?;
            // A row another writer stored with this dimension meanwhile is left as it is.
            let mut n = 0;
            for (c, v) in batch.iter().zip(&encoded) {
                n += stmt.execute(params![
                    c.hash,
                    embedder.model(),
                    embedder.dim() as i64,
                    encode(v)
                ])?;
            }
            Ok(n)
        })?;
        report.batches += 1;
    }
    // 3. Prune only against a verified, non-empty index of the same epoch and generation.
    match collect_garbage(storage, &mut vectors, embedder.model(), &mark, gc_hook)? {
        Ok(removed) => report.removed = removed,
        Err(why) => report.gc_skipped = Some(why),
    }
    Ok(report)
}

/// A query vector and the store to scan.
pub struct VectorQuery<'a> {
    pub conn: &'a Connection,
    pub model: String,
    pub vector: Vec<f32>,
}

/// The vector lane of a query.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VectorHits {
    pub hits: Vec<LaneHit>,
    /// BLOB rows loaded: only eligible chunks are ever read.
    pub rows_loaded: usize,
    /// The loaded rows compared with the query vector: those that decode to its dimension.
    pub scored: usize,
}

/// Scores the eligible chunks' vectors against the query vector.
pub fn vector_lane(
    search: &Connection,
    vq: &VectorQuery<'_>,
    ids: &IdSet,
) -> Result<VectorHits, VectorError> {
    if ids.is_empty() {
        return Ok(VectorHits::default());
    }
    let mut by_hash: HashMap<String, Vec<(i64, i64, String)>> = HashMap::new();
    {
        let mut stmt = search.prepare(
            "SELECT c.chunk_hash, c.note_id, c.id, n.path FROM chunks c \
             JOIN notes n ON n.id = c.note_id \
             WHERE c.ord > 0 AND c.note_id IN (SELECT value FROM json_each(?1))",
        )?;
        let rows = stmt.query_map([&ids.json], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (hash, note, chunk, path) = row?;
            by_hash.entry(hash).or_default().push((note, chunk, path));
        }
    }
    let mut hashes: Vec<&String> = by_hash.keys().collect();
    hashes.sort();
    let wanted = serde_json::to_string(&hashes).expect("hashes serialize");
    let mut best: BTreeMap<i64, LaneHit> = BTreeMap::new();
    let mut rows_loaded = 0;
    let mut scored = 0;
    let mut stmt = vq.conn.prepare(
        "SELECT chunk_hash, embedding FROM vec_chunks \
         WHERE embed_model = ?1 AND chunk_hash IN (SELECT value FROM json_each(?2))",
    )?;
    let rows = stmt.query_map(params![vq.model, wanted], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (hash, blob) = row?;
        rows_loaded += 1;
        // A vector of another dimension cannot be compared with this query vector.
        let Some(v) = decode(&blob).filter(|v| v.len() == vq.vector.len()) else {
            continue;
        };
        scored += 1;
        let score = cosine(&vq.vector, &v);
        for (note, chunk, path) in by_hash.get(&hash).into_iter().flatten() {
            let better = best
                .get(note)
                .is_none_or(|h| score > h.score || (score == h.score && Some(*chunk) < h.chunk_id));
            if better {
                best.insert(
                    *note,
                    LaneHit {
                        note_id: *note,
                        path: path.clone(),
                        chunk_id: Some(*chunk),
                        score,
                    },
                );
            }
        }
    }
    let mut hits: Vec<LaneHit> = best.into_values().filter(|h| h.score > 0.0).collect();
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    hits.truncate(DEPTH);
    Ok(VectorHits {
        hits,
        rows_loaded,
        scored,
    })
}

/// The active model `vectors.sqlite` records.
pub fn active_model(conn: &Connection) -> Result<Option<String>, VectorError> {
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'active_model'",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blobs_round_trip_little_endian() {
        let v = vec![1.0f32, -2.5, 0.0, f32::MIN_POSITIVE];
        let blob = encode(&v);
        assert_eq!(blob.len(), 16);
        assert_eq!(&blob[..4], &1.0f32.to_le_bytes());
        assert_eq!(decode(&blob).unwrap(), v);
        assert_eq!(decode(&[0, 1, 2]), None);
    }

    #[test]
    fn truncation_keeps_char_boundaries() {
        let text = "\u{ac00}".repeat(2_500);
        let cut = prefixed("passage: ", &text);
        assert_eq!(cut.chars().count(), MAX_INPUT_CHARS);
        assert!(cut.starts_with("passage: "));
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[test]
    fn synthetic_vectors_are_deterministic_and_normalized() {
        let e = SyntheticEmbedder::new();
        let a = e.embed_query("embedding models").unwrap();
        assert_eq!(a.len(), DIM);
        assert_eq!(a, e.embed_query("Embedding Models").unwrap());
        let norm: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
        let b = e.embed_query("embedding vectors").unwrap();
        let c = e.embed_query("lighthouse novel").unwrap();
        assert!(cosine(&a, &b) > cosine(&a, &c));
        assert_eq!(cosine(&a, &[0.0; 3]), 0.0);
    }

    #[test]
    fn a_missing_model_is_unavailable_offline() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!model_cached(dir.path()));
        let err = FastEmbedder::load(dir.path(), true, None).unwrap_err();
        assert_eq!(err.code(), "model_unavailable");
    }
}
