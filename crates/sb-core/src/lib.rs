//! Single-writer Vault core.
//!
//! - [`documents`][]: placing Vault paths, reading documents, and judging them alone, against the
//!   corpus, and as a change set.
//! - [`plan_gate`][]: slice state transitions and the order and dependency rules of plans.
//! - [`storage`][]: the four SQLite WAL databases and the Vault identity.
//! - [`config`][]: `config.toml`.
//! - [`digest`][]: the canonical `input_digest` of a change request.
//! - [`sqlite`][] and [`fs_exchange`][]: the storage floor guard and the atomic-exchange primitive.
//! - [`vault`][]: the safe walk and reader of the Vault working tree.
//! - [`git`][] and [`lock`][]: Git subprocess plumbing and the Vault-scoped writer lock.
//! - [`index`][]: the canonical chunker and the synchronous `search.sqlite` projection.
//! - [`evidence`][]: the sourced, dated records of a note's `sb-evidence` blocks, their
//!   validation and their rows in the index.
//! - [`session`][]: session identity and followups.
//! - [`turn`][]: the atomic write turn, publication and crash recovery.
//! - [`view`][]: the read side shared by [`health`][] and [`context`][]: index freshness,
//!   followups and proposals, never writing `state.sqlite`.
//! - [`health`][], [`context`][], [`rules`][] and [`history`][]: the read commands.
//! - [`proposals`][]: the diff-manifest proposals, their approval, rejection and withdrawal, and
//!   the human-presence guard.
//! - [`metrics`][]: best-effort local observability in `metrics.sqlite`.
//! - [`record`][]: the record check: the acknowledged state of the repositories a project owns,
//!   its trailer, its cache and whether a checkout holds unrecorded work.
//! - [`scaffold`][]: embedded starter templates.

pub mod audit;
pub mod config;
pub mod context;
pub mod digest;
pub mod documents;
pub mod evidence;
pub mod fs_exchange;
pub mod git;
pub mod health;
pub mod history;
pub mod index;
pub mod lock;
pub mod metrics;
pub mod organize;
pub mod plan_gate;
pub mod proposals;
pub mod record;
pub mod rules;
pub mod scaffold;
pub mod session;
pub mod sqlite;
pub mod storage;
pub mod timeline;
pub mod turn;
pub mod vault;
pub mod view;
pub mod wording;
