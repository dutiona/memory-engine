//! Backend lifecycle: migrations, schema version, read-only validation, the
//! capability probe, and the embedding-fingerprint identity surface.
//!
//! *Constructing* a backend (open flags, pool URL, init DDL, the `VACUUM INTO`
//! backup, generic config K/V) is backend-specific and stays **off** this shared
//! port. The embedding-fingerprint methods *are* on the port: they are live engine
//! behavior (open/write/promotion read & write the fingerprint), so omitting them
//! would force the engine to reach through to `SQLite`.

use async_trait::async_trait;

use crate::capabilities::BackendCapabilities;
use me_types::error::Result;
use me_types::types::{EmbeddingFingerprint, PromoteOutcome};

/// Backend lifecycle the engine drives post-open.
///
/// Mixes one **synchronous** method (`capabilities` — fixed at open, not a
/// per-call round-trip) with the async lifecycle ones; legal under
/// `#[async_trait]`.
///
/// # Errors
/// Async methods return [`MemoryError::Storage`](me_types::error::MemoryError::Storage)
/// on a backend failure, or [`MemoryError::Migration`](me_types::error::MemoryError::Migration)
/// for a migration/compatibility failure. The fingerprint methods add two:
/// [`record_embedding_fingerprint_if_absent`](Self::record_embedding_fingerprint_if_absent)
/// returns [`MemoryError::EmbeddingDimension`](me_types::error::MemoryError::EmbeddingDimension)
/// when `candidate.dim` disagrees with the recorded (or expected) identity, and
/// [`require_embedding_fingerprint_present`](Self::require_embedding_fingerprint_present)
/// returns [`MemoryError::Internal`](me_types::error::MemoryError::Internal) when no
/// fingerprint has been recorded yet (the open-time identity guard).
#[async_trait]
pub trait SchemaManager: Send + Sync {
    /// Run all pending migrations to the current schema version. Idempotent at HEAD.
    async fn migrate(&self) -> Result<()>;
    /// The schema version currently recorded in the store.
    async fn schema_version(&self) -> Result<u32>;
    /// Read-only compatibility check (the read-only open path): validate epoch +
    /// version + config-table presence **without** writing. Errs if the store needs
    /// migration but cannot be written.
    async fn validate_schema_version(&self) -> Result<()>;
    /// Probe backend capabilities. **Synchronous** — capabilities are fixed at open.
    fn capabilities(&self) -> BackendCapabilities;

    // --- embedding-fingerprint identity (transcribes `store::embedding_meta`) ---
    /// Load the persisted embedding fingerprint, if any.
    async fn load_embedding_fingerprint(&self) -> Result<Option<EmbeddingFingerprint>>;
    /// Persist (overwrite) the embedding fingerprint.
    async fn store_embedding_fingerprint(&self, fp: &EmbeddingFingerprint) -> Result<()>;
    /// Record `candidate` if none is stored yet; otherwise return the stored one.
    /// Validates `candidate.dim == expected_dim`.
    async fn record_embedding_fingerprint_if_absent(
        &self,
        candidate: &EmbeddingFingerprint,
        expected_dim: usize,
    ) -> Result<EmbeddingFingerprint>;
    /// Require a fingerprint to be present (the open-time identity guard).
    async fn require_embedding_fingerprint_present(&self) -> Result<()>;

    // -------------------------------------------------------------------------
    // Config accessors: the engine's config reads and the cycle watermarks, over the
    // backend-private `store::schema::{get,set}_config`.
    // -------------------------------------------------------------------------

    /// Read a config value by key. Returns `None` if the key is absent.
    ///
    /// Delegates to `store::schema::get_config`.
    async fn get_config(&self, key: &str) -> Result<Option<String>>;

    /// Write a config value (upsert).
    ///
    /// Delegates to `store::schema::set_config`. Returns `MemoryError::ReadOnly`
    /// if the backend was opened in read-only mode.
    async fn set_config(&self, key: &str, value: &str) -> Result<()>;

    /// Add to the store-wide redaction totals (#1024), both in one transaction; a zero leaves
    /// its total as it is. An absent total reads as 0.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::ReadOnly` if the backend was opened in read-only mode.
    async fn add_redaction_counts(&self, redacted: u64, stubbed: u64) -> Result<()>;

    // -------------------------------------------------------------------------
    // Stage E (cutover) snapshot seam — engine-projection persistence.
    //
    // The engine's in-memory `graph` + `scope_tree` projections are cached to a
    // backend-managed sidecar so re-open can skip the full DB rebuild. The
    // engine owns those projections but cannot reach the backend-private
    // fingerprint + index state (e.g. `SQLite`'s HNSW), so snapshot *assembly*
    // lives below the seam: the engine hands its two projections down and the
    // backend folds in its own fingerprint + index. HNSW never crosses the port.
    // (Snapshot *load* runs concretely during `open_storage` — before the
    // backend is shared as `Arc<dyn StorageBackend>` — because restoring a
    // backend-private index needs `&mut self`.)
    // -------------------------------------------------------------------------

    /// Persist the engine's in-memory projections to a backend-managed sidecar,
    /// keyed by the backend's current state fingerprint.
    ///
    /// Returns `Ok(true)` when a snapshot was written; `Ok(false)` when the
    /// backend has no durable snapshot location (in-memory or read-only). A
    /// backend without a sidecar mechanism (e.g. a future `PgBackend`) returns
    /// `Ok(false)`.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// fingerprint read or sidecar write failure.
    ///
    /// Takes the snapshots **by value**: the engine builds them fresh at
    /// `close()` and discards them, so ownership moves straight through the
    /// backend's blocking boundary (no deep-clone of a large graph).
    async fn write_engine_snapshot(
        &self,
        graph: me_types::types::snapshot::GraphSnapshot,
        scope_tree: me_types::types::snapshot::ScopeTreeSnapshot,
    ) -> Result<bool>;

    // -------------------------------------------------------------------------
    // Stage E (cutover) inspection ports — relocate the raw-`&Connection` free
    // functions in the facade's `inspect` module below the seam. The engine lost its pool, so
    // these methods supply their own db-path / fingerprint from backend-private
    // state. HNSW + driver types never cross the port.
    // -------------------------------------------------------------------------

    /// Compute aggregate engine statistics (fact/edge/summary/scope/event counts
    /// + storage metrics). Replaces `inspect::statistics::compute_statistics`; the
    /// backend supplies its own db path for [`StorageStats::file_path`](me_types::types::inspect::StorageStats::file_path).
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// backend failure.
    async fn statistics(&self) -> Result<me_types::types::inspect::EngineStatistics>;

    /// Export full engine state to a file in the requested [`DumpFormat`](me_types::types::inspect::DumpFormat).
    ///
    /// Relocates `inspect::dump::{dump_json,_gzip,_zstd,dump_sqlite}` below the
    /// seam: the JSON variants stream via a read connection; the `Sqlite`
    /// (`VACUUM INTO`) variant routes through the write connection so a read-only
    /// backend rejects it with [`MemoryError::ReadOnly`](me_types::error::MemoryError::ReadOnly). Feature-gated compression
    /// dispatch lives in the impl, keeping this trait surface `#[cfg]`-free.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Io`](me_types::error::MemoryError::Io) on filesystem
    /// failure, [`MemoryError::Conflict`](me_types::error::MemoryError::Conflict) if a
    /// dump target resolves to the live database or a directory,
    /// [`MemoryError::NotImplemented`](me_types::error::MemoryError::NotImplemented) for
    /// a compression format whose feature is disabled, [`MemoryError::ReadOnly`](me_types::error::MemoryError::ReadOnly) for
    /// the `Sqlite` format on a read-only backend, or
    /// [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a backend failure.
    async fn dump_state(
        &self,
        embed_dim: usize,
        format: me_types::types::inspect::DumpFormat,
    ) -> Result<()>;

    /// Read-only check that a candidate embedding fingerprint is compatible with
    /// the store's recorded identity (the #614/#615 eager fail-fast). Delegates to
    /// `store::embedding_meta::check_compatible`.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::EmbeddingModelMismatch`](me_types::error::MemoryError::EmbeddingModelMismatch)
    /// if an identity is recorded and `candidate` differs from it, or
    /// [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a backend failure.
    async fn check_embedding_compatible(&self, candidate: &EmbeddingFingerprint) -> Result<()>;

    /// Execute a raw SQL statement or batch against the backend — no parameter
    /// binding, no result. A **test-only** escape hatch (#727) for failure
    /// injection and fixture setup the typed port cannot express: e.g.
    /// `DROP TABLE archive_manifest` to force a commit failure (the CWE-459
    /// orphan-`.pak` cleanup guard), or an `UPDATE` that downgrades an event's
    /// stored revision to exercise replay-time upcasting (#543).
    ///
    /// Gated to the `test-util` feature so it never reaches the public API. It is a
    /// **feature**, not `cfg(test)`: `cfg(test)` is per-crate — never set for a
    /// dependency — so it cannot expose a cross-crate method.
    ///
    /// The default body only reports `NotImplemented`, so enabling the feature adds no
    /// required trait item: Cargo features are additive and unify across a build, so a
    /// backend compiled without its own `test-util` (a mixed `-p` selection) must still
    /// implement the trait (#1224). A backend overrides it behind its own `test-util`.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// SQL or backend failure, [`MemoryError::ReadOnly`](me_types::error::MemoryError::ReadOnly)
    /// on a read-only backend, or
    /// [`MemoryError::NotImplemented`](me_types::error::MemoryError::NotImplemented) from a
    /// backend built without its own `test-util` feature.
    #[cfg(feature = "test-util")]
    async fn raw_exec(&self, _sql: &str) -> Result<()> {
        Err(me_types::error::MemoryError::NotImplemented(
            "raw_exec: this backend was built without its own `test-util` feature".into(),
        ))
    }

    // -------------------------------------------------------------------------
    // Background reconstruction (#623) — shadow-space backfill mechanism.
    //
    // Pure DB ops. The engine drives the embedding (off the write lock, under
    // `spawn_blocking`) and calls these to open / fill / inspect a `populating`
    // space's `fact_vectors`. The embedder never crosses the port — the backend
    // does no network/LLM work. `promote_space` is the atomic promote (#623 D6).
    // These sit on `SchemaManager` (not a new supertrait) because reconstruction
    // *is* the embedding-identity lifecycle this trait already owns.
    // -------------------------------------------------------------------------

    /// Open a `populating` shadow space `name` carrying `fingerprint` — the
    /// registry row a background reconstruction backfills before the atomic
    /// promote. Its status is forced to `populating`, so it coexists with the
    /// current active space without tripping the single-active partial index.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// `name` collision or write failure, or
    /// [`MemoryError::Internal`](me_types::error::MemoryError::Internal) if the
    /// dimension overflows `i64`.
    async fn begin_populating_space(
        &self,
        name: &str,
        fingerprint: &EmbeddingFingerprint,
    ) -> Result<()>;

    /// Next window of facts still lacking a vector in `space` (cursorless
    /// anti-join): `(fact_id, content)` pairs with `fact_id > after_id`,
    /// id-ordered, capped at `limit`. An empty window means the space is fully
    /// backfilled. Covers every fact, expired or not (the homogeneity invariant —
    /// see `store::fact_vectors`).
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// backend failure, or [`MemoryError::Internal`](me_types::error::MemoryError::Internal)
    /// if `limit` overflows `i64`.
    async fn next_backfill_window(
        &self,
        space: &str,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<(i64, String)>>;

    /// Idempotently write a batch of `(fact_id, embedding)` rows into `space`
    /// (`ON CONFLICT(fact_id, space_id) DO NOTHING`). Returns the number of rows
    /// **actually inserted** (a conflict counts as 0), so a crash-resume replay
    /// reports 0 new writes.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// backend or foreign-key failure (an unregistered `space` or unknown
    /// `fact_id`).
    async fn write_backfill_batch(&self, space: &str, rows: Vec<(i64, Vec<f32>)>) -> Result<usize>;

    /// Count facts that hold a vector and still lack one in `space`. `0` means fully
    /// backfilled — the promote completeness gate (#623 D6). A fact without a vector
    /// (#1021) is not counted: the promote leaves one the new provider rejected as it is
    /// (#1081).
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// backend failure.
    async fn count_unbackfilled(&self, space: &str) -> Result<usize>;

    /// Atomically promote the `populating` space to active (#623 D6): in one
    /// transaction, retain the old active vectors for rollback, copy-swap the
    /// populating vectors into `facts.embedding` for the facts that have one, and flip
    /// the registry status (the identity flip), clearing the dedup watermark and bumping
    /// the consolidation generation (#1080). A fact without a vector and without a
    /// populating one keeps no vector and its deferred-embedding queue row, and is listed
    /// in [`PromoteOutcome::without_vector`]. Dimension-agnostic since #742: a
    /// different-dim populating space promotes too, and the engine fences its handle
    /// until it reopens at the new dimension; the width invariant is the engine-side
    /// backfill's per-vector check.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Internal`](me_types::error::MemoryError::Internal) if there is no
    /// active space, the populating space is missing or not `populating`, or the
    /// completeness gate fails, or
    /// [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a backend
    /// failure (which rolls the transaction back).
    async fn promote_space(&self, populating: &str) -> Result<PromoteOutcome>;

    /// Mark `name` `deprecated` — abandon a `populating` space mid-reconstruction
    /// or retire a space. Idempotent.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
    /// backend failure.
    async fn deprecate_space(&self, name: &str) -> Result<()>;
}
