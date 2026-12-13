//! The read tools over a configured Vault: `search_vault` through the live view (stat check
//! and non-blocking refresh), with the optional vector lane wired from `config.toml`.
//!
//! Every call opens its own read-only connections and closes them before returning, so no
//! read transaction outlives a tool call.

use sb_core::config::Config;
use sb_core::turn::CoreOptions;
use sb_core::view;

use crate::graph::GraphCache;
use crate::search::{RankContext, SearchError, SearchRequest, SearchResponse, rank};

/// How long an interactive query waits for the encoder to load before it ranks without it.
#[cfg(feature = "embed")]
pub const EMBEDDER_INIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a failed encoder load is remembered before a query tries again.
#[cfg(feature = "embed")]
pub const EMBEDDER_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Loads an encoder for a configuration (swappable in tests).
#[cfg(feature = "embed")]
pub type EmbedderLoader = std::sync::Arc<
    dyn Fn(
            &std::path::Path,
        ) -> Result<Box<dyn crate::vectors::TextEmbedder>, crate::vectors::VectorError>
        + Send
        + Sync,
>;

#[cfg(feature = "embed")]
type Loaded = std::sync::Arc<std::sync::OnceLock<Box<dyn crate::vectors::TextEmbedder>>>;

#[cfg(feature = "embed")]
#[derive(Default)]
struct LoadState {
    /// A load still running in the background (it fills the slot when it succeeds).
    running: bool,
    /// When the last load failed or timed out.
    failed_at: Option<std::time::Instant>,
}

/// Long-lived state of a serving process: the graph cache and, with `embed`, the encoder.
pub struct Services {
    pub graph: GraphCache,
    #[cfg(feature = "embed")]
    embedder: Loaded,
    #[cfg(feature = "embed")]
    load: std::sync::Arc<std::sync::Mutex<LoadState>>,
    #[cfg(feature = "embed")]
    loader: EmbedderLoader,
    #[cfg(feature = "embed")]
    init_timeout: std::time::Duration,
    #[cfg(feature = "embed")]
    retry_after: std::time::Duration,
}

// Without `embed` only the graph cache remains and the impl could be derived.
#[cfg_attr(not(feature = "embed"), allow(clippy::derivable_impls))]
impl Default for Services {
    fn default() -> Services {
        Services {
            graph: GraphCache::default(),
            #[cfg(feature = "embed")]
            embedder: Loaded::default(),
            #[cfg(feature = "embed")]
            load: Default::default(),
            #[cfg(feature = "embed")]
            loader: std::sync::Arc::new(|state_path: &std::path::Path| {
                crate::vectors::FastEmbedder::load_local(
                    &crate::vectors::model_dir(state_path),
                    None,
                )
                .map(|e| Box::new(e) as Box<dyn crate::vectors::TextEmbedder>)
            }),
            #[cfg(feature = "embed")]
            init_timeout: EMBEDDER_INIT_TIMEOUT,
            #[cfg(feature = "embed")]
            retry_after: EMBEDDER_RETRY_AFTER,
        }
    }
}

impl Services {
    pub fn new() -> Services {
        Services::default()
    }

    /// Services with a given encoder (tests and tools that bring their own).
    #[cfg(feature = "embed")]
    pub fn with_embedder(embedder: Box<dyn crate::vectors::TextEmbedder>) -> Services {
        let services = Services::default();
        let _ = services.embedder.set(embedder);
        services
    }

    /// Services that load the encoder with `loader`, waiting at most `init_timeout` per query
    /// and retrying a failed load after `retry_after` (tests).
    #[cfg(feature = "embed")]
    pub fn with_loader(
        loader: EmbedderLoader,
        init_timeout: std::time::Duration,
        retry_after: std::time::Duration,
    ) -> Services {
        Services {
            loader,
            init_timeout,
            retry_after,
            ..Services::default()
        }
    }

    /// The encoder: the one given, else `multilingual-e5-small` loaded from a complete local
    /// snapshot in the state directory's model cache, never downloading. A query waits at most
    /// the init timeout and then ranks with BM25 and PPR alone; a failed or timed-out load is
    /// retried after the cooldown (for example once `embed-pending` fetched the model), never
    /// remembered for the life of the process.
    #[cfg(feature = "embed")]
    fn embedder(&self, config: &Config) -> Option<&dyn crate::vectors::TextEmbedder> {
        if let Some(e) = self.embedder.get() {
            return Some(e.as_ref());
        }
        let rx = {
            let mut state = self.load.lock().unwrap_or_else(|e| e.into_inner());
            if state.running
                || state
                    .failed_at
                    .is_some_and(|t| t.elapsed() < self.retry_after)
            {
                return None;
            }
            state.running = true;
            let (tx, rx) = std::sync::mpsc::channel();
            let (slot, load, loader) = (
                self.embedder.clone(),
                self.load.clone(),
                self.loader.clone(),
            );
            let state_path = config.state_path.clone();
            std::thread::spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loader(&state_path)));
                let ok = match result {
                    Ok(Ok(embedder)) => {
                        let _ = slot.set(embedder);
                        true
                    }
                    Ok(Err(_)) | Err(_) => false,
                };
                let mut state = load.lock().unwrap_or_else(|e| e.into_inner());
                state.running = false;
                state.failed_at = (!ok).then(std::time::Instant::now);
                let _ = tx.send(ok);
            });
            rx
        };
        match rx.recv_timeout(self.init_timeout) {
            Ok(true) => self.embedder.get().map(|e| e.as_ref()),
            _ => {
                let mut state = self.load.lock().unwrap_or_else(|e| e.into_inner());
                if state.failed_at.is_none() && state.running {
                    // Timed out: the load keeps running and fills the slot for a later query.
                    state.failed_at = Some(std::time::Instant::now());
                }
                None
            }
        }
    }
}

/// `search_vault` over the configured Vault.
pub fn search_vault(
    config: &Config,
    opts: &CoreOptions,
    req: &SearchRequest,
    services: &Services,
) -> Result<SearchResponse, SearchError> {
    #[cfg(feature = "embed")]
    let vectors = open_vectors(config, opts, req, services);
    #[cfg(not(feature = "embed"))]
    let _ = config;
    let view = view::open_live(opts)?;
    let _snapshot = view.read_snapshot()?;
    let conn = view.search()?;
    #[allow(unused_mut)]
    let mut ctx = RankContext::with_graph(&services.graph);
    #[cfg(feature = "embed")]
    if let Some((conn, model, vector)) = &vectors {
        ctx.vectors = Some(crate::vectors::VectorQuery {
            conn,
            model: model.clone(),
            vector: vector.clone(),
        });
    }
    let mut response = rank(conn, req, &ctx)?;
    response.index_stale = view.observed_index()?.index_stale;
    Ok(response)
}

/// The vector store and query vector, when every condition of Axis 3 holds: `embed = true`,
/// `vectors.sqlite` of this Vault exists and records the encoder's model, and the encoder
/// loads. The query is encoded here, before any index snapshot is taken.
#[cfg(feature = "embed")]
fn open_vectors(
    config: &Config,
    opts: &CoreOptions,
    req: &SearchRequest,
    services: &Services,
) -> Option<(rusqlite::Connection, String, Vec<f32>)> {
    use sb_core::storage::{self, Db};
    if !config.embed || crate::query::normalize(&req.query).is_empty() {
        return None;
    }
    let (_, common) = view::fs_git_dirs(&opts.vault_path)?;
    let id = view::stored_vault_id(&common)?;
    if !opts.state_path.join(Db::Vectors.file_name()).is_file() {
        return None;
    }
    let conn = storage::open_read_only(&opts.state_path, Db::Vectors, &id).ok()?;
    let embedder = services.embedder(config)?;
    let active = crate::vectors::active_model(&conn).ok().flatten()?;
    if active != embedder.model() {
        return None;
    }
    let vector = embedder.embed_query(&req.query).ok()?;
    Some((conn, active, vector))
}
