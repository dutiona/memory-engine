//! Consolidation outputs: cluster/global summaries + wisdom-promotion lineage.
//!
//! Folds `store/summaries.rs` + `store/lineage.rs`. Lineage is Phase-5 wisdom
//! provenance (which facts a wisdom fact was synthesized from) — a consolidation
//! *output*, so it lives here.

use async_trait::async_trait;

use me_types::error::Result;
use me_types::types::{
    ConsolidationLevel, LineageRecord, LineageSnapshotEntry, NewLineageRecord, NewSummary,
    PromotionProvenance, Summary,
};

/// Consolidation outputs: summaries + wisdom lineage.
///
/// # Errors
/// Every method returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage)
/// on a backend failure (or [`NotFound`](me_types::error::MemoryError::NotFound) /
/// [`Lineage`](me_types::error::MemoryError::Lineage) where applicable).
#[async_trait]
pub trait ConsolidationStore: Send + Sync {
    // --- summaries ---
    async fn insert_summary(&self, summary: &NewSummary) -> Result<i64>;
    async fn get_summary(&self, id: i64) -> Result<Summary>;
    async fn list_summaries_by_level(&self, level: &ConsolidationLevel) -> Result<Vec<Summary>>;
    async fn list_all_summaries(&self) -> Result<Vec<Summary>>;
    /// Stream every summary to `f` — the O(1)-peak-memory dump primitive.
    async fn for_each_summary(
        &self,
        f: &mut (dyn FnMut(Summary) -> Result<()> + Send),
    ) -> Result<()>;
    async fn delete_summaries_by_level(&self, level: &ConsolidationLevel) -> Result<usize>;

    // --- lineage ---
    async fn insert_lineage(
        &self,
        record: &NewLineageRecord,
        provenance: &PromotionProvenance,
    ) -> Result<i64>;
    async fn insert_lineage_raw(&self, entry: &LineageSnapshotEntry) -> Result<()>;
    async fn get_lineage_by_wisdom_fact(
        &self,
        wisdom_fact_id: i64,
    ) -> Result<(LineageRecord, PromotionProvenance)>;
    async fn get_lineage_source_fact_ids(&self, wisdom_fact_id: i64) -> Result<Vec<i64>>;
    async fn delete_lineage(&self, wisdom_fact_id: i64) -> Result<bool>;
    async fn has_lineage(&self, wisdom_fact_id: i64) -> Result<bool>;
    /// Stream every lineage row to `f` — the snapshot/export dump primitive.
    /// (`LineageStore` has no `list_all` today, so this is the full-scan.)
    async fn for_each_lineage(
        &self,
        f: &mut (dyn FnMut(LineageSnapshotEntry) -> Result<()> + Send),
    ) -> Result<()>;

    // -------------------------------------------------------------------------
    // Stage A atomic port method (Fork B, §3 of the #631 plan)
    // -------------------------------------------------------------------------

    /// Atomically apply a validated [`CycleReport`](me_types::types::cycle_report::CycleReport)'s DB-touching deltas in a
    /// single `rusqlite` transaction, returning the supersede-edge triples that
    /// the engine must mirror into its in-memory graph after commit.
    ///
    /// ## Push-down scope (full push-down — plan §3 + §6.6)
    ///
    /// This method receives a **pre-validated** report (the engine's pure-Rust
    /// `validate_report` runs on the already-held write connection before calling
    /// this). Both `validate_report` AND `apply` move below the seam in a single
    /// transaction, so the original self-deadlock (a separate read guard would be
    /// needed for validation on an in-memory engine) is avoided — the single
    /// `block_write` closure owns both phases.
    ///
    /// ## `Promote` variant blocker — PARTIAL push-down
    ///
    /// `CycleDelta::Promote` calls `promote_in_conn`, which calls
    /// `ensure_scope_with_conn`, which writes to `self.scope_tree` — engine-owned
    /// in-memory state that is not accessible below the seam. Full push-down of
    /// the `Promote` variant is therefore **blocked** until Stage E wires the
    /// engine to use the port for scope resolution.
    ///
    /// **Decision (Stage A):** the `Promote` variant's promotion + lineage insert
    /// are handled below the seam (the `FactStore`/`LineageStore` writes), but
    /// scope resolution for a non-None `req.scope` must be performed by the engine
    /// before calling this method and passed as a resolved `scope_id`. Since the
    /// existing `engine/cycle/apply.rs` always passes `scope: None` for promoted
    /// wisdom (root scope = 1), this is a no-op in practice — the verbatim
    /// push-down uses `scope_id = 1` for all promotions, matching the current
    /// behavior exactly.
    ///
    /// ## Embedding identity (ADR-0015 §3, #1062)
    ///
    /// A report whose `AddFact` or `Synthesize` deltas carry vectors must declare their
    /// identity in `report.embedding_fingerprint`: `None` is refused with
    /// `CycleError::UndeclaredEmbedding` before the transaction, and inside it a blank
    /// store is refused (#613) and a declaration that differs from the store's identity is
    /// refused with `MemoryError::EmbeddingModelMismatch`, before any delta writes.
    ///
    /// ## Inside one visibility class (ADR-0022 §3 and §5, #1277)
    ///
    /// With `class`, the report may only touch the class's Home. The whole report is refused,
    /// and nothing is written, when
    ///
    /// - a delta or `processed_ids` names a fact filed elsewhere, or a new fact would be
    ///   (`CycleError::OutsideClass`), which covers a fact moved since the cycle ran;
    /// - a `Quarantine`, a `Supersede` or a `Synthesize` would retire a memory that was not
    ///   captured (`CycleError::UserWritten`).
    ///
    /// A `Promote` files its copy at the Home instead of at root, and the store-wide
    /// `last_dream_cycle_at` and `dream_cycle_history` stay as they are. The processed facts are
    /// marked as without a class: that mark alone keeps the next run from taking them again.
    ///
    /// The checks and the writes must see one state. `SQLite` has it from its single write
    /// connection; a backend with concurrent writers must check inside the transaction.
    ///
    /// ## Contract
    ///
    /// `Ok ⟹ all sub-ops committed; Err ⟹ store byte-identical (tx rolled back)`.
    ///
    /// **Exactly one exception:** `Err(MemoryError::IndexInconsistent)` is returned
    /// *after* the cycle deltas are durably committed — it signals the durable write
    /// succeeded but a post-commit in-memory vector (HNSW) index update tripped a
    /// structural invariant (rebuild the index; do **not** retry the write, which would
    /// duplicate the applied deltas). Every *other* `Err` variant preserves the
    /// byte-identical guarantee (nothing was written).
    ///
    /// The caller is responsible for:
    /// - `CycleError` business validation (pure-Rust, no conn needed)
    /// - HNSW `notify_insert`/`notify_expire` (fired post-commit, engine-side)
    /// - Mirroring supersede edges into the in-memory graph (from the return value)
    ///
    /// ## Returns
    ///
    /// `(apply_result, supersede_edges, expired_ids, to_index)` where:
    /// - `apply_result` — the `ApplyResult` filled during apply
    /// - `supersede_edges` — `Vec<(new_id, old_id, edge_id)>` for graph mirroring
    /// - `expired_ids` — ids of all expired facts (for HNSW tombstoning)
    /// - `to_index` — `(fact_id, embedding)` pairs for HNSW `notify_insert`
    async fn apply_cycle_deltas_atomic(
        &self,
        report: &me_types::types::cycle_report::CycleReport,
        embed_dim: usize,
        upcaster_registry: &crate::upcaster::UpcasterRegistry,
        class: Option<me_types::types::VisibilityClass>,
    ) -> Result<(
        me_types::types::cycle_report::ApplyResult,
        Vec<(i64, i64, i64)>,
        Vec<i64>,
        Vec<(i64, Vec<f32>)>,
    )>;

    // -------------------------------------------------------------------------
    // Stage E — three-pass consolidation read/write seams (#409). The engine
    // owns the lock-free `compute_plan` (consumer IO offloaded via spawn_blocking);
    // these two methods bracket it with the brief read snapshot and the atomic
    // write apply, keeping all SQL below the port.
    // -------------------------------------------------------------------------

    /// Phase 1 — load the consolidation read snapshot under a brief read lock.
    /// Wraps `consolidation::load_snapshot`, preserving the #659 over-both-caps
    /// short-circuit (no embedding-BLOB materialization when the corpus is over
    /// both caps). It reads the consolidation generation, the dedup watermark (a fact id,
    /// #1080) and the highest fact id before the active set.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Conflict`](me_types::error::MemoryError::Conflict) if
    /// `config` fails validation, [`MemoryError::Migration`](me_types::error::MemoryError::Migration)
    /// if the stored watermark or generation cannot be parsed, or
    /// [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a read failure.
    async fn load_consolidation_snapshot(
        &self,
        config: me_traits::ConsolidationConfig,
    ) -> Result<me_types::types::consolidation::Snapshot>;

    /// Phase 3 — apply a fully-computed `ConsolidationPlan`
    /// in a single transaction, firing the post-commit HNSW `notify_expire` for the
    /// ids it actually expired (Stage B). A plan whose generation no longer matches the
    /// store's writes nothing and returns zero counts (#1080); otherwise the dedup watermark
    /// advances to the plan's highest fact id when dedup ran, no fact was vectorless and no
    /// survivor was lost.
    ///
    /// # Returns
    ///
    /// `(ConsolidationStats, actually_expired)` — the engine reconciles its in-memory
    /// graph against `actually_expired` post-commit (a concurrent writer may have
    /// pre-empted some of the plan's expirations in the read→write gap).
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a write
    /// failure or [`MemoryError::Serialization`](me_types::error::MemoryError::Serialization)
    /// on a summary serialization failure.
    async fn apply_plan(
        &self,
        plan: me_types::types::consolidation::ConsolidationPlan,
    ) -> Result<(me_traits::ConsolidationStats, Vec<i64>)>;

    /// Atomically promote a pre-built wisdom fact + its lineage record in one
    /// transaction — the standalone `promote()` write path. Resolves `scope_path`
    /// inside the transaction (returning any newly-created scope ids for the engine
    /// to cache), guards that the store has a recorded embedding identity
    /// (#613/#615) equal to `declared`, the identity of `fact.embedding`
    /// (`MemoryError::EmbeddingModelMismatch` otherwise), inserts the pinned fact and
    /// its lineage record, and fires the post-commit HNSW `notify_insert` (Stage B).
    /// The provenance is already injected into `fact.metadata` engine-side;
    /// `fact.scope_id` is a placeholder patched from the resolved `scope_path`.
    ///
    /// Content a forget's tombstone blocks (#1023) is refused with `Conflict(Forgotten)`
    /// and nothing is written; [`apply_cycle_deltas_atomic`](Self::apply_cycle_deltas_atomic)
    /// instead skips such a `Promote`, `AddFact` or `Synthesize` delta and counts it in
    /// `ApplyResult::blocked`.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ all sub-ops committed; Err ⟹ store byte-identical (tx rolled back)`.
    ///
    /// **Exactly one exception:** `Err(MemoryError::IndexInconsistent)` is returned
    /// *after* the promoted fact + lineage are durably committed — it signals the
    /// durable write succeeded but the post-commit in-memory vector (HNSW) index update
    /// tripped a structural invariant (rebuild the index; do **not** retry the write,
    /// which would duplicate the promotion). Every *other* `Err` variant preserves the
    /// byte-identical guarantee (nothing was written).
    ///
    /// # Returns
    ///
    /// `(PromotionResult, scope_ids_to_cache)`.
    async fn promote_atomic(
        &self,
        fact: &me_types::types::NewFact,
        scope_path: Option<&str>,
        source_fact_ids: &[i64],
        provenance: &me_types::types::PromotionProvenance,
        declared: &me_types::types::EmbeddingFingerprint,
    ) -> Result<(me_types::types::PromotionResult, Vec<i64>)>;

    // -------------------------------------------------------------------------
    // The nightly job (#1289): what a unit writes and what the next run takes again.
    // -------------------------------------------------------------------------

    /// Commit one unit of the nightly job in one transaction: the deltas of `record.applied`,
    /// the dream-cycle mark of every memory of `record.read`, the mark of every segment of
    /// `record.segments`, and the record itself. Returns the unit as kept, with its ID.
    ///
    /// The kept copy also says the base importance each rescoring replaced
    /// (`ReportedDelta::before`). What the record holds, refused or observed is kept and not
    /// acted on. The store-wide `last_dream_cycle_at` and `dream_cycle_history` stay as they
    /// are, and no vector changes.
    ///
    /// # Errors
    ///
    /// Nothing is written on any error.
    ///
    /// - [`CycleError::OutsideClass`](me_types::error::CycleError::OutsideClass) when
    ///   `record.home` is not the class's Home, an applied delta names a memory the unit did not
    ///   read, or a memory it read is filed elsewhere;
    /// - `CycleError::NeedsApproval` when an applied delta is neither a rescoring nor an outcome
    ///   tag;
    /// - [`MemoryError::Internal`](me_types::error::MemoryError::Internal) when the record names a
    ///   failure: such a row is [`keep_failed_unit`](Self::keep_failed_unit)'s;
    /// - `CycleError::UnknownFact`, `CycleError::AlreadyExpired` (a memory an applied delta
    ///   names) and `CycleError::AdjustmentOutOfRange`;
    /// - [`MemoryError::NotFound`](me_types::error::MemoryError::NotFound) when a segment is not
    ///   one that ended and has no mark;
    /// - `MemoryError::Storage` on a backend failure.
    async fn commit_nightly_unit(
        &self,
        class: me_types::types::VisibilityClass,
        record: &me_types::types::nightly::UnitRecord,
        embed_dim: usize,
        upcaster_registry: &crate::upcaster::UpcasterRegistry,
    ) -> Result<me_types::types::nightly::RunUnit>;

    /// Keep the record of a failed unit, alone: a unit can fail before it has a class. Returns
    /// the record's ID.
    ///
    /// # Errors
    ///
    /// `MemoryError::Internal` when the record names no failure or carries an applied delta,
    /// `MemoryError::Storage` on a backend failure.
    async fn keep_failed_unit(&self, record: &me_types::types::nightly::UnitRecord) -> Result<i64>;

    /// Decide the held proposal at `unit`/`position` of the nightly job, for the owner (#1396):
    /// apply it, reject it, or revert it once applied. The change and the record of the decision
    /// are one transaction: there is no effect without its record and no record without its
    /// effect, and a proposal is decided once.
    ///
    /// "Changed since the report" is judged on the store as it is: each memory the proposal names
    /// exists, is not expired, is still valid and is filed at the unit's Home; a copy to retire
    /// is captured, not pinned, and has the text of the memory kept once both are folded; a
    /// memory to promote is not pinned, no active pinned memory of the Home has its text, and no
    /// forget blocks it. A revert undoes only what the decision wrote, while it stands as
    /// written. `promotions` says whether a promotion may be applied at all.
    ///
    /// `Ok` means the decision is kept, with what the vector index said afterwards
    /// ([`Decided::index`](me_types::types::nightly::Decided)); its failure does not undo the
    /// decision.
    ///
    /// # Errors
    ///
    /// Nothing is written on any error.
    ///
    /// - [`MemoryError::NotFound`](me_types::error::MemoryError::NotFound) when the unit holds
    ///   no proposal at `position`;
    /// - [`CycleError::Proposal`](me_types::error::CycleError::Proposal) with the refusal;
    /// - `MemoryError::Storage` on a backend failure.
    async fn decide_nightly_proposal(
        &self,
        unit: i64,
        position: usize,
        act: me_types::types::nightly::ProposalAct,
        embed_dim: usize,
        promotions: bool,
    ) -> Result<me_types::types::nightly::Decided>;

    /// The proposal held at `unit`/`position`, as its unit kept it; `None` when there is none.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    async fn nightly_held(
        &self,
        unit: i64,
        position: usize,
    ) -> Result<Option<me_types::types::nightly::ReportedDelta>>;

    /// For each of `deltas`, whether the owner already decided the change it makes, at any
    /// address: a retirement of the same memory, or a promotion of the same memory or of one
    /// with the text of a decided promotion's memory in the same Home.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    async fn nightly_decided(
        &self,
        deltas: &[me_types::types::cycle_report::CycleDelta],
    ) -> Result<Vec<bool>>;

    /// The Homes whose latest kept unit was full or failed, in scope ID order.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    async fn nightly_backlog(&self) -> Result<Vec<i64>>;

    /// The names of what `units` point at: each Home's scope path, and the session of each
    /// segment one of them lists without a summary. An ID whose row is gone has no entry.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    async fn nightly_names(
        &self,
        units: &[me_types::types::nightly::RunUnit],
    ) -> Result<me_types::types::nightly::RunNames>;
}
