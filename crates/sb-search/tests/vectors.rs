//! The `embed` feature: the BLOB vector store, the pre-filtered cosine lane, epoch-guarded
//! garbage collection and the offline fallback, with synthetic 384-dimension vectors.

#![cfg(feature = "embed")]

mod support;

use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::Connection;
use sb_core::storage::Db;
use sb_search::vectors::{
    self, DIM, SyntheticEmbedder, TextEmbedder, VectorError, decode, embed_pending,
};
use sb_search::{Filters, Services};
use support::*;

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn rows_for(fx: &Fx, model: &str) -> i64 {
    fx.db(Db::Vectors)
        .query_row(
            "SELECT count(*) FROM vec_chunks WHERE embed_model = ?1",
            [model],
            |r| r.get(0),
        )
        .unwrap()
}

fn body_chunks(fx: &Fx) -> i64 {
    count(
        &fx.search_db(),
        "SELECT count(DISTINCT chunk_hash) FROM chunks WHERE ord > 0",
    )
}

fn embedded_config(fx: &Fx) -> sb_core::config::Config {
    let mut config = fx.config();
    config.embed = true;
    config
}

#[test]
fn vectors_are_little_endian_blobs_keyed_by_hash_and_model() {
    let fx = Fx::search_fixture();
    let alt = SyntheticEmbedder::named("synthetic-alt", DIM);
    let main = SyntheticEmbedder::new();
    let first = embed_pending(&fx.storage(), &alt, 7).unwrap();
    assert_eq!(first.pending as i64, body_chunks(&fx));
    assert_eq!(first.inserted, first.pending);
    assert!(first.batches >= 2);
    let second = embed_pending(&fx.storage(), &main, 64).unwrap();
    assert_eq!(second.inserted, first.inserted);
    // Both models keep a row for the same chunk hash.
    let conn = fx.db(Db::Vectors);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM vec_chunks") as usize,
        2 * first.inserted
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM (SELECT chunk_hash FROM vec_chunks GROUP BY chunk_hash \
             HAVING count(DISTINCT embed_model) = 2)"
        ),
        body_chunks(&fx)
    );
    // Rerunning inserts nothing.
    let again = embed_pending(&fx.storage(), &main, 64).unwrap();
    assert_eq!((again.pending, again.inserted, again.removed), (0, 0, 0));
    // A stored BLOB is 384 little-endian f32 values of the passage's encoding.
    let (hash, dim, blob): (String, i64, Vec<u8>) = conn
        .query_row(
            "SELECT chunk_hash, embed_dim, embedding FROM vec_chunks \
             WHERE embed_model = 'synthetic-384' ORDER BY chunk_hash LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((dim as usize, blob.len()), (DIM, DIM * 4));
    let (breadcrumb, text): (String, String) = fx
        .search_db()
        .query_row(
            "SELECT breadcrumb, text FROM chunks WHERE chunk_hash = ?1 LIMIT 1",
            [&hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let expected = main
        .embed_passages(&[vectors::passage_text(&breadcrumb, &text)])
        .unwrap()
        .remove(0);
    assert_eq!(decode(&blob).unwrap(), expected);
    // The store records the last model it embedded with.
    assert_eq!(
        vectors::active_model(&conn).unwrap().as_deref(),
        Some("synthetic-384")
    );
}

#[test]
fn the_vector_lane_loads_only_eligible_chunks() {
    let fx = Fx::search_fixture();
    embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    let total = rows_for(&fx, "synthetic-384");
    let services = Services::with_embedder(Box::new(SyntheticEmbedder::new()));
    let search = |filters: Filters| {
        sb_search::search_vault(
            &embedded_config(&fx),
            &fx.options(),
            &req_with("embedding vectors blob", 5, filters),
            &services,
        )
        .unwrap()
    };
    let all = search(Filters::default());
    assert!(all.vectors_used);
    assert!(
        all.results
            .iter()
            .any(|h| h.lanes.contains_key(&sb_search::fuse::Lane::Vec))
    );
    // System is left out by default, so its chunks are never read.
    let eligible_hashes = count(
        &fx.search_db(),
        "SELECT count(DISTINCT c.chunk_hash) FROM chunks c JOIN notes n ON n.id = c.note_id \
         WHERE c.ord > 0 AND n.area != 'System' AND n.standing = 'active'",
    );
    assert_eq!(all.stats.vector_rows as i64, eligible_hashes);
    assert!((all.stats.vector_rows as i64) < total);
    let scoped = search(Filters {
        scope: Some("Projects/acme-api".into()),
        ..Filters::default()
    });
    assert!(scoped.vectors_used);
    let scoped_hashes = count(
        &fx.search_db(),
        "SELECT count(DISTINCT c.chunk_hash) FROM chunks c JOIN notes n ON n.id = c.note_id \
         WHERE c.ord > 0 AND n.path LIKE 'Projects/acme-api/%' AND n.standing = 'active'",
    );
    assert_eq!(scoped.stats.vector_rows as i64, scoped_hashes);
    assert!(
        scoped
            .results
            .iter()
            .all(|h| h.path.starts_with("Projects/acme-api/"))
    );
}

#[test]
fn a_semantic_match_needs_no_shared_token_with_the_title() {
    let fx = Fx::search_fixture();
    embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    let services = Services::with_embedder(Box::new(SyntheticEmbedder::new()));
    let resp = sb_search::search_vault(
        &embedded_config(&fx),
        &fx.options(),
        &req("little-endian blob", 3),
        &services,
    )
    .unwrap();
    assert!(resp.vectors_used);
    assert_eq!(
        resp.results[0].path,
        "Projects/acme-api/embedding-pipeline.md"
    );
    let lead = resp.results[0].best_section.as_ref().unwrap();
    assert!(lead.breadcrumb.ends_with("Encoding"), "{lead:?}");
}

#[test]
fn garbage_collection_prunes_chunks_no_longer_indexed() {
    let fx = Fx::search_fixture();
    let e = SyntheticEmbedder::new();
    embed_pending(&fx.storage(), &e, 32).unwrap();
    let before = rows_for(&fx, "synthetic-384");
    std::fs::remove_file(fx.root().join("Notes/rune-alphabet.md")).unwrap();
    fx.human_commit("Remove a note");
    fx.core().index(false).unwrap().unwrap();
    let report = embed_pending(&fx.storage(), &e, 32).unwrap();
    assert_eq!(report.gc_skipped, None);
    assert_eq!(report.removed, 2);
    assert_eq!(rows_for(&fx, "synthetic-384"), before - 2);
    assert_eq!(rows_for(&fx, "synthetic-384"), body_chunks(&fx));
}

/// An encoder that rebuilds the index (a new `index_epoch`) the first time it encodes.
struct RebuildingEmbedder<'a> {
    inner: SyntheticEmbedder,
    fx: &'a Fx,
    done: AtomicBool,
}

impl TextEmbedder for RebuildingEmbedder<'_> {
    fn model(&self) -> &str {
        self.inner.model()
    }

    fn dim(&self) -> usize {
        self.inner.dim()
    }

    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        if !self.done.swap(true, Ordering::SeqCst) {
            self.fx.core().index(true).unwrap().unwrap();
        }
        self.inner.embed_passages(texts)
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, VectorError> {
        self.inner.embed_query(text)
    }
}

fn plant_stale_row(fx: &Fx, model: &str) {
    fx.db(Db::Vectors)
        .execute(
            "INSERT INTO vec_chunks(chunk_hash, embed_model, embed_dim, embedding) \
             VALUES ('0000stale', ?1, 384, ?2)",
            rusqlite::params![model, vectors::encode(&[0.5; DIM])],
        )
        .unwrap();
}

#[test]
fn a_rebuild_during_the_run_leaves_every_vector_alone() {
    let fx = Fx::search_fixture();
    let racing = RebuildingEmbedder {
        inner: SyntheticEmbedder::named("synthetic-race", DIM),
        fx: &fx,
        done: AtomicBool::new(false),
    };
    vectors::open_store(&fx.storage(), &racing).unwrap();
    plant_stale_row(&fx, "synthetic-race");
    let epoch_before = sb_core::index::meta(&fx.search_db(), "index_epoch").unwrap();
    let report = embed_pending(&fx.storage(), &racing, 1000).unwrap();
    assert_ne!(
        sb_core::index::meta(&fx.search_db(), "index_epoch").unwrap(),
        epoch_before
    );
    assert_eq!(report.gc_skipped.as_deref(), Some("index_epoch_changed"));
    assert_eq!(report.removed, 0);
    let stale = |fx: &Fx| {
        count(
            &fx.db(Db::Vectors),
            "SELECT count(*) FROM vec_chunks WHERE chunk_hash = '0000stale'",
        )
    };
    assert_eq!(stale(&fx), 1);
    // The next run sees a settled epoch and prunes.
    let calm = SyntheticEmbedder::named("synthetic-race", DIM);
    let report = embed_pending(&fx.storage(), &calm, 1000).unwrap();
    assert_eq!((report.gc_skipped, report.removed), (None, 1));
    assert_eq!(stale(&fx), 0);
}

#[test]
fn an_empty_index_never_wipes_vectors() {
    let fx = Fx::search_fixture();
    let e = SyntheticEmbedder::new();
    embed_pending(&fx.storage(), &e, 32).unwrap();
    let before = rows_for(&fx, "synthetic-384");
    fx.db(Db::Search).execute("DELETE FROM notes", []).unwrap();
    let report = embed_pending(&fx.storage(), &e, 32).unwrap();
    assert_eq!(report.gc_skipped.as_deref(), Some("search_index_empty"));
    assert_eq!(rows_for(&fx, "synthetic-384"), before);
}

#[test]
fn a_missing_model_falls_back_to_two_axes() {
    let fx = Fx::search_fixture();
    // Vectors exist for the production model name, but its files are absent offline.
    let named = SyntheticEmbedder::named(vectors::MODEL, DIM);
    embed_pending(&fx.storage(), &named, 32).unwrap();
    assert!(!vectors::model_cached(&vectors::model_dir(
        &fx.state_path()
    )));
    let resp = sb_search::search_vault(
        &embedded_config(&fx),
        &fx.options(),
        &req("reverse proxy", 5),
        &Services::new(),
    )
    .unwrap();
    assert!(!resp.vectors_used);
    assert_eq!(resp.results[0].path, DEPLOYMENT);
    assert!(resp.results.iter().any(|h| !h.route.is_empty()));
    // embed = false never touches vectors, even with an encoder at hand.
    let services = Services::with_embedder(Box::new(SyntheticEmbedder::new()));
    let off = sb_search::search_vault(&fx.config(), &fx.options(), &req("embedding", 5), &services)
        .unwrap();
    assert!(!off.vectors_used);
    // A store of another model is not used either.
    let other = sb_search::search_vault(
        &embedded_config(&fx),
        &fx.options(),
        &req("embedding", 5),
        &services,
    )
    .unwrap();
    assert!(!other.vectors_used);
}

#[test]
fn embed_pending_needs_an_index() {
    let fx = Fx::search_fixture();
    let mut storage = fx.storage();
    storage.state_path = fx.state.path().join("elsewhere");
    let err = embed_pending(&storage, &SyntheticEmbedder::new(), 8).unwrap_err();
    assert_eq!(err.code(), "index_not_ready");
}

#[test]
fn an_incomplete_model_snapshot_never_loads_and_search_falls_back() {
    let fx = Fx::search_fixture();
    let named = SyntheticEmbedder::named(vectors::MODEL, DIM);
    embed_pending(&fx.storage(), &named, 32).unwrap();
    // The weights are there, the tokenizer files are not.
    let cache = vectors::model_dir(&fx.state_path());
    let snapshot = cache
        .join(format!(
            "models--{}",
            vectors::MODEL_REPO.replace('/', "--")
        ))
        .join("snapshots/0123456789abcdef");
    std::fs::create_dir_all(snapshot.join("onnx")).unwrap();
    std::fs::write(snapshot.join("onnx/model.onnx"), b"not a model").unwrap();
    assert!(!vectors::model_cached(&cache));
    let err = vectors::FastEmbedder::load(&cache, true, None).unwrap_err();
    assert_eq!(err.code(), "model_unavailable");
    assert!(err.to_string().contains("tokenizer.json"), "{err}");
    let started = std::time::Instant::now();
    let resp = sb_search::search_vault(
        &embedded_config(&fx),
        &fx.options(),
        &req("reverse proxy", 5),
        &Services::new(),
    )
    .unwrap();
    assert!(!resp.vectors_used);
    assert_eq!(resp.results[0].path, DEPLOYMENT);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn a_failed_encoder_load_is_retried_not_cached() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    let fx = Fx::search_fixture();
    embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let services = Services::with_loader(
        Arc::new(move |_: &std::path::Path| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(VectorError::ModelUnavailable("not fetched yet".into()))
            } else {
                Ok(Box::new(SyntheticEmbedder::new()) as Box<dyn TextEmbedder>)
            }
        }),
        std::time::Duration::from_secs(5),
        std::time::Duration::ZERO,
    );
    let search = || {
        sb_search::search_vault(
            &embedded_config(&fx),
            &fx.options(),
            &req("embedding vectors blob", 5),
            &services,
        )
        .unwrap()
    };
    assert!(!search().vectors_used, "the first load fails");
    assert!(search().vectors_used, "the next query loads again");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(search().vectors_used);
    assert_eq!(calls.load(Ordering::SeqCst), 2, "a loaded encoder is kept");
}

#[test]
fn a_slow_encoder_load_is_bounded() {
    use std::sync::Arc;
    let fx = Fx::search_fixture();
    embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    let services = Services::with_loader(
        Arc::new(|_: &std::path::Path| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            Ok(Box::new(SyntheticEmbedder::new()) as Box<dyn TextEmbedder>)
        }),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(60),
    );
    let started = std::time::Instant::now();
    let resp = sb_search::search_vault(
        &embedded_config(&fx),
        &fx.options(),
        &req("embedding vectors blob", 5),
        &services,
    )
    .unwrap();
    assert!(!resp.vectors_used);
    assert!(!resp.results.is_empty(), "BM25 and PPR still rank");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn garbage_collection_never_deletes_a_row_inserted_during_it() {
    let fx = Fx::search_fixture();
    let e = SyntheticEmbedder::new();
    embed_pending(&fx.storage(), &e, 32).unwrap();
    let hook = || {
        // Another process embeds a chunk this run's live snapshot does not hold.
        fx.db(Db::Vectors)
            .execute(
                "INSERT INTO vec_chunks(chunk_hash, embed_model, embed_dim, embedding) \
                 VALUES ('ffffconcurrent', ?1, 384, ?2)",
                rusqlite::params![e.model(), vectors::encode(&[0.25; DIM])],
            )
            .unwrap();
    };
    let report = vectors::embed_pending_with(&fx.storage(), &e, 32, &hook).unwrap();
    assert_eq!(report.gc_skipped, None);
    let kept = count(
        &fx.db(Db::Vectors),
        "SELECT count(*) FROM vec_chunks WHERE chunk_hash = 'ffffconcurrent'",
    );
    assert_eq!(kept, 1, "the concurrent row was never a candidate");
}

#[test]
fn garbage_collection_checks_the_index_generation() {
    let fx = Fx::search_fixture();
    let e = SyntheticEmbedder::new();
    embed_pending(&fx.storage(), &e, 32).unwrap();
    plant_stale_row(&fx, e.model());
    let hook = || {
        fx.db(Db::Search)
            .execute(
                "UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'index_generation'",
                [],
            )
            .unwrap();
    };
    let report = vectors::embed_pending_with(&fx.storage(), &e, 32, &hook).unwrap();
    assert_eq!(
        report.gc_skipped.as_deref(),
        Some("index_generation_changed")
    );
    assert_eq!(report.removed, 0);
}

#[test]
fn a_panicking_encoder_loader_does_not_wedge_retries() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    let fx = Fx::search_fixture();
    embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let services = Services::with_loader(
        Arc::new(move |_: &std::path::Path| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("simulated ONNX loader panic");
            }
            Ok(Box::new(SyntheticEmbedder::new()) as Box<dyn TextEmbedder>)
        }),
        std::time::Duration::from_secs(5),
        std::time::Duration::ZERO,
    );
    let search = || {
        sb_search::search_vault(
            &embedded_config(&fx),
            &fx.options(),
            &req("embedding vectors blob", 5),
            &services,
        )
        .unwrap()
    };
    assert!(!search().vectors_used, "panic falls back cleanly");
    assert!(search().vectors_used, "retry succeeds after panic");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn vectors_used_is_false_when_no_eligible_chunks_have_vectors() {
    let fx = Fx::search_fixture();
    embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    fx.db(Db::Vectors)
        .execute("DELETE FROM vec_chunks", [])
        .unwrap();
    let services = Services::with_embedder(Box::new(SyntheticEmbedder::new()));
    let resp = sb_search::search_vault(
        &embedded_config(&fx),
        &fx.options(),
        &req("embedding vectors blob", 5),
        &services,
    )
    .unwrap();
    assert_eq!(resp.stats.vector_rows, 0);
    assert!(!resp.vectors_used);
}

#[test]
fn vectors_used_is_false_when_no_stored_vector_has_the_query_dimension() {
    let fx = Fx::search_fixture();
    // The store holds 8-dimension vectors under the name of the 384-dimension encoder.
    embed_pending(
        &fx.storage(),
        &SyntheticEmbedder::named("synthetic-384", 8),
        32,
    )
    .unwrap();
    let services = Services::with_embedder(Box::new(SyntheticEmbedder::new()));
    let request = req("embedding vectors blob", 5);
    let resp =
        sb_search::search_vault(&embedded_config(&fx), &fx.options(), &request, &services).unwrap();
    // The rows were read, none could be scored, and the answer is the one without vectors.
    assert!(resp.stats.vector_rows > 0);
    assert!(!resp.vectors_used);
    assert!(
        resp.results
            .iter()
            .all(|h| !h.lanes.contains_key(&sb_search::fuse::Lane::Vec))
    );
    assert!(!resp.results.is_empty());
    assert_eq!(paths(&resp), paths(&fx.search(&request)));

    // Another model's rows and one row that already has the right dimension must survive.
    embed_pending(&fx.storage(), &SyntheticEmbedder::named("other-8", 8), 32).unwrap();
    let body = body_chunks(&fx);
    let db = fx.db(Db::Vectors);
    let kept: String = db
        .query_row(
            "SELECT min(chunk_hash) FROM vec_chunks WHERE embed_model = 'synthetic-384'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let marker = vectors::encode(&vec![0.5f32; DIM]);
    db.execute(
        "UPDATE vec_chunks SET embed_dim = ?1, embedding = ?2 \
         WHERE embed_model = 'synthetic-384' AND chunk_hash = ?3",
        rusqlite::params![DIM as i64, marker, kept],
    )
    .unwrap();
    let snapshot = |model: &str| -> Vec<(String, i64, Vec<u8>, f64)> {
        let mut stmt = db
            .prepare(
                "SELECT chunk_hash, embed_dim, embedding, created_at FROM vec_chunks \
                 WHERE embed_model = ?1 ORDER BY chunk_hash",
            )
            .unwrap();
        stmt.query_map([model], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let other = snapshot("other-8");
    assert_eq!(other.len() as i64, body);

    // Embedding with the real dimension encodes the incompatible rows again, and only those.
    let report = embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    assert_eq!(report.pending as i64, body - 1);
    assert_eq!(report.inserted as i64, body - 1);
    let recovered = snapshot("synthetic-384");
    assert_eq!(recovered.len() as i64, body);
    for (hash, dim, blob, _) in &recovered {
        assert_eq!(*dim, DIM as i64);
        assert_eq!(decode(blob).unwrap().len(), DIM);
        assert_eq!(*blob == marker, *hash == kept);
    }
    assert_eq!(snapshot("other-8"), other);

    // A second run finds nothing to do and rewrites nothing.
    let again = embed_pending(&fx.storage(), &SyntheticEmbedder::new(), 32).unwrap();
    assert_eq!((again.pending, again.inserted, again.batches), (0, 0, 0));
    assert_eq!(snapshot("synthetic-384"), recovered);
    assert_eq!(snapshot("other-8"), other);

    // The lane now scores the stored vectors.
    let resp =
        sb_search::search_vault(&embedded_config(&fx), &fx.options(), &request, &services).unwrap();
    assert!(resp.vectors_used);
}
