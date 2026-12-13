//! Hybrid search over the Vault index and the Stage-2 reader.
//!
//! - [`query`]: the UTF-8-neutral query normalizer and FTS5 expressions.
//! - [`eligible`]: the one eligible document set every axis ranks over.
//! - [`evidence`]: dated claims, source pointers and open questions in that same scope.
//! - [`lexical`]: Axis 1, the multi-lane FTS5 BM25 lanes (exact, prefix, exact identifier).
//! - [`graph`]: Axis 2, the structural Markdown graph and Personalized PageRank.
//! - `vectors` (`embed` feature): Axis 3, the pure-Rust BLOB vector store and cosine scan.
//! - [`fuse`]: document-level weighted reciprocal rank fusion and the diversity rule.
//! - [`search`]: Stage 1, `search_vault` previews.
//! - [`pull`]: Stage 2, `pull_note`.
//! - [`service`]: the tools over a configured Vault.

pub mod eligible;
pub mod evidence;
pub mod fuse;
pub mod graph;
pub mod lexical;
pub mod list;
pub mod pull;
pub mod query;
pub mod search;
pub mod service;
#[cfg(feature = "embed")]
pub mod vectors;

pub use crate::eligible::Filters;
pub use crate::graph::{GraphCache, GraphSummary};
pub use crate::pull::{
    MAX_BATCH_BYTES, MAX_BATCH_PULLS, PullBatch, PullBatchItem, PullOutcome, PullRefusal,
    PullRequest, Pulled, pull_note, pull_notes,
};
pub use crate::search::{Hit, SearchError, SearchRequest, SearchResponse, Section};
pub use crate::service::{Services, search_vault};

/// Whether this build carries the optional vector lane.
pub const fn vectors_enabled() -> bool {
    cfg!(feature = "embed")
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_build_has_no_vector_lane() {
        assert_eq!(super::vectors_enabled(), cfg!(feature = "embed"));
    }
}
