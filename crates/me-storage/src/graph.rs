//! The core knowledge-graph trait: facts, edges, and the scope hierarchy.
//!
//! Folds the surveyed `FactStore` + `EdgeStore` + `ScopeStore` surface. Scopes
//! fold in because `scope_id` is an FK on facts/edges (they partition the graph,
//! not an independent concern). Method names are **entity-suffixed**
//! (`insert_fact`/`insert_edge`/`insert_scope`) because folding three stores into
//! one trait collides the bare `insert`/`get`/`list_active` names. The
//! `pub(crate)` originals (`merge_metadata`, `mark_dream_cycled`,
//! `list_undreamt_in_period`) become public trait methods — the trait *is* the
//! crate-internal access boundary.

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use me_types::types::Timestamp;

use crate::FactFilter;

use me_types::error::Result;
use me_types::types::EmbedQueueStatus;
use me_types::types::EmbeddingFingerprint;
use me_types::types::{
    Edge, EmbeddingFailure, EventFilter, Fact, FactScoringRow, FactType, NewEdge, NewEvent,
    NewFact, NextEmbedding, ScopeNode, SessionFact,
};

/// Collect the first `limit` facts matching `keep` from an importance-ordered listing that
/// cannot filter, `limit` rows per read.
///
/// `list_page(n, seen)` returns exactly `n` facts by descending importance, none of them
/// in `seen`, or every unseen fact when fewer remain; each page's ids join `seen`, so the
/// next read continues where this one stopped. A page shorter than requested ends the
/// walk. `seen` is passed by value so the returned future need not borrow from the walk.
/// The walk reads the listing once per `limit` rows and copies `seen` per read, so it
/// suits a fallback, not a hot path: backends should filter in their own query.
///
/// # Errors
/// Returns the first error `list_page` returns.
///
/// # Examples
///
/// ```
/// use me_storage::page_filtered_by_importance;
///
/// # async fn demo() -> Result<(), me_types::error::MemoryError> {
/// // An empty listing ends the walk after one read, whatever the filter.
/// let kept = page_filtered_by_importance(3, |_| true, |_page, _seen| async { Ok(vec![]) }).await?;
/// assert!(kept.is_empty());
/// # Ok(())
/// # }
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(demo()).unwrap();
/// ```
pub async fn page_filtered_by_importance<Fut>(
    limit: usize,
    keep: impl Fn(&Fact) -> bool,
    list_page: impl Fn(usize, HashSet<i64>) -> Fut,
) -> Result<Vec<Fact>>
where
    Fut: Future<Output = Result<Vec<Fact>>>,
{
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    while kept.len() < limit {
        let page = list_page(limit, seen.clone()).await?;
        let exhausted = page.len() < limit;
        seen.extend(page.iter().map(|f| f.id));
        kept.extend(page.into_iter().filter(&keep));
        if exhausted {
            break;
        }
    }
    kept.truncate(limit);
    Ok(kept)
}

/// What [`FactGraph::select_archive_candidates`] reads, in one read transaction.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveCandidates {
    /// Expired, non-pinned facts.
    pub facts: Vec<Fact>,
    /// The edges whose both endpoints are in `facts`.
    pub edges: Vec<Edge>,
    /// The store's active embedding identity, `None` if it records none: the identity
    /// the candidates' vectors were made under, read with them so a reconstruction cannot
    /// fall between the two reads (#1061).
    pub embedding_identity: Option<EmbeddingFingerprint>,
}

/// Outcome of [`FactGraph::ingest_bootstrap_batch_atomic`].
///
/// Distinguishes a batch that committed from one the under-lock idempotency guard
/// short-circuited, so the caller can report `sessions_skipped` faithfully without a
/// sentinel (an empty flag `Vec` is ambiguous — it also means "an empty batch was
/// ingested"). See the method's `skip_if_present` contract.
#[derive(Debug)]
pub enum BootstrapIngestOutcome {
    /// The `skip_if_present` filter matched an existing event **under the write lock**,
    /// so nothing was written and the savepoint was released empty.
    Skipped,
    /// The batch committed. One [`ImportOutcome`] per input fact, in `facts` order.
    Ingested(Vec<ImportOutcome>),
}

/// What an idempotent import did with one fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportOutcome {
    /// A new row, with this id.
    Created(i64),
    /// An active fact with the same content in the same scope, reinforced.
    Reinforced(i64),
    /// A forget's tombstone blocks the content and no active twin exists: nothing written.
    Blocked,
}

/// What a write that names scope paths returns.
///
/// The event it appended, and the nodes below root of every path it named, read inside its
/// transaction, so the caller caches them with no storage read after the commit.
#[derive(Debug)]
pub struct ScopedWrite {
    /// The id of the appended event.
    pub id: i64,
    /// The nodes of the named paths, root excluded.
    pub chain: Vec<ScopeNode>,
}

/// Core knowledge graph: facts, edges, the scope hierarchy.
///
/// All methods are async (boxed via `async_trait`): the `SQLite` backend wraps
/// sync `rusqlite` in `spawn_blocking`; a Postgres backend is natively async. No
/// SQL or driver type crosses this boundary — filtering is expressed via explicit
/// params / [`crate::FactFilter`], results are domain types from
/// [`me_types::types`].
///
/// # Scope filtering (`scope_ids` — read the contract, it is non-uniform)
/// The `scope_ids: &[i64]` parameter has a **method-dependent empty-slice
/// meaning** inherited from the concrete store surface, and a backend MUST
/// preserve it exactly (the #632 conformance suite pins it):
/// - **Empty slice = ALL scopes** (filter disabled): [`list_pinned_facts`](Self::list_pinned_facts),
///   [`list_due_facts`](Self::list_due_facts), [`next_due_time`](Self::next_due_time),
///   [`list_facts_by_importance_score`](Self::list_facts_by_importance_score),
///   [`list_active_facts_by_session`](Self::list_active_facts_by_session),
///   [`list_active_facts_in_period`](Self::list_active_facts_in_period),
///   [`list_undreamt_facts_in_period`](Self::list_undreamt_facts_in_period).
/// - **Empty slice = NO scopes** (empty result): [`list_facts_by_scopes_importance`](Self::list_facts_by_scopes_importance),
///   [`list_facts_by_scopes_recent`](Self::list_facts_by_scopes_recent),
///   [`list_active_facts_by_metadata_key_recent`](Self::list_active_facts_by_metadata_key_recent).
/// - [`get_facts`](Self::get_facts) takes a [`crate::FactFilter`], whose `Some(empty)` scope set
///   matches nothing, not the `&[i64]` conventions above. A by-id read that must see expired or
///   foreign rows uses [`get_fact`](Self::get_fact).
///
/// [`list_dormant_facts`](Self::list_dormant_facts) makes the choice explicit in
/// the type (`Option<&[i64]>`: `None` = all scopes). A future API-hardening pass
/// may unify this (e.g. a `ScopeSelector` type) — tracked separately; A1 mirrors
/// the existing contract verbatim.
///
/// # Errors
/// Every method returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage)
/// wrapping a [`StorageError`](me_types::error::StorageError) on a backend failure,
/// or a more specific `MemoryError` variant where applicable (e.g.
/// [`NotFound`](me_types::error::MemoryError::NotFound) for a missing id).
#[async_trait]
pub trait FactGraph: Send + Sync {
    // --- facts: write ---
    /// Insert a fact. Gated (#1023): content a forget's tombstone blocks is refused with
    /// `Conflict(Forgotten)`.
    async fn insert_fact(&self, fact: &NewFact) -> Result<i64>;
    async fn expire_fact(&self, id: i64, now: Timestamp) -> Result<()>;
    /// Bi-temporally expire **and** invalidate a fact (set both `t_expired` and
    /// `t_invalid`) — conflict resolution's `Update`/`Delete` semantics. Fires the
    /// post-commit HNSW `notify_expire`, like [`expire_fact`](Self::expire_fact).
    async fn expire_and_invalidate_fact(&self, id: i64, now: Timestamp) -> Result<()>;
    async fn set_fact_pinned(&self, id: i64, pinned: bool) -> Result<()>;
    async fn update_fact_base_importance(&self, id: i64, base_importance: f64) -> Result<()>;
    async fn update_fact_importance_score(&self, id: i64, score: f64) -> Result<()>;
    async fn increment_fact_access(&self, id: i64, now: Timestamp) -> Result<()>;
    async fn merge_fact_metadata(&self, id: i64, patch: &serde_json::Value) -> Result<()>;
    async fn mark_facts_dream_cycled(
        &self,
        ids: &[i64],
        cycle_id: u64,
        now: Timestamp,
    ) -> Result<()>;
    async fn stamp_facts_surfaced(
        &self,
        fact_ids: &[i64],
        now: Timestamp,
    ) -> Result<Vec<(i64, Timestamp)>>;

    // --- facts: read (single / batch / full scan) ---
    async fn get_fact(&self, id: i64) -> Result<Fact>;
    /// The facts among `ids` that `filter` admits, read in one statement, keyed by id.
    ///
    /// An id that is missing or not admitted is absent. `filter` only narrows `ids`, never
    /// widens them: a `filter.ids` intersects, and `Some(empty)` scope ids match nothing. Search
    /// hydrates its candidates under its channels' filter narrowed to the query's valid time
    /// (ADR-0021 §5), so a fact that left that filter after a channel read, or is not valid at
    /// the query's instant or period, is not served.
    async fn get_facts(&self, ids: &[i64], filter: &FactFilter) -> Result<HashMap<i64, Fact>>;
    async fn list_all_facts(&self) -> Result<Vec<Fact>>;
    /// Stream every fact (including expired) to `f`, one row at a time — the
    /// O(1)-peak-memory primitive behind the JSON dump/export path. The callback
    /// is `Send` so the `#[async_trait]` boxed future stays `Send`.
    async fn for_each_fact(&self, f: &mut (dyn FnMut(Fact) -> Result<()> + Send)) -> Result<()>;
    async fn max_caller_written_fact_id(&self) -> Result<Option<i64>>;

    // --- facts: read (filtered / scored lists — explicit params, NOT FactFilter) ---
    async fn list_active_facts(&self, limit: Option<usize>) -> Result<Vec<Fact>>;
    async fn list_active_facts_scoring(&self) -> Result<Vec<FactScoringRow>>;
    async fn list_active_facts_at(&self, valid_at: Timestamp) -> Result<Vec<Fact>>;
    /// List dormant facts (active, non-pinned, `importance_score < threshold`,
    /// temporally valid **as of `as_of`**). `as_of` is the injected wall-clock
    /// instant — the facade passes [`Timestamp::now`](me_types::types::Timestamp::now) — so backends
    /// never read the clock themselves and temporal behavior is deterministically
    /// testable (#327). `scope_ids` `None` = all scopes, `Some` = those scopes.
    async fn list_dormant_facts(
        &self,
        importance_threshold: f64,
        scope_ids: Option<&[i64]>,
        as_of: Timestamp,
    ) -> Result<Vec<Fact>>;
    async fn list_facts_by_scope_importance(
        &self,
        scope_id: i64,
        limit: usize,
    ) -> Result<Vec<Fact>>;
    async fn list_facts_by_scopes_importance(
        &self,
        scope_ids: &[i64],
        min_importance: f64,
        limit: usize,
        exclude_ids: &HashSet<i64>,
    ) -> Result<Vec<Fact>>;
    /// Active facts with `importance_score >= min_score` by descending importance, minus
    /// `exclude`, which applies before `limit`: exactly `limit` facts unless fewer remain.
    /// [`list_filtered_facts_by_importance`](Self::list_filtered_facts_by_importance)'s
    /// fallback pages on that guarantee. Empty `scope_ids` selects all scopes.
    async fn list_facts_by_importance_score(
        &self,
        scope_ids: &[i64],
        min_score: f64,
        limit: usize,
        exclude: &HashSet<i64>,
    ) -> Result<Vec<Fact>>;
    /// List active facts by descending importance, applying type and pin filters
    /// before the limit. Empty `scope_ids` selects all scopes. Backends should
    /// override the fallback to apply both filters in the database; the fallback
    /// pages [`list_facts_by_importance_score`](Self::list_facts_by_importance_score)
    /// `limit` rows at a time, so it never reads more than one page at once.
    ///
    /// # Errors
    /// Returns a storage error if the listing fails.
    async fn list_filtered_facts_by_importance(
        &self,
        scope_ids: &[i64],
        min_score: f64,
        limit: usize,
        fact_type: Option<FactType>,
        pinned_only: bool,
    ) -> Result<Vec<Fact>> {
        page_filtered_by_importance(
            limit,
            |f| (!pinned_only || f.is_pinned) && fact_type.is_none_or(|ft| f.fact_type == ft),
            |page, seen| async move {
                self.list_facts_by_importance_score(scope_ids, min_score, page, &seen)
                    .await
            },
        )
        .await
    }
    /// List active pinned facts, ordered by `importance_score` DESC, capped at
    /// `limit` (pushed to the backend so embedding BLOBs past the cap are never
    /// materialized — #395). `None` retrieves all pinned facts — consistent with
    /// [`list_due_facts`](Self::list_due_facts) and
    /// [`list_active_facts`](Self::list_active_facts). `scope_ids` empty = **all
    /// scopes** (see the trait-level contract).
    async fn list_pinned_facts(&self, scope_ids: &[i64], limit: Option<usize>)
    -> Result<Vec<Fact>>;
    /// List active facts "due now" (`t_valid <= now`, not bi-temporally
    /// invalidated), ordered by `t_valid` ASC. `exclude` is an id set removed in
    /// the backend (empty = no exclusion); `limit` caps the result in the backend
    /// (`None` = uncapped, the scheduling contract). Pushing both down (#396)
    /// avoids materializing and decoding embedding BLOBs the caller would discard.
    /// `scope_ids` empty = **all scopes** (see the trait-level contract).
    async fn list_due_facts(
        &self,
        now: Timestamp,
        scope_ids: &[i64],
        exclude: &[i64],
        limit: Option<usize>,
    ) -> Result<Vec<Fact>>;
    async fn next_due_time(&self, now: Timestamp, scope_ids: &[i64]) -> Result<Option<Timestamp>>;
    async fn list_facts_by_scopes_recent(
        &self,
        scope_ids: &[i64],
        limit: usize,
        exclude_ids: &HashSet<i64>,
    ) -> Result<Vec<Fact>>;
    /// List active facts in `scope_ids` whose metadata has top-level `marker_key`
    /// (non-null), most-recent first. `scope_ids` empty = **no scopes** (see the
    /// trait-level scope-filtering contract).
    ///
    /// **Precondition (security):** `marker_key` MUST be a non-empty
    /// `[A-Za-z0-9_]+` identifier — it is interpolated into the backend's JSON
    /// path, so a backend MUST reject anything else with
    /// [`MemoryError::Conflict`](me_types::error::MemoryError::Conflict) rather than
    /// build the query (the seam preserves the `SQLite` impl's injection guard).
    async fn list_active_facts_by_metadata_key_recent(
        &self,
        scope_ids: &[i64],
        marker_key: &str,
        limit: usize,
    ) -> Result<Vec<Fact>>;
    async fn list_active_facts_in_period(
        &self,
        start: Timestamp,
        end: Timestamp,
        scope_ids: &[i64],
        fact_type: Option<&FactType>,
    ) -> Result<Vec<Fact>>;
    async fn list_undreamt_facts_in_period(
        &self,
        start: Timestamp,
        end: Timestamp,
        scope_ids: &[i64],
        fact_type: Option<&FactType>,
    ) -> Result<Vec<Fact>>;
    async fn list_active_facts_by_session(
        &self,
        session_id: &str,
        scope_ids: &[i64],
    ) -> Result<Vec<SessionFact>>;

    // --- edges ---
    async fn insert_edge(&self, edge: &NewEdge) -> Result<i64>;
    async fn get_edge(&self, id: i64) -> Result<Edge>;
    /// Soft-expire a single edge by setting its `t_expired`. Idempotency guard:
    /// only an *active* edge is affected, so `Ok(())` always means this call
    /// transitioned an active edge to expired.
    ///
    /// Returns [`MemoryError::NotFound`](me_types::error::MemoryError::NotFound) if
    /// no active edge with `id` exists (unknown id, or already expired) — the
    /// write affected 0 rows. Mirrors [`expire_fact`](Self::expire_fact); a
    /// backend MUST honor this rows-affected contract. The `SQLite` impl honors
    /// it; cross-backend conformance coverage (a `#632`-style arm) is a `#635`
    /// follow-up.
    async fn expire_edge(&self, id: i64, now: Timestamp) -> Result<()>;
    async fn expire_edges_by_fact(&self, fact_id: i64, now: Timestamp) -> Result<usize>;
    async fn list_all_edges(&self) -> Result<Vec<Edge>>;
    /// Stream every edge (including expired) to `f` — the streaming dump primitive.
    async fn for_each_edge(&self, f: &mut (dyn FnMut(Edge) -> Result<()> + Send)) -> Result<()>;
    async fn list_active_edges(&self) -> Result<Vec<Edge>>;
    async fn list_active_edges_by_source(&self, source_fact_id: i64) -> Result<Vec<Edge>>;
    async fn list_active_edges_by_target(&self, target_fact_id: i64) -> Result<Vec<Edge>>;
    async fn edge_exists_active(
        &self,
        source_fact_id: i64,
        target_fact_id: i64,
        relation_type: &str,
    ) -> Result<bool>;
    async fn list_active_edge_pairs_by_facts(
        &self,
        fact_ids: &[i64],
        relation_type: &str,
    ) -> Result<HashSet<(i64, i64)>>;

    // --- scopes ---
    async fn get_scope(&self, id: i64) -> Result<ScopeNode>;
    async fn find_scope_by_label(&self, parent_id: i64, label: &str) -> Result<Option<ScopeNode>>;
    async fn insert_scope(&self, parent_id: i64, label: &str, depth: i64) -> Result<ScopeNode>;
    async fn ensure_scope_path(&self, path: &str) -> Result<i64>;
    async fn list_all_scopes(&self) -> Result<Vec<ScopeNode>>;
    /// Stream every scope to `f` — the streaming dump primitive.
    async fn for_each_scope(
        &self,
        f: &mut (dyn FnMut(ScopeNode) -> Result<()> + Send),
    ) -> Result<()>;

    // -------------------------------------------------------------------------
    // Stage A atomic port methods (Fork B, §3 of the #631 plan)
    // -------------------------------------------------------------------------

    /// Atomically stamp the embedding identity (fingerprint) and insert one fact,
    /// in a single `rusqlite` transaction.
    ///
    /// Ungated (#1023), as [`insert_fact_deferred`](Self::insert_fact_deferred) is: it
    /// serves the single explicit assertion with its vector (`add-fact`), which a forget's
    /// tombstone never blocks.
    ///
    /// The caller (`insert_fact_with_embedding`) is responsible for:
    /// - scope resolution (done before the call, autocommit-separate by design)
    /// - HNSW `notify_insert` (fired post-call, engine-side, on success)
    ///
    /// # Contract
    ///
    /// `Ok ⟹ all sub-ops committed; Err ⟹ store byte-identical (tx rolled back)`.
    ///
    /// **Exactly one exception:** `Err(MemoryError::IndexInconsistent)` is returned
    /// *after* the fact is durably committed — it signals the durable write succeeded
    /// but the post-commit in-memory vector (HNSW) index update tripped a structural
    /// invariant (rebuild the index; do **not** retry the write, which would duplicate
    /// the fact). Every *other* `Err` variant preserves the byte-identical guarantee
    /// (nothing was written).
    ///
    /// The `stamp_fn` closure is called **inside** the transaction before the
    /// fact is inserted — it must either record-if-absent or verify the identity,
    /// depending on the call site (live provider vs precomputed fingerprint). A
    /// failing `stamp_fn` rolls back the entire transaction, so a vector is never
    /// committed without an established, matching identity (the #614 guard).
    ///
    /// # Returns
    ///
    /// The assigned `fact_id` on success.
    async fn insert_fact_atomic(
        &self,
        fact: &NewFact,
        fingerprint: &me_types::types::EmbeddingFingerprint,
        expected_dim: usize,
    ) -> Result<i64>;

    /// Atomically insert a batch of facts in a savepoint, returning their ids and
    /// the scope ids that need to be cached engine-side.
    ///
    /// The **scope split** (plan §3): scope resolution and `ScopeStore::ensure_path`
    /// run inside the savepoint and are returned as `scope_ids_to_cache` so the
    /// engine can update `scope_tree.write()` **after** the successful commit,
    /// preventing cache desync on rollback.
    ///
    /// Gated (#1023): one entry whose content a forget's tombstone blocks refuses the
    /// whole batch with `Conflict(Forgotten)`.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ all sub-ops committed; Err ⟹ store byte-identical (savepoint rolled back)`.
    ///
    /// **Exactly one exception:** `Err(MemoryError::IndexInconsistent)` is returned
    /// *after* the whole batch is durably committed — it signals the durable write
    /// succeeded but a post-commit in-memory vector (HNSW) index update tripped a
    /// structural invariant (rebuild the index; do **not** retry the write, which
    /// would duplicate the batch). Every *other* `Err` variant preserves the
    /// byte-identical guarantee (nothing was written).
    ///
    /// # Returns
    ///
    /// `(fact_ids, scope_ids_to_cache)` — `fact_ids` in the same order as `facts`;
    /// `scope_ids_to_cache` is the deduplicated set of **new** scope ids resolved
    /// inside the savepoint that the engine must insert into `scope_tree`.
    async fn insert_facts_batch_atomic(
        &self,
        facts: &[NewFact],
        scope_paths: &[Option<String>],
        fingerprint: &me_types::types::EmbeddingFingerprint,
        expected_dim: usize,
    ) -> Result<(Vec<i64>, Vec<i64>)>;

    /// Atomically insert co-session edges (deduplicating against existing ones)
    /// for the given list of fact ids, in a single transaction.
    ///
    /// The `now` timestamp is passed in so the engine controls the clock
    /// (consistent with the surrounding engine logic).
    ///
    /// The caller is responsible for:
    /// - Resolving `scope_ids` from the scope tree (done before the call)
    /// - Updating the in-memory graph with the returned edge triples after the call
    ///
    /// # Contract
    ///
    /// `Ok ⟹ all sub-ops committed; Err ⟹ store byte-identical`.
    ///
    /// # Returns
    ///
    /// `Vec<(edge_id, src_fact_id, tgt_fact_id)>` — the new edges created (empty
    /// if all candidate pairs already had an active co-session edge).
    async fn insert_cosession_edges_atomic(
        &self,
        fact_ids: &[i64],
        relation: &str,
        weight: f64,
        scope_id: i64,
        now: Timestamp,
    ) -> Result<Vec<(i64, i64, i64)>>;

    /// Atomically execute an arbitrated conflict-resolution write plan in ONE
    /// transaction — the former conflict-resolution path, now encapsulated below
    /// the storage seam.
    ///
    /// The consumer [`ConflictArbiter`](me_traits::ConflictArbiter) decision is
    /// made engine-side **before** this call; this method performs only the DB
    /// writes the decision implies, all-or-nothing, so a mid-sequence failure can
    /// never leave a partial bi-temporal state (e.g. an old fact expired+invalidated
    /// with no inserted successor):
    /// - `Add`: insert `new_fact`, then a `relation` edge (new → old).
    /// - `Update`: expire+invalidate `old_id`, cascade-expire its edges, insert
    ///   `new_fact`, then a `relation` edge (new → old).
    /// - `Delete`: expire+invalidate `old_id`, cascade-expire its edges.
    /// - `Noop`: no writes (returns `(None, None)`).
    ///
    /// The edge's `scope_id`/`t_created` are taken from `new_fact.scope_id`/`now`;
    /// `relation` is the engine's stable relation string (unused for Delete/Noop).
    ///
    /// # Contract
    ///
    /// `Ok ⟹ all sub-ops committed; Err ⟹ store byte-identical (tx rolled back)`.
    /// Any HNSW sidecar notification fires **post-commit** inside the impl. The
    /// engine mirrors the in-memory graph from the returned ids **after** this
    /// returns `Ok` (no lock held across the await).
    ///
    /// **Exactly one exception to byte-identical:** `Err(MemoryError::IndexInconsistent)`
    /// is returned *after* the write is durably committed — it signals the durable
    /// write (Add/Update insert) succeeded but the post-commit in-memory vector (HNSW)
    /// index update tripped a structural invariant (rebuild the index; do **not** retry
    /// the write, which would duplicate the fact). Every *other* `Err` variant preserves
    /// the byte-identical guarantee (nothing was written).
    ///
    /// **Re-validation (TOCTOU, #335):** the arbiter `decision` was made
    /// engine-side from an `old_id` read *before* this call opened its
    /// transaction. Implementations MUST re-validate that `old_id` is still active
    /// *inside* the transaction and return `MemoryError::NotFound` if it was
    /// expired concurrently in that window — an `Add` must not create a
    /// `supplements` edge pointing at an already-expired fact. (The `Update` and
    /// `Delete` arms re-validate implicitly via their `WHERE t_expired IS NULL`
    /// expiry, which changes zero rows on an already-expired fact.)
    ///
    /// # Returns
    ///
    /// `(new_fact_id, edge_id)` — both `Some` for `Add`/`Update`, both `None` for
    /// `Delete`/`Noop`.
    async fn resolve_conflict_atomic(
        &self,
        decision: me_traits::CrudDecision,
        old_id: i64,
        new_fact: &NewFact,
        relation: &str,
        weight: f64,
        now: Timestamp,
    ) -> Result<(Option<i64>, Option<i64>)>;

    /// Select archive candidates (expired, non-pinned facts), their internal edges, and
    /// the store's active embedding identity, all in one read transaction.
    ///
    /// It is a **read method** (uses a read connection) — the write commit is
    /// `ColdStorage::commit_archive_atomic`.
    ///
    /// # Note on `archive_dir`
    ///
    /// `pool.path()` disappears post-cutover (Stage E). In Stage A this method
    /// simply returns the candidate data; the engine owns path resolution from
    /// `EngineConfig` until Stage E rewires it. A backend-side path accessor is
    /// **not** needed at this stage.
    async fn select_archive_candidates(
        &self,
        expired_before: Timestamp,
    ) -> Result<ArchiveCandidates>;

    /// Atomically materialize importance scores for the active set and expire the
    /// sub-threshold facts (cascading edge expiry) in a single transaction.
    ///
    /// This is the write phase of `pruning::policy::prune` (the importance sweep)
    /// moved below the seam. Scoring reads in-memory graph degrees, so it stays
    /// engine-side; the engine passes the precomputed `scored` pairs (one `(id,
    /// score)` per active fact) and the `to_expire` subset that fell below the
    /// importance threshold.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ all sub-ops committed; Err ⟹ store byte-identical (tx rolled back)`.
    ///
    /// The caller is responsible for mirroring the returned expired ids into the
    /// in-memory graph (`remove_edges_by_fact`) **after** this returns `Ok`.
    ///
    /// # Returns
    ///
    /// `(PruneStats, actually_expired)` — `facts_evaluated = scored.len()`,
    /// `facts_expired = to_expire.len()`; `actually_expired` is the id list the
    /// engine reconciles against its in-memory graph post-commit.
    async fn prune_atomic(
        &self,
        scored: &[(i64, f64)],
        to_expire: &[i64],
        now: Timestamp,
    ) -> Result<(me_types::types::pruning::PruneStats, Vec<i64>)>;

    // -------------------------------------------------------------------------
    // Bootstrap batch ingest — the transactional envelope behind BOTH bootstrap
    // import pipelines (#816 E.4b trim). The engine parses / extracts / **embeds**
    // facade-side (consumer callbacks run on a blocking thread there) and hands this
    // port an optional marker event + a pre-embedded batch; the atomic work below the
    // seam is driver-only — no consumer trait and no facade vocab
    // (`SessionExtractor`/`BootstrapConfig`/`BootstrapReport`) crosses the seam.
    // -------------------------------------------------------------------------

    /// Atomically ingest an optional idempotency-**marker** event plus a batch of
    /// pre-embedded `facts` in a single savepoint.
    ///
    /// When `skip_if_present` is `Some`, it is counted **first, inside the savepoint
    /// (under the write lock)**: a non-zero count releases the savepoint empty and
    /// returns [`BootstrapIngestOutcome::Skipped`] without writing anything. This is the
    /// authoritative idempotency guard — the session path passes its bootstrap-marker
    /// filter here so the check and the marker insert share one write connection, exactly
    /// as they did before the #816 seam trim. (A caller MAY *also* run the same filter
    /// through [`EventLog::count_events`](crate::EventLog) beforehand as a cheap
    /// read-pool early-out to skip embedding a known-bootstrapped session, but that outer
    /// check races the write and is only an optimization; this under-lock check is what
    /// makes concurrent same-key bootstraps non-duplicating.) The `--memory-dir` path
    /// passes `None` (content-dedup handles its idempotency; it never skips).
    ///
    /// When `marker` is `Some`, it is inserted first and its assigned id becomes
    /// **every** fact's `source_event_id` (the session path's provenance anchor — any
    /// value the caller set on [`NewFact::source_event_id`](me_types::types::NewFact) is
    /// overwritten). When `None` (the `--memory-dir` path — one file per call, no
    /// event), each fact keeps its own `source_event_id`. Each fact is then
    /// dedup-with-reinforced (same content in the same scope reinforces the existing
    /// active fact). If **any** fact is newly created, the embedding identity
    /// `fingerprint` is recorded-if-absent at the tail of the savepoint (#643: the
    /// identity commits atomically with the vectors it describes; a batch that only
    /// reinforces writes no new vector and leaves the store unstamped, so a later real
    /// first write can still establish the true identity).
    ///
    /// With `skip_if_present == None` the caller owns the idempotency decision and a
    /// `Some` marker is unconditionally inserted; with `skip_if_present == Some` the port
    /// owns it under the lock (above) and inserts the marker only if the guard passes.
    /// Either way the caller builds its report from the returned per-fact flags. `facts`
    /// is taken by value so the impl can stamp `source_event_id` in place without cloning
    /// the (embedding-bearing) `NewFact`s.
    ///
    /// # Contract
    ///
    /// `Ok(Ingested) ⟹ all sub-ops committed; Ok(Skipped) ⟹ nothing written (savepoint
    /// released empty); Err ⟹ store byte-identical (savepoint rolled back)`. Bootstrap
    /// deliberately does **not** touch the HNSW sidecar (the vector
    /// index is rebuilt from the DB at open), so no post-commit index
    /// notification fires, and the `IndexInconsistent` post-commit exception the
    /// other atomic methods carry does not apply here. This keeps both bootstrap paths
    /// consistent (neither populates the live index mid-run).
    ///
    /// # Returns
    ///
    /// [`BootstrapIngestOutcome::Ingested`] with `(fact_id, reinforced)` per fact in
    /// `facts` order (`reinforced == false` ⟹ a new row was created), or
    /// [`BootstrapIngestOutcome::Skipped`] when `skip_if_present` matched under the lock.
    async fn ingest_bootstrap_batch_atomic(
        &self,
        marker: Option<&NewEvent>,
        skip_if_present: Option<&EventFilter>,
        facts: Vec<NewFact>,
        fingerprint: &me_types::types::EmbeddingFingerprint,
        expected_dim: usize,
    ) -> Result<BootstrapIngestOutcome>;

    /// Atomically file fact `id` under the scope path `to` and append `record` under the
    /// scope path `record_at`, creating both paths, when the fact is live at `now` (not
    /// expired; `t_invalid` null or after `now`) and still sits at scope `from`. `to` may
    /// name `from`'s own path: the record is appended and the fact is unchanged.
    /// `record.scope_id` is replaced by `record_at`'s leaf. No vector changes, so no
    /// index is notified: both search channels filter on the fact's scope at query time.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ both paths, the move and the record committed together; Err ⟹ store
    /// byte-identical`. The check runs inside the transaction, so of two concurrent moves
    /// of one fact the second answers `NotFound` instead of overwriting the first.
    ///
    /// # Errors
    ///
    /// [`MemoryError::NotFound`](me_types::error::MemoryError::NotFound) when no live fact
    /// `id` sits at `from`; a storage error otherwise.
    async fn move_fact_atomic(
        &self,
        id: i64,
        from: i64,
        to: &str,
        now: Timestamp,
        record_at: &str,
        record: &NewEvent,
    ) -> Result<ScopedWrite>;

    // -------------------------------------------------------------------------
    // deferred embedding (#1021)
    // -------------------------------------------------------------------------

    /// Insert `fact` with no vector (its `embedding` must be empty) and queue it, in one
    /// transaction.
    ///
    /// The queue entry is due at `now`. No identity is recorded and no vector index is
    /// notified: the fact has no vector until the drain gives it one. Ungated (#1023), as
    /// [`insert_fact_atomic`](Self::insert_fact_atomic) is: the same explicit single
    /// assertion (`remember`), stored before its vector.
    ///
    /// # Errors
    ///
    /// [`MemoryError::EmbeddingDimension`](me_types::error::MemoryError::EmbeddingDimension)
    /// (`expected: 0`) if `fact.embedding` is not empty, or any write error; on every
    /// error nothing is written.
    async fn insert_fact_deferred(&self, fact: &NewFact, now: Timestamp) -> Result<i64>;

    /// The waiting item to embed next: among the items not failed, the smallest
    /// `(next_attempt_at, fact_id)`, with its content. `Due` once its time is `now` or
    /// earlier, else `NotBefore` that time; `Idle` when none waits.
    async fn next_embedding(&self, now: Timestamp) -> Result<NextEmbedding>;

    /// The embedding queue as `status` reports it: the waiting and failed counts, the oldest
    /// waiting item, and the queue-wide state, every field from one commit.
    async fn embed_queue_status(&self) -> Result<EmbedQueueStatus>;

    /// Fill fact `fact_id`'s vector and drop its queue row, in one transaction.
    ///
    /// Records `fingerprint` if absent (#613) when the vector is written; never writes
    /// over a vector, so a fact that already has one, or is gone, only loses its queue
    /// row. Sets the last-success time and clears the pause.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ committed; Err ⟹ nothing written`, except
    /// [`IndexInconsistent`](me_types::error::MemoryError::IndexInconsistent), returned
    /// *after* the commit when the post-commit vector-index update trips its invariant:
    /// the vector is stored, only the index must be rebuilt (do not retry).
    ///
    /// # Errors
    ///
    /// [`EmbeddingDimension`](me_types::error::MemoryError::EmbeddingDimension) for a
    /// vector not `expected_dim` wide,
    /// [`EmbeddingModelMismatch`](me_types::error::MemoryError::EmbeddingModelMismatch)
    /// for a foreign identity (#614), or a write error.
    async fn complete_embedding(
        &self,
        fact_id: i64,
        embedding: &[f32],
        fingerprint: &me_types::types::EmbeddingFingerprint,
        expected_dim: usize,
        now: Timestamp,
    ) -> Result<()>;

    /// Record a failed attempt on fact `fact_id`, in one transaction: `Retry` reschedules
    /// the item, `Fail` fails it (both count the attempt and keep `error`; `Fail`, and a
    /// `Retry` the embedder answered, clear the pause), `Hold` changes no queue row (and,
    /// paused, keeps the first pause time and the latest `error`). Every failure sets the
    /// last-error time and text.
    async fn record_embedding_failure(
        &self,
        fact_id: i64,
        error: &str,
        failure: EmbeddingFailure,
        now: Timestamp,
    ) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use super::*;

    fn fact(id: i64, fact_type: FactType, is_pinned: bool) -> Fact {
        Fact {
            id,
            content: String::new(),
            content_hash: String::new(),
            embedding: vec![],
            fact_type,
            t_created: Timestamp::from_timestamp(0, 0).unwrap(),
            t_expired: None,
            t_valid: None,
            t_invalid: None,
            source_event_id: None,
            base_importance: 0.5,
            access_count: 0,
            last_accessed: Timestamp::from_timestamp(0, 0).unwrap(),
            metadata: serde_json::Value::Null,
            scope_id: 1,
            is_pinned,
            importance_score: 0.0,
            surfaced_at: None,
        }
    }

    /// Ids 1..=10 by descending importance; only 7, 9 and 10 are pinned.
    fn listing() -> Vec<Fact> {
        (1..=10)
            .map(|id| fact(id, FactType::Semantic, matches!(id, 7 | 9 | 10)))
            .collect()
    }

    /// Walk `listing()` through the pager, returning the kept ids and the largest read.
    async fn walk(limit: usize) -> (Vec<i64>, usize) {
        let largest_read = AtomicUsize::new(0);
        let kept = page_filtered_by_importance(
            limit,
            |f| f.is_pinned,
            |n, seen| {
                largest_read.fetch_max(n, Relaxed);
                std::future::ready(Ok(listing()
                    .into_iter()
                    .filter(|f| !seen.contains(&f.id))
                    .take(n)
                    .collect()))
            },
        )
        .await
        .unwrap();
        (
            kept.iter().map(|f| f.id).collect(),
            largest_read.load(Relaxed),
        )
    }

    #[tokio::test]
    async fn the_filtered_fallback_finds_matches_beyond_the_first_page_without_reading_more_than_a_page()
     {
        let (ids, largest_read) = walk(2).await;
        assert_eq!(ids, [7, 9], "the two most important pinned facts");
        assert_eq!(largest_read, 2, "never more than `limit` rows in one read");
    }

    #[tokio::test]
    async fn the_filtered_fallback_returns_every_match_when_fewer_than_the_limit_exist() {
        let (ids, _) = walk(5).await;
        assert_eq!(ids, [7, 9, 10]);
    }

    #[tokio::test]
    async fn the_filtered_fallback_reads_nothing_for_a_zero_limit() {
        assert_eq!(walk(0).await, (vec![], 0));
    }
}
