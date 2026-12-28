//! Inspection statistics + dump-format DTOs (relocated from the monolith's
//! `inspect/types.rs`, Wave 2 #816 E.4b Phase B).
//!
//! Pure serde DTOs: `DumpFormat` (the export-file format selector) and the
//! `EngineStatistics` tree of aggregate stats.
//!
//! `EngineSnapshot` (plus its `EmbeddingSpaceSnapshot`/`FactVectorSnapshot`
//! sub-DTOs) joined them in the S2 me-backend-sqlite carve (sub-PR 2b): the
//! backend's `stream_snapshot`/`dump_json` construct it directly and cannot
//! reach back into the facade, whose `inspect/types.rs` re-exports all of
//! these so `crate::inspect::types::*` keeps resolving for every consumer
//! (CLI/MCP import-export included).

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::types::Timestamp;
use serde::{Deserialize, Serialize};

use crate::types::{
    ConsolidationLevel, Edge, EmbeddingFingerprint, Event, Fact, LineageSnapshotEntry, ScopeNode,
    Summary,
};

/// Output format for a full engine dump.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DumpFormat {
    /// Plain JSON (uncompressed).
    Json(PathBuf),
    /// Gzip-compressed JSON. Requires the `compress-gzip` feature.
    JsonGzip(PathBuf),
    /// Zstandard-compressed JSON. Requires the `compress-zstd` feature.
    JsonZstd(PathBuf),
    /// Atomic `SQLite` backup via `VACUUM INTO` (file-backed and in-memory engines).
    Sqlite(PathBuf),
}

/// Aggregate statistics for the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatistics {
    pub facts: FactStats,
    pub edges: EdgeStats,
    pub summaries: SummaryStats,
    pub scopes: ScopeStats,
    pub events: EventStats,
    pub storage: StorageStats,
}

/// Fact-level statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactStats {
    pub total: i64,
    pub active: i64,
    pub expired: i64,
    pub pinned: i64,
    pub due: i64,
}

/// Edge-level statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeStats {
    pub total: i64,
    pub active: i64,
    pub expired: i64,
}

/// Summary-level statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryStats {
    pub total: i64,
    pub by_level: BTreeMap<ConsolidationLevel, i64>,
}

/// Scope tree statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeStats {
    pub total: i64,
    pub max_depth: i64,
}

/// Event log statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventStats {
    pub total: i64,
}

/// Storage-level statistics.
///
/// `main_db_bytes` excludes WAL/SHM sidecars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStats {
    pub page_count: i64,
    pub page_size: i64,
    pub main_db_bytes: i64,
    pub file_path: Option<String>,
}

// ---------------------------------------------------------------------------
// Snapshot (import/export wire format)
// ---------------------------------------------------------------------------

/// One embedding-space registry row in a snapshot (#622).
///
/// Carries the `embedding_spaces` table content so the embedding identity survives a
/// dump→restore. Before #622 the identity was a `config` row (`embedding_meta`) that
/// round-tripped through the generic config copy; it now lives in its own table, so it is
/// serialized explicitly here. A pre-#622 snapshot has no `embedding_spaces` field — restore
/// falls back to translating the legacy `embedding_meta` config value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingSpaceSnapshot {
    /// Space name (PK); `"default"` for the degenerate single space.
    pub name: String,
    /// Lifecycle status TEXT: `active` / `populating` / `deprecated`.
    pub status: String,
    /// The canonical identity tuple, flattened to the row's identity columns.
    #[serde(flatten)]
    pub fingerprint: EmbeddingFingerprint,
}

/// One `fact_vectors` row in a snapshot (#623 background reconstruction).
///
/// Carries a **non-active** space's per-fact vector: the `populating` space's
/// vectors mid-reconstruction, or a `deprecated` space's vectors retained for
/// rollback after a promote. The **active** space's vectors stay in
/// `facts[].embedding` (the [`EngineSnapshot::facts`] rows are unchanged), so this
/// section is purely additive — a pre-#623 snapshot has no `fact_vectors` field
/// and restore defaults it empty.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactVectorSnapshot {
    /// Owning fact id (FK → `facts.id`).
    pub fact_id: i64,
    /// Owning space name (FK → `embedding_spaces.name`).
    pub space_id: String,
    /// The stored vector.
    pub embedding: Vec<f32>,
}

/// One `lifecycle_receipts` row in a snapshot (#1025): a delivery's idempotency key, with the
/// event it stored or the metadata of the body it quarantined.
///
/// A restore keeps the keys, so a client's resend after a restore is still a `duplicate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleReceiptSnapshot {
    /// The machine the token named.
    pub machine: String,
    /// `ME-Event-Id`, as sent.
    pub event_id: String,
    /// The SHA-256 of the body: 64 lowercase hex digits.
    pub body_sha256: String,
    /// When the server received it.
    pub received_at: Timestamp,
    /// The stored event (FK → `events.id`); `None` for a quarantined body.
    pub event_row: Option<i64>,
    /// The ME call record the event's result named (FK → `events.id`).
    pub call_event: Option<i64>,
    /// The quarantine record; `None` for a stored event. Exactly one of this and `event_row`.
    pub quarantine: Option<serde_json::Value>,
}

/// One `lifecycle_segments` row in a snapshot (#1025): a session segment, whose ended row is
/// the checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleSegmentSnapshot {
    /// The row's id, kept by a restore.
    pub id: i64,
    /// The machine the session ran on.
    pub machine: String,
    /// The session's identifier.
    pub session_id: String,
    /// The segment's number within the session, from 1.
    pub number: i64,
    /// The order key of its first event, as text.
    pub start_key: String,
    /// The order key of its last event, as text.
    pub last_key: String,
    /// When the server received the session's latest event.
    pub received_at: Timestamp,
    /// Events per kind.
    pub counts: serde_json::Value,
    /// Main-agent prompts and stops: more than 0 makes an ended segment a checkpoint.
    pub main_turns: i64,
    /// The order key of its last main-agent final message.
    pub final_key: Option<String>,
    /// The memory made from it (FK → `facts.id`).
    pub final_fact: Option<i64>,
    /// How it ended; `None` while it is open.
    pub ended_by: Option<String>,
    /// When it ended.
    pub ended_at: Option<Timestamp>,
}

/// One `prompts` row in a snapshot (#1339): a main-agent prompt kept for `recall`, with its
/// vector and where the drain stands with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptSnapshot {
    /// The prompt's event (FK → `events.id`), which is also its key.
    pub event_id: i64,
    /// The scope it is filed under (FK → `scopes.id`).
    pub scope_id: i64,
    /// The machine the session ran on.
    pub machine: String,
    /// The session's identifier.
    pub session_id: String,
    /// When it was sent.
    pub at: Timestamp,
    /// Its searchable text.
    pub content: String,
    /// The text's hash, as the fact store computes it.
    pub content_hash: String,
    /// Its vector; empty while it waits for one.
    pub embedding: Vec<f32>,
    /// The digest of the embedding identity that made the vector, or refused the text.
    pub embedded_by: Option<String>,
    /// Attempts that ended in a retry.
    pub attempts: u32,
    /// When the drain may take it next.
    pub next_attempt_at: Timestamp,
    /// The last error, already redacted.
    pub last_error: Option<String>,
    /// When the embedder refused it for good under `embedded_by`.
    pub failed_at: Option<Timestamp>,
}

/// Logical content-schema version of an [`EngineSnapshot`] — **backend-independent**.
///
/// A snapshot is a portable `serde_json` blob of `me-types` DTOs, so its compatibility gate
/// answers *"can this build deserialize and restore these DTOs?"*, a question about the
/// **DTO shape** and not about any backend's migration history. It is stamped on write
/// (`EngineSnapshot::schema_version`) and checked on read; both sides MUST use **this**
/// constant, so they cannot drift apart. It is the twin of `ARCHIVE_SCHEMA_VERSION` (the
/// `archive`-gated `types::archive` module) for the `.pak` format (#976, #977).
///
/// # Why this is not a backend's schema version
///
/// The write side used to stamp the live store's `schema_version` and the read side compared it
/// to `SQLite`'s `CURRENT_SCHEMA_VERSION`. Those are *physical migration counters*, and they are
/// not comparable across backends: Postgres numbers its own chain (`CURRENT_PG_SCHEMA_VERSION`
/// = 1, and its docs forbid "syncing" the two). A Postgres dump would stamp 1 and pass a gate
/// numbered on `SQLite`'s scale, so the check was a no-op for that backend.
///
/// # Why the value is 19 and not 1
///
/// The numbering is **inherited, deliberately**. Every snapshot written to date stamps the then-
/// current `SQLite` schema version (19 at the time of this constant), and the read gate rejects a
/// stamp *greater* than what this build supports. Restarting at 1 would make every snapshot
/// already on disk read as "from the future" and be refused. The sequence advances only when
/// the snapshot **content schema** changes in a way an older reader cannot consume; the
/// `engine_snapshot_serde_shape_is_pinned` test reddens on any change to that shape.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 19;

/// Complete snapshot of engine state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub schema_version: u32,
    pub storage_epoch: u16,
    pub embed_dim: usize,
    pub facts: Vec<Fact>,
    pub edges: Vec<Edge>,
    pub summaries: Vec<Summary>,
    pub scopes: Vec<ScopeNode>,
    pub events: Vec<Event>,
    /// Lineage records for promoted wisdom facts (Phase 5a).
    /// Absent in pre-v8 snapshots — defaults to empty.
    #[serde(default)]
    pub lineage: Vec<LineageSnapshotEntry>,
    /// Embedding-space registry rows (#622). Absent in pre-#622 snapshots — defaults to
    /// empty, and restore then reconstructs the identity from the legacy `embedding_meta`
    /// config value.
    #[serde(default)]
    pub embedding_spaces: Vec<EmbeddingSpaceSnapshot>,
    /// `fact_vectors` rows for the non-active embedding spaces (#623). Absent in
    /// pre-#623 snapshots — defaults to empty (the active vectors live in
    /// `facts[].embedding`, so an old snapshot loses nothing).
    #[serde(default)]
    pub fact_vectors: Vec<FactVectorSnapshot>,
    /// The forget retraction's tombstones (#1023). Absent in pre-v16 snapshots — defaults
    /// to empty. Without them a restored store would let forgotten content back in and could
    /// not unforget.
    #[serde(default)]
    pub tombstones: Vec<super::Tombstone>,
    /// The lifecycle route's receipts (#1025). Absent in pre-v18 snapshots — defaults to empty.
    /// Without them a restored store would take a resent event twice and lose its quarantine
    /// count.
    #[serde(default)]
    pub lifecycle_receipts: Vec<LifecycleReceiptSnapshot>,
    /// The lifecycle route's segments (#1025). Absent in pre-v18 snapshots — defaults to empty.
    #[serde(default)]
    pub lifecycle_segments: Vec<LifecycleSegmentSnapshot>,
    /// The prompts kept for `recall` (#1339). Absent in older snapshots: defaults to empty, and
    /// `index-prompts` builds them again from the events.
    #[serde(default)]
    pub prompts: Vec<PromptSnapshot>,
    pub config: BTreeMap<String, String>,
    /// The store's id high-water marks, `sqlite_sequence` as `table → seq` (#1131): the
    /// highest id each table ever gave, erased and archived rows included. A restore starts
    /// each table's ids above it, so no id is reused. Absent, so empty, in a pre-#1131
    /// snapshot, which restores its marks from its surviving rows.
    #[serde(default)]
    pub sequences: BTreeMap<String, i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot with every collection populated, as the dump writes it.
    const GOLDEN: &str = r#"{
        "schema_version": 19,
        "storage_epoch": 1,
        "embed_dim": 2,
        "facts": [{"id":1,"content":"c","content_hash":"h","embedding":[0.5,0.25],"fact_type":"Semantic",
            "t_created":"2026-01-01T00:00:00Z","t_expired":null,"t_valid":null,"t_invalid":null,
            "source_event_id":null,"base_importance":0.5,"access_count":0,
            "last_accessed":"2026-01-01T00:00:00Z","metadata":{},"scope_id":1,"is_pinned":false,
            "importance_score":0.0,"surfaced_at":null}],
        "edges": [{"id":1,"source_fact_id":1,"target_fact_id":1,"relation_type":"supplements","weight":1.0,
            "t_created":"2026-01-01T00:00:00Z","t_expired":null,"scope_id":1}],
        "summaries": [{"id":1,"content":"s","embedding":[0.5,0.25],"level":"Local","source_fact_ids":[1],
            "created_at":"2026-01-01T00:00:00Z","scope_id":1}],
        "scopes": [{"id":1,"parent_id":null,"label":"root","depth":0}],
        "events": [{"id":1,"timestamp":"2026-01-01T00:00:00Z","event_type":"Interaction","payload":{},
            "source":"s","session_id":null,"scope_id":1,"origin_node_id":"n","sequence_id":0,
            "created_at":null,"event_revision":1}],
        "lineage": [{"lineage_id":1,"wisdom_fact_id":1,"source_fact_ids":[1],"provenance":{"source_count":1,
            "session_count":1,"date_range_start":"2026-01-01T00:00:00Z","date_range_end":"2026-01-01T00:00:00Z",
            "confidence":0.5,"method_version":"v","representative_ids":[1]}}],
        "embedding_spaces": [{"name":"default","status":"active","model":"m","provider":"p","dim":2,
            "matryoshka_base_dim":null,"element_type":"float32","served":{"artifact_sha256":"a","pooling":"mean",
            "normalization":"l2","max_input_tokens":512}}],
        "fact_vectors": [{"fact_id":1,"space_id":"default","embedding":[0.5,0.25]}],
        "tombstones": [{"fact_id":1,"content_hash":"h","reason":null,"forgotten_at":"2026-01-01T00:00:00Z",
            "record_event_id":null,"prior_t_expired":null,"prior_t_invalid":null}],
        "lifecycle_receipts": [{"machine":"m","event_id":"e","body_sha256":"0","received_at":"2026-01-01T00:00:00Z",
            "event_row":null,"call_event":null,"quarantine":null}],
        "lifecycle_segments": [{"id":1,"machine":"m","session_id":"s","number":1,"start_key":"a","last_key":"b",
            "received_at":"2026-01-01T00:00:00Z","counts":{},"main_turns":0,"final_key":null,"final_fact":null,
            "ended_by":null,"ended_at":null}],
        "prompts": [{"event_id":1,"scope_id":1,"machine":"m","session_id":"s","at":"2026-01-01T00:00:00Z",
            "content":"c","content_hash":"h","embedding":[],"embedded_by":null,"attempts":0,
            "next_attempt_at":"2026-01-01T00:00:00Z","last_error":null,"failed_at":null}],
        "config": {"k":"v"},
        "sequences": {"facts":1}
    }"#;

    /// Pins the serialized shape of [`EngineSnapshot`] and every DTO it embeds (#977), the
    /// snapshot twin of `archive_pak_serde_shape_is_pinned`.
    ///
    /// [`SNAPSHOT_SCHEMA_VERSION`] used to move with `SQLite`'s migration counter, so a DTO change
    /// bumped it by accident. As a backend-independent constant it moves only when someone bumps
    /// it, so this test puts the decision into the structure: a field renamed, removed or added
    /// anywhere in the snapshot changes the re-serialized JSON and reddens it.
    ///
    /// If it fails, the question is: **can an older reader still consume this shape?** If not,
    /// bump [`SNAPSHOT_SCHEMA_VERSION`]. If it can (e.g. a new `#[serde(default)]` field an older
    /// reader ignores), update the golden above and say why in the commit message.
    #[test]
    fn engine_snapshot_serde_shape_is_pinned() {
        let golden: serde_json::Value = serde_json::from_str(GOLDEN).expect("golden is JSON");
        let snapshot: EngineSnapshot = serde_json::from_str(GOLDEN).expect("golden deserializes");
        assert_eq!(
            serde_json::to_value(&snapshot).expect("snapshot serializes"),
            golden,
            "EngineSnapshot's serialized shape changed — bump SNAPSHOT_SCHEMA_VERSION if older \
             readers cannot consume it, or update GOLDEN and justify the compat"
        );
        assert_eq!(snapshot.schema_version, SNAPSHOT_SCHEMA_VERSION);
    }

    /// The golden above holds one variant of each enum; a renamed variant it does not hold would
    /// still make an older reader fail on a snapshot that carries it. Each `match` below is
    /// exhaustive on purpose: a new variant does not compile until its wire name, and with it the
    /// compatibility decision (bump [`SNAPSHOT_SCHEMA_VERSION`] or not), is written down here.
    #[test]
    fn snapshot_enum_wire_names_are_pinned() {
        use crate::types::{ConsolidationLevel, EventType, FactType, RelationType};

        fn event(v: &EventType) -> &'static str {
            match v {
                EventType::Interaction => "Interaction",
                EventType::ToolCall => "ToolCall",
                EventType::MemoryOp => "MemoryOp",
                EventType::SystemEvent => "SystemEvent",
                EventType::OutcomeSignal => "OutcomeSignal",
            }
        }
        fn fact(v: FactType) -> &'static str {
            match v {
                FactType::Episodic => "Episodic",
                FactType::Semantic => "Semantic",
                FactType::Procedural => "Procedural",
            }
        }
        fn level(v: &ConsolidationLevel) -> &'static str {
            match v {
                ConsolidationLevel::Local => "Local",
                ConsolidationLevel::Cluster => "Cluster",
                ConsolidationLevel::Global => "Global",
            }
        }
        // `Custom` is an open string: only the named variants have a fixed wire name.
        fn relation(v: &RelationType) -> &str {
            match v {
                RelationType::CoSession => "co_session",
                RelationType::Supplements => "supplements",
                RelationType::Contradicts => "contradicts",
                RelationType::Supersedes => "supersedes",
                RelationType::Custom(s) => s,
            }
        }
        fn wire<T: Serialize>(v: &T) -> String {
            serde_json::to_value(v)
                .unwrap()
                .as_str()
                .expect("a string")
                .to_owned()
        }

        for v in [
            EventType::Interaction,
            EventType::ToolCall,
            EventType::MemoryOp,
            EventType::SystemEvent,
            EventType::OutcomeSignal,
        ] {
            assert_eq!(wire(&v), event(&v));
        }
        for v in [FactType::Episodic, FactType::Semantic, FactType::Procedural] {
            assert_eq!(wire(&v), fact(v));
        }
        for v in [
            ConsolidationLevel::Local,
            ConsolidationLevel::Cluster,
            ConsolidationLevel::Global,
        ] {
            assert_eq!(wire(&v), level(&v));
        }
        for v in [
            RelationType::CoSession,
            RelationType::Supplements,
            RelationType::Contradicts,
            RelationType::Supersedes,
        ] {
            assert_eq!(wire(&v), relation(&v));
        }
    }
}
