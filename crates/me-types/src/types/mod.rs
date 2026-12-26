//! Core domain types, split by concept (#401). Flat re-exports preserve the
//! `crate::types::*` public API.
mod activity;
/// Cold-storage archive DTOs (`ArchiveManifestEntry`).
#[cfg(feature = "archive")]
pub mod archive;
mod cognitive;
/// Consolidation-pipeline seam types.
pub mod consolidation;
/// Dream-cycle report DTOs (the delta-based `CycleReport` vocabulary, R7).
pub mod cycle_report;
mod embed_queue;
mod events;
mod facts;
/// Inspection statistics + dump-format DTOs.
pub mod inspect;
mod lane;
/// The harness-neutral lifecycle record and ADR-0020 §5's segment rule (#1025).
///
/// Namespaced, never flat-re-exported: the vocabulary of one route, not of the engine at large.
pub mod lifecycle;
/// `MemoryQuery` — relocated from `me-query` (Wave 2 #816 / S4, sub-PR 3a).
///
/// Private: re-exported as the single canonical path [`crate::types::search::MemoryQuery`]
/// rather than flat/duplicated here (this module itself is private, so it cannot carry a
/// resolvable public intra-doc link back to its own contents).
mod memory_query;
/// The nightly derived job's vocabulary (#1289).
///
/// Namespaced, never flat-re-exported: the vocabulary of one job, not of the engine at large.
pub mod nightly;
mod predicate;
mod provenance;
/// Prune policy (`PrunePolicy`) and output (`PruneStats`).
pub mod pruning;
mod redaction;
mod relation;
mod retraction;
mod scope;
/// Search/query result vocabulary (`SearchResult`/`SearchQuery`/`QueryResponse`…).
pub mod search;
/// Snapshot DTOs (the serde sidecar projections).
///
/// Kept as a namespaced submodule rather than flat-re-exported: these are internal
/// wire types, not part of the flat `crate::types::*` public vocabulary.
pub mod snapshot;
mod timestamp;

pub use activity::*;
pub use cognitive::*;
pub use embed_queue::*;
pub use events::*;
pub use facts::*;
pub use lane::*;
pub use predicate::MetadataPredicate;
pub use provenance::*;
pub use redaction::*;
pub use relation::*;
pub use retraction::*;
pub use scope::*;
pub use timestamp::{Duration, ParseTimestampError, Timestamp};
