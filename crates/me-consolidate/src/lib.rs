//! Consolidate primitive: three-pass dedup → cluster → global summarization over
//! `MemoryCtx`.
//!
//! Extracted from the facade in Wave 2 #816 / S4, sub-PR 4 — the final S4 sub-PR
//! (closes #940). Two layers, mirroring the pre-carve split exactly:
//!
//! - **The pipeline** (`pipeline`, plus its `dedup`/`cluster`/`global` submodules) —
//!   production-pure business logic. Every backend-touching half
//!   (`load_snapshot`/`apply_plan`/`apply_dedup`/`apply_clusters`/`apply_global`, all
//!   `rusqlite::Connection`-based) moved to `me-backend-sqlite` in the Wave 2 #816 / S2
//!   backend carve (sub-PR 2b); this crate's production surface never touches SQL.
//!   Those backend imports, and the single-connection `consolidate`/
//!   `consolidate_with_caps` test wrappers that compose the pure `compute_*` functions
//!   with the backend's `apply_*`, are `#[cfg(test)]`-gated and reach
//!   `me-backend-sqlite` through a `[dev-dependencies]` edge only — not a production
//!   one. This is **compiler-enforced**, not a convention: dev-dependencies are not
//!   linked into the lib target, so un-`cfg(test)`-ing any `me_backend_sqlite` import
//!   here fails `cargo build -p me-consolidate` outright. (`cargo tree -p me-consolidate
//!   --edges normal` shows the same thing, but that is a manual check, not a CI gate.)
//! - **The orchestration** ([`consolidate`], this file) — `MemoryEngine::consolidate`'s
//!   body, extracted as a free function over [`MemoryCtx`] + the in-memory graph. See
//!   its own doc for the full read → compute → write contract (#409).
//!
//! # Scope (a maintainer decision — do not extend without re-reading #940)
//!
//! At S4, this crate deliberately excluded the Phase-5 cognitive/dream layer
//! (`engine/cognitive.rs`, `engine/cycle/*`): `DreamContext` held `engine: &'a
//! MemoryEngine` (and `CycleContext` wrapped it), so moving that layer here would have
//! forced this crate to name `MemoryEngine` — an illegal L3→L4 back-edge. **That
//! blocker is resolved as of Wave 2 #816 / S5 (#981):** `DreamContext` is deleted,
//! its capability bag inverted into the `me-traits::DreamCtx` trait, and the
//! dream-cycle layer carved into its own sibling L3 crate, `me-cognitive` — not into
//! this one. This crate's own scope (the 3-pass dedup → cluster → global pipeline
//! only) is unchanged by that move; the note above is kept as history, not as a
//! still-open blocker.
#![cfg_attr(test, allow(clippy::unwrap_used))]

mod pipeline;

use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::RwLock;

use me_index::MemoryGraph;
use me_storage::{FactFilter, MemoryCtx, TemporalFilter, spawn_join_err};
use me_traits::{ConsolidationConfig, ConsolidationStats, EmbeddingProvider, SummaryGenerator};
use me_types::error::Result;
use me_types::limits::{MAX_FACTS_FOR_DEDUP, MAX_NEAR_PAIRS};
use me_types::types::consolidation::NearPairs;
use me_types::types::{FactId, Timestamp, VisibilityClass};

/// List the near pairs of one visibility class: pass 1 as a candidate finder, which expires
/// nothing (ADR-0022 §6).
///
/// It compares the unpinned memories filed at the class's Home and valid now, two by two, and
/// loads no other vector. It reads and writes no consolidation state: passes 2 and 3 have no
/// class-scoped form, because their summaries take a scope ADR-0021 §10 supersedes.
///
/// # Errors
///
/// `MemoryError::EmbeddingReopenRequired` if the handle is fenced (#742), `MemoryError::Conflict`
/// if `config` fails validation, or a storage error.
pub async fn near_pairs(
    ctx: MemoryCtx<'_>,
    class: VisibilityClass,
    config: &ConsolidationConfig,
) -> Result<NearPairs> {
    near_pairs_capped(ctx, class, config, MAX_FACTS_FOR_DEDUP, None).await
}

/// [`near_pairs`] restricted to the pairs with a member in `members` whose other memory is a
/// member, or one a cycle already processed.
///
/// It loads the same memories and compares only each member with those, so its comparisons grow
/// with the members times the Home, not with the Home squared. An id that `near_pairs` would not
/// compare is in no pair.
///
/// # Errors
///
/// As [`near_pairs`].
pub async fn near_pairs_of(
    ctx: MemoryCtx<'_>,
    class: VisibilityClass,
    config: &ConsolidationConfig,
    members: &[FactId],
) -> Result<NearPairs> {
    let members = members.iter().copied().collect();
    near_pairs_capped(ctx, class, config, MAX_FACTS_FOR_DEDUP, Some(members)).await
}

async fn near_pairs_capped(
    ctx: MemoryCtx<'_>,
    class: VisibilityClass,
    config: &ConsolidationConfig,
    max_facts: usize,
    members: Option<HashSet<FactId>>,
) -> Result<NearPairs> {
    ctx.ensure_open()?;
    config.validate()?;
    let filter = FactFilter::new()
        .scope_ids([class.home()])
        .pinned(false)
        .temporal(TemporalFilter::AsOf(Timestamp::now()));
    let mut facts = ctx
        .storage
        .list_filtered_facts_by_importance(&filter, max_facts + 1)
        .await?;
    // Counted before those without a vector are left out: the limit has already cut the list.
    if facts.len() > max_facts {
        tracing::warn!(
            home = class.home(),
            max = max_facts,
            "near pairs not listed: the Home holds too many memories to compare two by two"
        );
        return Ok(NearPairs {
            pairs: Vec::new(),
            complete: false,
        });
    }
    // A pair is reported once both of its memories have been read: by the unit that reads the
    // second of the two. Left out before the comparison until then, it takes no place under the
    // pair cap.
    if let Some(members) = &members {
        facts.retain(|fact| members.contains(&fact.id) || fact.is_dream_cycled());
    }
    let threshold = config.dedup_threshold;
    tokio::task::spawn_blocking(move || {
        pipeline::compute_near_pairs(facts, threshold, MAX_NEAR_PAIRS, members.as_ref())
    })
    .await
    .map_err(spawn_join_err)
}

/// Run three-pass consolidation: local dedup, cluster fusion, global integration.
///
/// `generator` produces the summary text for each cluster and the global pass;
/// `embedder` projects that text into the fact vector space (issue #116 — embedding
/// is no longer duplicated on the `SummaryGenerator` trait).
///
/// # Lock discipline (#409)
///
/// Structured as **read → compute → write** so the engine's single write lock is
/// NOT held across the consumer `summarize`/`embed` calls (unbounded network IO):
///
/// 1. **Read** (brief lock): snapshot the active set + watermark.
/// 2. **Compute** (no lock): run dedup/cluster/global, including all consumer IO,
///    against the snapshot — producing a `ConsolidationPlan` of pure data.
/// 3. **Write** (brief lock, one transaction): apply the plan atomically, then
///    drop the expired facts' edges from the graph.
///
/// Atomicity is preserved (a consumer failure aborts in the compute phase, before any
/// write; the apply is all-or-nothing), but other engine writers — and, for an
/// in-memory pool, readers — are no longer starved for the IO duration. Because the
/// lock is released across the compute phase, a concurrent writer (`prune`, conflict
/// resolution) may expire a planned-for fact in the gap; the apply phase tolerates
/// that. This method is **not** designed to be invoked concurrently *with itself* —
/// the per-phase lock no longer serializes whole runs, so two overlapping runs are a
/// benign last-writer-wins on derived summaries, not a supported pattern.
///
/// # Errors
///
/// Returns `MemoryError::EmbeddingReopenRequired` if the handle is fenced (#742) — this
/// is the **first** check, and this function is its sole enforcement point (the facade
/// delegate has no pre-flight of its own).
///
/// Returns `MemoryError::ReadOnly` if the engine was opened read-only — checked as a
/// pre-flight at entry via `ctx.ensure_writable()` (#972), before phase 1's read, rather
/// than late at the below-seam `try_write()`.
///
/// Propagates errors from any consolidation pass, the `SummaryGenerator`, or the
/// `EmbeddingProvider`.
pub async fn consolidate(
    ctx: MemoryCtx<'_>,
    graph: &RwLock<MemoryGraph>,
    generator: Arc<dyn SummaryGenerator>,
    embedder: Arc<dyn EmbeddingProvider>,
    config: &ConsolidationConfig,
) -> Result<ConsolidationStats> {
    // The #742 reopen-fence check, matching every other carved primitive (`me-query`,
    // `me-ingest`, `me-resolve`, `me-archive` all open with this).
    //
    // ⚠️ This is the **sole** enforcement point of the fence for `consolidate`. Unlike
    // `me-archive` — whose facade delegate keeps its own pre-flight, because the
    // file-backed check must run before `archive_dir` can even be resolved — this
    // primitive's facade delegate (`engine/consolidation.rs`) is a bare one-line forward
    // with NO pre-flight of its own. So this is not belt-and-braces: drop this line and
    // the fence is simply gone. Base enforced it inside `MemoryEngine::consolidate`; the
    // carve moved it here, and here is where it lives now.
    //
    // Base's pre-carve `MemoryEngine::consolidate` called ONLY `self.ensure_open()`
    // (the #742 read-fence) — `ReadOnly` was caught below the seam instead
    // (`apply_plan`'s write → `block_write` → `try_write()` → `MemoryError::ReadOnly`).
    ctx.ensure_open()?;
    // Fail fast on a read-only engine before phase 1's read + the consumer's
    // summarize/embed IO (#972, uniform across every write primitive). The error is the
    // same `ReadOnly`; this only moves it earlier, before the wasted read/IO — a
    // deliberate, benign behavior change (previously the run reached phase 3's write
    // before failing).
    ctx.ensure_writable()?;
    // Phase 1 — READ: snapshot the active set + watermark below the seam.
    let snapshot = ctx
        .storage
        .load_consolidation_snapshot(config.clone())
        .await?;

    // Phase 2 — COMPUTE (no lock): dedup decision + cluster/global summaries,
    // including the consumer `summarize`/`embed` IO. Offloaded to the blocking
    // pool so the (possibly blocking HTTP) consumer calls never park the async
    // executor (#409) — and a `reqwest::blocking` provider stays nested-runtime-safe.
    let plan = {
        let config = config.clone();
        let embed_dim = ctx.embed_dim;
        tokio::task::spawn_blocking(move || {
            pipeline::compute_plan(&snapshot, &*generator, &*embedder, embed_dim, &config)
        })
        .await
        .map_err(spawn_join_err)??
    };

    // Phase 3 — WRITE: apply atomically below the seam. `apply_plan` returns the
    // ids it *actually* expired (a concurrent writer may have pre-empted some in
    // the read→compute gap) and fires the HNSW `notify_expire` internally (Stage
    // B), so the in-memory graph follows the real change set only.
    let (stats, expired_ids) = ctx.storage.apply_plan(plan).await?;
    if !expired_ids.is_empty() {
        // In place, never rebuilt from a read of the store's edges: that read cannot hold the
        // guard, so an edge another writer mirrored after it would be lost (#860).
        let mut graph = graph.write();
        for &id in &expired_ids {
            graph.remove_edges_by_fact(id);
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use me_backend_sqlite::pool::ConnectionPool;
    use me_backend_sqlite::sqlite::SqliteBackend;
    use me_index::EdgeData;
    use me_storage::{StorageBackend, UpcasterRegistry};
    use me_traits::SummarizableContent;
    use me_traits::test_util::MockEmbedder;
    use me_types::types::{FactType, NewFact, RelationType};
    use serde_json::json;

    use super::*;

    const DIM: usize = 4;

    struct Joined;

    impl SummaryGenerator for Joined {
        fn summarize(&self, items: &[SummarizableContent<'_>]) -> Result<String> {
            Ok(items.iter().map(|i| i.text).collect::<Vec<_>>().join(" + "))
        }
    }

    /// An empty store, and the class of one project of one user.
    async fn project() -> (Arc<dyn StorageBackend>, VisibilityClass) {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let storage: Arc<dyn StorageBackend> = Arc::new(SqliteBackend::from_pool(
            pool,
            Arc::new(UpcasterRegistry::new()),
        ));
        let p = storage
            .ensure_scope_path("user:alice/project:p")
            .await
            .unwrap();
        let home = storage.get_scope(p).await.unwrap();
        let user = storage.get_scope(home.parent_id.unwrap()).await.unwrap();
        let class = VisibilityClass::of(&home, &user).unwrap();
        (storage, class)
    }

    /// A memory of `class`'s Home, near every other one of these tests.
    async fn near_memory(
        storage: &Arc<dyn StorageBackend>,
        class: VisibilityClass,
        content: &str,
        metadata: serde_json::Value,
    ) -> FactId {
        let fact = NewFact::builder(content, vec![0.1; DIM], FactType::Episodic)
            .scope_id(class.home())
            .metadata(metadata)
            .build();
        storage.insert_fact(&fact).await.unwrap()
    }

    /// The count is taken before the memories without a vector are left out: a list the limit cut
    /// is never called complete.
    #[test]
    fn near_pairs_compare_nothing_over_the_cap() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (storage, class) = project().await;
            for content in ["a", "b", "c"] {
                near_memory(&storage, class, content, json!({})).await;
            }
            let reopen_required = AtomicUsize::new(0);
            let ctx = MemoryCtx {
                storage: &storage,
                embed_dim: DIM,
                read_only: false,
                reopen_required: &reopen_required,
            };
            let config = ConsolidationConfig::default();
            let over = near_pairs_capped(ctx, class, &config, 2, None)
                .await
                .unwrap();
            assert_eq!((over.pairs, over.complete), (Vec::new(), false));
            let at = near_pairs_capped(ctx, class, &config, 3, None)
                .await
                .unwrap();
            assert_eq!((at.pairs.len(), at.complete), (3, true));
        });
    }

    /// A pair whose other memory is neither a member nor marked by a cycle is left out before
    /// the pairs are cut to their cap: it is the pair of the unit that reads that memory.
    #[tokio::test]
    async fn near_pairs_of_leave_out_an_unprocessed_other_memory() {
        let (storage, class) = project().await;
        let add = |content, metadata| near_memory(&storage, class, content, metadata);
        let a = add("member a", json!({})).await;
        let b = add("member b", json!({})).await;
        let done = add("processed", json!({ "dream_cycle": { "cycle_id": 0 } })).await;
        add("unprocessed", json!({})).await;
        let reopen_required = AtomicUsize::new(0);
        let ctx = MemoryCtx {
            storage: &storage,
            embed_dim: DIM,
            read_only: false,
            reopen_required: &reopen_required,
        };
        let found = near_pairs_of(ctx, class, &ConsolidationConfig::default(), &[a, b])
            .await
            .unwrap();
        let mut pairs: Vec<_> = found.pairs.iter().map(|p| (p.older, p.newer)).collect();
        pairs.sort_unstable();
        assert_eq!(pairs, [(a, b), (a, done), (b, done)]);
    }

    /// A consolidation touches only its losers' edges. The graph here holds an edge the store does
    /// not list, as when another writer commits and mirrors one between a read of the store's edges
    /// and a swap of the graph: rebuilding from that read would drop it until the next open (#860).
    #[tokio::test]
    async fn an_edge_mirrored_while_dedup_applies_stays_in_the_graph() {
        let (storage, _) = project().await;
        let mut ids = Vec::new();
        for (content, axis) in [("a", 0), ("a again", 0), ("b", 1), ("c", 2)] {
            let mut vector = vec![0.0; DIM];
            vector[axis] = 1.0;
            let fact = NewFact::builder(content, vector, FactType::Episodic).build();
            ids.push(storage.insert_fact(&fact).await.unwrap());
        }
        let edge = |edge_id| EdgeData {
            edge_id,
            relation_type: RelationType::CoSession,
            weight: 1.0,
        };
        let mut mirrored = MemoryGraph::new();
        mirrored.add_edge(ids[0], ids[2], edge(1));
        mirrored.add_edge(ids[1], ids[2], edge(2));
        mirrored.add_edge(ids[2], ids[3], edge(3));
        let graph = RwLock::new(mirrored);
        let reopen_required = AtomicUsize::new(0);
        let ctx = MemoryCtx {
            storage: &storage,
            embed_dim: DIM,
            read_only: false,
            reopen_required: &reopen_required,
        };

        let stats = consolidate(
            ctx,
            &graph,
            Arc::new(Joined),
            Arc::new(MockEmbedder::new(DIM)),
            &ConsolidationConfig::default(),
        )
        .await
        .unwrap();

        assert_eq!(stats.duplicates_removed, 1);
        let survivor = storage.list_active_facts(None).await.unwrap();
        let survivor = survivor
            .iter()
            .map(|f| f.id)
            .find(|id| ids[..2].contains(id));
        let survivor = survivor.unwrap();
        let loser = ids[0] + ids[1] - survivor;
        let graph = graph.read();
        assert_eq!(graph.neighbors(loser), Vec::<i64>::new());
        assert_eq!(graph.neighbors(survivor), vec![ids[2]]);
        assert_eq!(graph.neighbors(ids[2]), vec![ids[3]]);
        drop(graph);
    }
}
