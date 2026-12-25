//! `impl FactGraph for SqliteBackend` — delegates to [`FactStore`], [`EdgeStore`],
//! and [`ScopeStore`] verbatim.
//!
//! **Conn selection rule (D-design):**
//! - READ methods (`get_*`, `list_*`, `find_*`, `max_*`, `next_*`, `edge_exists_*`,
//!   `for_each_*`) → [`super::SqliteBackend::block_read`].
//! - WRITE methods (`insert_*`, `expire_*`, `update_*`, `increment_*`, `merge_*`,
//!   `mark_*`, `set_*`, `stamp_*`, `hard_delete_*`, `ensure_scope_path`) →
//!   [`super::SqliteBackend::block_write`].
//!
//! Borrowed arguments are cloned to owned before entering the `'static` closure.
//! `embed_dim` is captured as a `let` binding outside the closure so `FactStore`
//! construction is not coupled to `self` inside the blocking thread.

use me_types::error::StorageError;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use me_types::types::Timestamp;

use super::convert::build_filter_sql;
use super::{SqliteBackend, stream_consumer_dropped};
use crate::store::edges::EdgeStore;
use crate::store::facts::FactStore;
use crate::store::scopes::ScopeStore;
use me_storage::graph::{BootstrapIngestOutcome, FactGraph, ImportOutcome, ScopedWrite};
use me_storage::{FactFilter, MetadataPredicate};
use me_types::error::Result;
use me_types::types::EmbedQueueStatus;
use me_types::types::{
    Edge, EmbeddingFailure, EmbeddingFingerprint, EventFilter, Fact, FactScoringRow, FactType,
    NewEdge, NewEvent, NewFact, NextEmbedding, RelationType, ScopeNode, SessionFact,
};

/// `(fact_ids, scope_ids_to_cache, embeddings)` — the result of the batch-insert
/// savepoint. `embeddings` is aligned with `fact_ids` (ann only; empty otherwise).
type BatchInsertResult = (Vec<i64>, Vec<i64>, Vec<Vec<f32>>);

impl SqliteBackend {
    /// Savepoint body for [`insert_facts_batch_atomic`](FactGraph::insert_facts_batch_atomic):
    /// stamp identity, resolve scopes, and insert each fact, all-or-nothing.
    ///
    /// Takes `facts` **by value** so it can patch `scope_id` in place (no per-fact
    /// clone in the insert loop) and then move the embeddings out of the consumed
    /// vec for the caller's post-commit HNSW notify — neither path clones the
    /// embedding (#391). Under `not(feature = "ann")` the returned embeddings vec
    /// is empty (the sidecar is absent, so the move is skipped entirely).
    ///
    /// # Returns
    ///
    /// `(fact_ids, scope_ids_to_cache, embeddings)` — `fact_ids` in `facts` order;
    /// `scope_ids_to_cache` the deduplicated new scope ids; `embeddings` aligned
    /// with `fact_ids` (ann only, else empty).
    fn batch_insert_savepoint(
        conn: &rusqlite::Connection,
        facts: Vec<NewFact>,
        scope_paths: &[Option<String>],
        fingerprint: &EmbeddingFingerprint,
        expected_dim: usize,
        dim: usize,
    ) -> Result<BatchInsertResult> {
        // Defensive precondition: the insert loop indexes `per_entry_scope_ids`
        // (built 1:1 from `scope_paths`) by fact position, so the two MUST be the
        // same length. Reject a mismatch with a typed error rather than panicking
        // on an out-of-bounds index (or silently dropping facts via a zip).
        if facts.len() != scope_paths.len() {
            return Err(me_types::error::MemoryError::Internal(format!(
                "batch insert: facts ({}) and scope_paths ({}) length mismatch",
                facts.len(),
                scope_paths.len()
            )));
        }

        // Wrap the stamp + scope-resolve + per-fact insert in one RAII transaction
        // (#1000). Was a manual `SAVEPOINT batch_insert` string dance; now a
        // `Transaction` object, matching `insert_fact`'s existing `unchecked_transaction`
        // pattern and satisfying `record_if_absent`'s `&Transaction` contract. Rollback is
        // by drop (no manual `ROLLBACK TO`/`RELEASE`, whose errors were previously
        // swallowed). A `block_write` connection is in autocommit on the normal path
        // (the `test-util` `raw_exec` seam aside — see the fingerprint-write methods'
        // note), so `unchecked_transaction` begins a fresh tx, as `insert_fact` already does.
        let tx = conn
            .unchecked_transaction()
            .map_err(StorageError::backend)?;

        let result: Result<BatchInsertResult> = (|| {
            // Record the embedding identity on first write (#613), inside the
            // transaction so it commits atomically with the batch.
            crate::store::embedding_meta::record_if_absent(&tx, fingerprint, expected_dim)?;

            let scope_store = ScopeStore::new(&tx);
            let store = FactStore::new(&tx, dim);

            // Resolve scopes INSIDE the savepoint so they roll back on error.
            // Deduplicate by path to avoid N redundant DB lookups.
            let mut scope_cache: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            let mut per_entry_scope_ids = Vec::with_capacity(facts.len());
            for path_opt in scope_paths {
                let scope_id = match path_opt {
                    Some(path) => {
                        if let Some(&cached) = scope_cache.get(path) {
                            cached
                        } else {
                            let id = scope_store.ensure_path(path)?;
                            scope_cache.insert(path.clone(), id);
                            id
                        }
                    }
                    None => 1, // root scope
                };
                per_entry_scope_ids.push(scope_id);
            }
            let scope_ids_to_cache: Vec<i64> = scope_cache.into_values().collect();

            // Patch scope_id in place and insert by reference — no per-fact clone
            // (the NewFact coming in may have a placeholder; we honor the resolved
            // scope_id from the savepoint).
            let mut facts = facts;
            let mut ids = Vec::with_capacity(facts.len());
            for (i, fact) in facts.iter_mut().enumerate() {
                fact.scope_id = per_entry_scope_ids[i];
                ids.push(store.insert(fact)?);
            }

            // Move the embeddings out of the now-consumed facts for the post-commit
            // HNSW notify (ann only; otherwise the sidecar is absent so skip it).
            #[cfg(feature = "ann")]
            let embeddings: Vec<Vec<f32>> = facts.into_iter().map(|f| f.embedding).collect();
            #[cfg(not(feature = "ann"))]
            let embeddings: Vec<Vec<f32>> = {
                drop(facts);
                Vec::new()
            };

            Ok((ids, scope_ids_to_cache, embeddings))
        })();

        match result {
            Ok(triple) => {
                tx.commit().map_err(StorageError::backend)?;
                Ok(triple)
            }
            Err(e) => {
                // `tx` rolls back on drop — no manual `ROLLBACK TO`/`RELEASE`.
                drop(tx);
                Err(e)
            }
        }
    }
}

#[async_trait]
impl FactGraph for SqliteBackend {
    // -------------------------------------------------------------------------
    // facts: write
    // -------------------------------------------------------------------------

    // WRITE
    async fn insert_fact(&self, fact: &NewFact) -> Result<i64> {
        // Capture embedding before moving `fact` into the closure so we can
        // call notify_insert post-commit without re-borrowing `fact`.
        #[cfg(feature = "ann")]
        let embedding = fact.embedding.clone();
        let fact = fact.clone();
        let dim = self.embed_dim;
        let id = self
            .block_write(move |c| FactStore::new(c, dim).insert(&fact))
            .await?;
        // Post-commit HNSW notification: the index learns only of committed facts.
        #[cfg(feature = "ann")]
        self.hnsw_notify_insert(id, &embedding)?;
        Ok(id)
    }

    // WRITE
    async fn expire_fact(&self, id: i64, now: Timestamp) -> Result<()> {
        let dim = self.embed_dim;
        self.block_write(move |c| FactStore::new(c, dim).expire(id, now))
            .await?;
        // Post-commit HNSW notification (mirrors engine's notify_expire calls).
        #[cfg(feature = "ann")]
        self.hnsw_notify_expire(id);
        Ok(())
    }

    async fn expire_and_invalidate_fact(&self, id: i64, now: Timestamp) -> Result<()> {
        let dim = self.embed_dim;
        self.block_write(move |c| FactStore::new(c, dim).expire_and_invalidate(id, now))
            .await?;
        #[cfg(feature = "ann")]
        self.hnsw_notify_expire(id);
        Ok(())
    }

    // WRITE
    async fn set_fact_pinned(&self, id: i64, pinned: bool) -> Result<()> {
        let dim = self.embed_dim;
        self.block_write(move |c| FactStore::new(c, dim).set_pinned(id, pinned))
            .await
    }

    // WRITE
    async fn update_fact_base_importance(&self, id: i64, base_importance: f64) -> Result<()> {
        let dim = self.embed_dim;
        self.block_write(move |c| {
            FactStore::new(c, dim).update_base_importance(id, base_importance)
        })
        .await
    }

    // WRITE
    async fn update_fact_importance_score(&self, id: i64, score: f64) -> Result<()> {
        let dim = self.embed_dim;
        self.block_write(move |c| FactStore::new(c, dim).update_importance_score(id, score))
            .await
    }

    // WRITE
    async fn increment_fact_access(&self, id: i64, now: Timestamp) -> Result<()> {
        let dim = self.embed_dim;
        self.block_write(move |c| FactStore::new(c, dim).increment_access(id, now))
            .await
    }

    // WRITE
    async fn merge_fact_metadata(&self, id: i64, patch: &serde_json::Value) -> Result<()> {
        let patch = patch.clone();
        let dim = self.embed_dim;
        self.block_write(move |c| FactStore::new(c, dim).merge_metadata(id, &patch))
            .await
    }

    // WRITE
    async fn mark_facts_dream_cycled(
        &self,
        ids: &[i64],
        cycle_id: u64,
        now: Timestamp,
    ) -> Result<()> {
        let ids = ids.to_vec();
        let dim = self.embed_dim;
        self.block_write(move |c| {
            // #1000: `mark_dream_cycled` loops `merge_metadata` once per id, so a mid-loop
            // failure (e.g. a missing id → NotFound) would autocommit a PREFIX of the
            // markers and still return Err — wrongly excluding those facts from later
            // cycles. Wrap the loop in a transaction: atomic-or-nothing. The cycle-apply
            // path (consolidation.rs) already runs this inside an outer tx; this is the
            // direct-port path's equivalent (flagged by cross-model review of #1000).
            let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
            FactStore::new(&tx, dim).mark_dream_cycled(&ids, cycle_id, now)?;
            tx.commit().map_err(StorageError::backend)?;
            Ok(())
        })
        .await
    }

    // WRITE
    async fn stamp_facts_surfaced(
        &self,
        fact_ids: &[i64],
        now: Timestamp,
    ) -> Result<Vec<(i64, Timestamp)>> {
        let fact_ids = fact_ids.to_vec();
        let dim = self.embed_dim;
        self.block_write(move |c| FactStore::new(c, dim).stamp_surfaced(&fact_ids, now))
            .await
    }

    // -------------------------------------------------------------------------
    // facts: read (single / batch / full scan)
    // -------------------------------------------------------------------------

    // READ
    async fn get_fact(&self, id: i64) -> Result<Fact> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).get(id))
            .await
    }

    // READ
    async fn get_facts(&self, ids: &[i64], filter: &FactFilter) -> Result<HashMap<i64, Fact>> {
        let (ids, filter) = (ids.to_vec(), filter.clone());
        let dim = self.embed_dim;
        self.block_read(move |c| {
            let filter = build_filter_sql(&filter, "")?;
            FactStore::new(c, dim).get_many(&ids, &filter)
        })
        .await
    }

    // READ
    async fn list_all_facts(&self) -> Result<Vec<Fact>> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).list_all())
            .await
    }

    // READ (streaming)
    async fn for_each_fact(&self, f: &mut (dyn FnMut(Fact) -> Result<()> + Send)) -> Result<()> {
        let dim = self.embed_dim;
        self.for_each_streamed(
            move |conn, tx| {
                FactStore::new(conn, dim).for_each(|fact| {
                    tx.blocking_send(fact)
                        .map_err(|_| stream_consumer_dropped())
                })
            },
            f,
        )
        .await
    }

    // READ
    async fn max_caller_written_fact_id(&self) -> Result<Option<i64>> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).max_caller_written_fact_id())
            .await
    }

    // -------------------------------------------------------------------------
    // facts: read (filtered / scored lists)
    // -------------------------------------------------------------------------

    // READ
    async fn list_active_facts(&self, limit: Option<usize>) -> Result<Vec<Fact>> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).list_active(limit))
            .await
    }

    // READ
    async fn list_active_facts_scoring(&self) -> Result<Vec<FactScoringRow>> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).list_active_scoring())
            .await
    }

    // READ
    async fn list_active_facts_at(&self, valid_at: Timestamp) -> Result<Vec<Fact>> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).list_active_at(valid_at))
            .await
    }

    // READ
    async fn list_dormant_facts(
        &self,
        importance_threshold: f64,
        scope_ids: Option<&[i64]>,
        as_of: Timestamp,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.map(<[i64]>::to_vec);
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_dormant(importance_threshold, scope_ids.as_deref(), as_of)
        })
        .await
    }

    // READ
    async fn list_facts_by_scope_importance(
        &self,
        scope_id: i64,
        limit: usize,
    ) -> Result<Vec<Fact>> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).list_by_scope_importance(scope_id, limit))
            .await
    }

    // READ
    async fn list_facts_by_scopes_importance(
        &self,
        scope_ids: &[i64],
        min_importance: f64,
        limit: usize,
        exclude_ids: &HashSet<i64>,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let exclude_ids = exclude_ids.clone();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_by_scopes_importance(
                &scope_ids,
                min_importance,
                limit,
                &exclude_ids,
            )
        })
        .await
    }

    // READ
    async fn list_facts_by_importance_score(
        &self,
        scope_ids: &[i64],
        min_score: f64,
        limit: usize,
        exclude: &HashSet<i64>,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let exclude = exclude.clone();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_by_importance_score(&scope_ids, min_score, limit, &exclude)
        })
        .await
    }

    // READ
    async fn list_filtered_facts_by_importance(
        &self,
        filter: &FactFilter,
        min_score: Option<f64>,
        limit: usize,
    ) -> Result<Vec<Fact>> {
        let filter = filter.clone();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            let filter = build_filter_sql(&filter, "")?;
            FactStore::new(c, dim).list_by_importance_filter(
                min_score,
                limit,
                &HashSet::new(),
                &filter,
            )
        })
        .await
    }

    // READ
    async fn list_pinned_facts(
        &self,
        scope_ids: &[i64],
        limit: Option<usize>,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let dim = self.embed_dim;
        let cap = limit.unwrap_or(usize::MAX);
        self.block_read(move |c| FactStore::new(c, dim).list_pinned(&scope_ids, cap))
            .await
    }

    // READ
    async fn list_due_facts(
        &self,
        now: Timestamp,
        scope_ids: &[i64],
        exclude: &[i64],
        limit: Option<usize>,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let exclude = exclude.to_vec();
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).list_due(now, &scope_ids, &exclude, limit))
            .await
    }

    // READ
    async fn next_due_time(&self, now: Timestamp, scope_ids: &[i64]) -> Result<Option<Timestamp>> {
        let scope_ids = scope_ids.to_vec();
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).next_due_time(now, &scope_ids))
            .await
    }

    // READ
    async fn list_facts_by_scopes_recent(
        &self,
        scope_ids: &[i64],
        limit: usize,
        exclude_ids: &HashSet<i64>,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let exclude_ids = exclude_ids.clone();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_by_scopes_recent(&scope_ids, limit, &exclude_ids)
        })
        .await
    }

    // READ
    async fn list_newest_facts_in_home(
        &self,
        scope_id: i64,
        limit: usize,
        metadata: &[MetadataPredicate],
    ) -> Result<Vec<Fact>> {
        let filter = FactFilter {
            metadata: metadata.to_vec(),
            ..FactFilter::default()
        };
        let dim = self.embed_dim;
        self.block_read(move |c| {
            let filter = build_filter_sql(&filter, "")?;
            FactStore::new(c, dim).list_newest_in_home(scope_id, limit, &filter)
        })
        .await
    }

    // READ
    async fn list_scopes_by_newest_work(&self, limit: usize) -> Result<Vec<i64>> {
        let dim = self.embed_dim;
        self.block_read(move |c| FactStore::new(c, dim).list_scopes_by_newest_work(limit))
            .await
    }

    // READ
    async fn list_active_facts_by_metadata_key_recent(
        &self,
        scope_ids: &[i64],
        marker_key: &str,
        limit: usize,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let marker_key = marker_key.to_owned();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_active_by_metadata_key_recent(
                &scope_ids,
                &marker_key,
                limit,
            )
        })
        .await
    }

    // READ
    async fn list_active_facts_in_period(
        &self,
        start: Timestamp,
        end: Timestamp,
        scope_ids: &[i64],
        fact_type: Option<&FactType>,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let fact_type = fact_type.copied();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_active_in_period(start, end, &scope_ids, fact_type.as_ref())
        })
        .await
    }

    // READ
    async fn list_undreamt_facts_in_period(
        &self,
        start: Timestamp,
        end: Timestamp,
        scope_ids: &[i64],
        fact_type: Option<&FactType>,
    ) -> Result<Vec<Fact>> {
        let scope_ids = scope_ids.to_vec();
        let fact_type = fact_type.copied();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_undreamt_in_period(
                start,
                end,
                &scope_ids,
                fact_type.as_ref(),
            )
        })
        .await
    }

    // READ
    async fn list_active_facts_by_session(
        &self,
        session_id: &str,
        scope_ids: &[i64],
    ) -> Result<Vec<SessionFact>> {
        let session_id = session_id.to_owned();
        let scope_ids = scope_ids.to_vec();
        let dim = self.embed_dim;
        self.block_read(move |c| {
            FactStore::new(c, dim).list_active_by_session(&session_id, &scope_ids)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // edges
    // -------------------------------------------------------------------------

    // WRITE
    async fn insert_edge(&self, edge: &NewEdge) -> Result<i64> {
        let edge = edge.clone();
        self.block_write(move |c| EdgeStore::new(c).insert(&edge))
            .await
    }

    // READ
    async fn get_edge(&self, id: i64) -> Result<Edge> {
        self.block_read(move |c| EdgeStore::new(c).get(id)).await
    }

    // WRITE
    async fn expire_edge(&self, id: i64, now: Timestamp) -> Result<()> {
        self.block_write(move |c| EdgeStore::new(c).expire(id, now))
            .await
    }

    // WRITE
    async fn expire_edges_by_fact(&self, fact_id: i64, now: Timestamp) -> Result<usize> {
        self.block_write(move |c| EdgeStore::new(c).expire_by_fact(fact_id, now))
            .await
    }

    // READ
    async fn list_all_edges(&self) -> Result<Vec<Edge>> {
        self.block_read(move |c| EdgeStore::new(c).list_all()).await
    }

    // READ (streaming)
    async fn for_each_edge(&self, f: &mut (dyn FnMut(Edge) -> Result<()> + Send)) -> Result<()> {
        self.for_each_streamed(
            move |conn, tx| {
                EdgeStore::new(conn).for_each(|edge| {
                    tx.blocking_send(edge)
                        .map_err(|_| stream_consumer_dropped())
                })
            },
            f,
        )
        .await
    }

    // READ
    async fn list_active_edges(&self) -> Result<Vec<Edge>> {
        self.block_read(move |c| EdgeStore::new(c).list_active())
            .await
    }

    // READ
    async fn list_active_edges_by_source(&self, source_fact_id: i64) -> Result<Vec<Edge>> {
        self.block_read(move |c| EdgeStore::new(c).list_active_by_source(source_fact_id))
            .await
    }

    // READ
    async fn list_active_edges_by_target(&self, target_fact_id: i64) -> Result<Vec<Edge>> {
        self.block_read(move |c| EdgeStore::new(c).list_active_by_target(target_fact_id))
            .await
    }

    // READ
    async fn edge_exists_active(
        &self,
        source_fact_id: i64,
        target_fact_id: i64,
        relation_type: &str,
    ) -> Result<bool> {
        let relation_type = relation_type.to_owned();
        self.block_read(move |c| {
            EdgeStore::new(c).exists_active(source_fact_id, target_fact_id, &relation_type)
        })
        .await
    }

    // READ
    async fn list_active_edge_pairs_by_facts(
        &self,
        fact_ids: &[i64],
        relation_type: &str,
    ) -> Result<HashSet<(i64, i64)>> {
        let fact_ids = fact_ids.to_vec();
        let relation_type = relation_type.to_owned();
        self.block_read(move |c| {
            EdgeStore::new(c).list_active_pairs_by_facts(&fact_ids, &relation_type)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // scopes
    // -------------------------------------------------------------------------

    // READ
    async fn get_scope(&self, id: i64) -> Result<ScopeNode> {
        self.block_read(move |c| ScopeStore::new(c).get(id)).await
    }

    // READ
    async fn find_scope_by_label(&self, parent_id: i64, label: &str) -> Result<Option<ScopeNode>> {
        let label = label.to_owned();
        self.block_read(move |c| ScopeStore::new(c).find_by_label(parent_id, &label))
            .await
    }

    // WRITE
    async fn insert_scope(&self, parent_id: i64, label: &str, depth: i64) -> Result<ScopeNode> {
        let label = label.to_owned();
        self.block_write(move |c| ScopeStore::new(c).insert(parent_id, &label, depth))
            .await
    }

    // WRITE
    async fn ensure_scope_path(&self, path: &str) -> Result<i64> {
        let path = path.to_owned();
        self.block_write(move |c| {
            // #1000: `ensure_path` inserts one row per path segment in a loop, so wrap it
            // in a transaction — a partial path is never committed (atomic-or-nothing),
            // matching the batch-insert path that resolves scopes inside its own tx.
            // (Partial creation is idempotent-recoverable, but the audit converts every
            // multi-write helper uniformly.)
            let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
            let id = ScopeStore::new(&tx).ensure_path(&path)?;
            tx.commit().map_err(StorageError::backend)?;
            Ok(id)
        })
        .await
    }

    // READ
    async fn list_all_scopes(&self) -> Result<Vec<ScopeNode>> {
        self.block_read(move |c| ScopeStore::new(c).list_all())
            .await
    }

    // READ (streaming)
    async fn for_each_scope(
        &self,
        f: &mut (dyn FnMut(ScopeNode) -> Result<()> + Send),
    ) -> Result<()> {
        self.for_each_streamed(
            move |conn, tx| {
                ScopeStore::new(conn).for_each(|scope| {
                    tx.blocking_send(scope)
                        .map_err(|_| stream_consumer_dropped())
                })
            },
            f,
        )
        .await
    }

    // -------------------------------------------------------------------------
    // Stage A atomic port methods
    // -------------------------------------------------------------------------

    // ATOMIC WRITE — identity stamp + fact insert in one transaction (#613/#614).
    async fn insert_fact_atomic(
        &self,
        fact: &NewFact,
        fingerprint: &EmbeddingFingerprint,
        expected_dim: usize,
    ) -> Result<i64> {
        #[cfg(feature = "ann")]
        let embedding = fact.embedding.clone();
        let fact = fact.clone();
        let fingerprint = fingerprint.clone();
        let dim = self.embed_dim;
        let id = self
            .block_write(move |conn| {
                // One unchecked_transaction wrapping stamp_identity + FactStore::insert so a
                // vector is never committed without an established, matching identity (the
                // #614 silent-corruption guard).
                let tx = conn
                    .unchecked_transaction()
                    .map_err(StorageError::backend)?;
                // stamp_identity equivalent: record-if-absent or compare-and-reject
                crate::store::embedding_meta::record_if_absent(&tx, &fingerprint, expected_dim)?;
                // The single explicit assertion with its vector (`add-fact`): never gated
                // (#1023).
                let id = FactStore::new(&tx, dim).insert_asserted(&fact)?;
                tx.commit().map_err(StorageError::backend)?;
                Ok(id)
            })
            .await?;
        // Post-commit HNSW notification. The fact is already durably committed, so this `?`
        // is the SOLE carve-out to this method's `Err ⟹ byte-identical` contract: it can
        // only surface `IndexInconsistent` (the write SUCCEEDED, only the in-memory index is
        // now stale — rebuild it, do NOT retry the write, which would duplicate the fact).
        #[cfg(feature = "ann")]
        self.hnsw_notify_insert(id, &embedding)?;
        Ok(id)
    }

    // ATOMIC WRITE — savepoint wrapping scope-resolution + batch fact insert.
    // Returns (fact_ids, scope_ids_to_cache) — the engine applies scope_tree.write()
    // from scope_ids_to_cache AFTER this call returns, on the success path only.
    async fn insert_facts_batch_atomic(
        &self,
        facts: &[NewFact],
        scope_paths: &[Option<String>],
        fingerprint: &EmbeddingFingerprint,
        expected_dim: usize,
    ) -> Result<(Vec<i64>, Vec<i64>)> {
        // One owning copy of the batch is unavoidable: the `block_write` closure is
        // `'static + Send`, so it must own its data and the engine keeps the
        // borrowed originals. The owned `facts` vec is moved into the helper, which
        // patches scope_id in place (no per-fact clone inside the insert loop) and
        // then moves the embeddings out of it (no embedding clone) — #391.
        let facts = facts.to_vec();
        let scope_paths = scope_paths.to_vec();
        let fingerprint = fingerprint.clone();
        let dim = self.embed_dim;
        // The savepoint helper moves the owned embeddings OUT of `facts` after the
        // inserts (the post-commit HNSW notify needs them, fired outside the
        // closure) — moved, not cloned, since `facts` is dropped at the closure's
        // end anyway (#391). Under `not(ann)` the helper returns them empty.
        let (ids, scope_ids_to_cache, embeddings) = self
            .block_write(move |conn| {
                Self::batch_insert_savepoint(
                    conn,
                    facts,
                    &scope_paths,
                    &fingerprint,
                    expected_dim,
                    dim,
                )
            })
            .await?;
        // Post-commit HNSW notifications (mirrors engine/ingest.rs batch path).
        // Attempt every insert before surfacing an error: an early `?` would skip
        // indexing the rest of an already-durably-committed batch, leaving a
        // partial index. The whole batch landed in SQLite, so on an
        // `IndexInconsistent` invariant breach the recovery is to rebuild the
        // index, not to retry the write — collect the first error and return it
        // after the loop. This returned error is the SOLE carve-out to this
        // method's `Err ⟹ byte-identical` contract: the batch SUCCEEDED durably,
        // only the in-memory index is stale (rebuild it, do NOT retry the write).
        #[cfg(feature = "ann")]
        {
            // `ids` and `embeddings` are co-constructed by `batch_insert_savepoint`
            // and are always 1:1 by construction; the `zip` below would silently
            // truncate if a future change desynced them. Guard the invariant.
            debug_assert_eq!(
                ids.len(),
                embeddings.len(),
                "batch insert: ids/embeddings co-constructed, must be 1:1"
            );
            let mut index_err = None;
            for (id, embedding) in ids.iter().zip(embeddings.iter()) {
                if let Err(e) = self.hnsw_notify_insert(*id, embedding) {
                    index_err.get_or_insert(e);
                }
            }
            if let Some(e) = index_err {
                return Err(e);
            }
        }
        #[cfg(not(feature = "ann"))]
        let _ = embeddings; // unused without the HNSW sidecar
        Ok((ids, scope_ids_to_cache))
    }

    // ATOMIC WRITE — co-session edge batch in one transaction.
    async fn insert_cosession_edges_atomic(
        &self,
        fact_ids: &[i64],
        relation: &str,
        weight: f64,
        scope_id: i64,
        now: Timestamp,
    ) -> Result<Vec<(i64, i64, i64)>> {
        let fact_ids = fact_ids.to_vec();
        let relation = relation.to_owned();
        self.block_write(move |conn| {
            // One unchecked_transaction wrapping batch-dedup + edge inserts.
            let tx = conn
                .unchecked_transaction()
                .map_err(StorageError::backend)?;
            let edge_store = EdgeStore::new(&tx);

            let existing = edge_store.list_active_pairs_by_facts(&fact_ids, &relation)?;

            let mut new_edges: Vec<(i64, i64, i64)> = Vec::new();
            for i in 0..fact_ids.len() {
                for j in (i + 1)..fact_ids.len() {
                    let a_id = fact_ids[i];
                    let b_id = fact_ids[j];
                    for (src, tgt) in [(a_id, b_id), (b_id, a_id)] {
                        if !existing.contains(&(src, tgt)) {
                            let edge_id = edge_store.insert(&NewEdge {
                                source_fact_id: src,
                                target_fact_id: tgt,
                                relation_type: RelationType::from(relation.as_str()),
                                weight,
                                scope_id,
                                t_created: now,
                                t_expired: None,
                            })?;
                            new_edges.push((edge_id, src, tgt));
                        }
                    }
                }
            }

            tx.commit().map_err(StorageError::backend)?;
            Ok(new_edges)
        })
        .await
    }

    // ATOMIC WRITE — arbitrated conflict resolution in ONE transaction. Restores the
    // all-or-nothing semantics the #631 cutover lost when it decomposed this into
    // separate per-call port transactions (a mid-sequence failure could leave an old
    // fact expired+invalidated with no inserted successor = silent data loss).
    async fn resolve_conflict_atomic(
        &self,
        decision: me_traits::CrudDecision,
        old_id: i64,
        new_fact: &NewFact,
        relation: &str,
        weight: f64,
        now: Timestamp,
    ) -> Result<(Option<i64>, Option<i64>)> {
        use me_traits::CrudDecision;

        // Capture the embedding before moving `new_fact` into the closure, for the
        // post-commit HNSW notify (mirrors insert_fact_atomic).
        #[cfg(feature = "ann")]
        let embedding = new_fact.embedding.clone();
        let new_fact = new_fact.clone();
        let relation = relation.to_owned();
        let scope_id = new_fact.scope_id;
        let dim = self.embed_dim;

        let (new_id, edge_id) = self
            .block_write(move |conn| -> Result<(Option<i64>, Option<i64>)> {
                // unchecked_transaction: we own the write connection exclusively here,
                // so there is no risk of nesting. All writes for the decision commit
                // atomically (or roll back together on any error).
                // Shared cascade used by Update and Delete: expire+invalidate the
                // old fact (bi-temporal: both columns) then cascade-expire its edges.
                // Extracted as a closure so dim/old_id/now are captured from the
                // surrounding scope rather than threaded as arguments.
                let cascade_expire = |tx: &rusqlite::Transaction| -> Result<()> {
                    FactStore::new(tx, dim).expire_and_invalidate(old_id, now)?;
                    EdgeStore::new(tx).expire_by_fact(old_id, now)?;
                    Ok(())
                };

                match decision {
                    CrudDecision::Noop => Ok((None, None)),
                    CrudDecision::Add => {
                        let tx = conn
                            .unchecked_transaction()
                            .map_err(StorageError::backend)?;
                        // #335 (TOCTOU): the arbiter decided on `old_id` as read
                        // BEFORE this transaction opened. Re-validate it is still
                        // active here; if it was expired concurrently in that window,
                        // reject rather than create a `supplements` edge pointing at
                        // an already-expired fact. (The Update/Delete arms self-guard
                        // via `expire_and_invalidate`'s `WHERE t_expired IS NULL`.)
                        if !FactStore::new(&tx, dim).is_active(old_id)? {
                            return Err(me_types::error::MemoryError::NotFound(format!(
                                "fact {old_id} is no longer active (expired since arbitration)"
                            )));
                        }
                        let new_id = FactStore::new(&tx, dim).insert(&new_fact)?;
                        // "supplements" edge: new → old
                        let edge_id = EdgeStore::new(&tx).insert(&NewEdge {
                            source_fact_id: new_id,
                            target_fact_id: old_id,
                            relation_type: RelationType::from(relation.as_str()),
                            weight,
                            scope_id,
                            t_created: now,
                            t_expired: None,
                        })?;
                        tx.commit().map_err(StorageError::backend)?;
                        Ok((Some(new_id), Some(edge_id)))
                    }
                    CrudDecision::Update => {
                        let tx = conn
                            .unchecked_transaction()
                            .map_err(StorageError::backend)?;
                        cascade_expire(&tx)?;
                        // Insert the replacement fact.
                        let new_id = FactStore::new(&tx, dim).insert(&new_fact)?;
                        // "contradicts" edge: new → old
                        let edge_id = EdgeStore::new(&tx).insert(&NewEdge {
                            source_fact_id: new_id,
                            target_fact_id: old_id,
                            relation_type: RelationType::from(relation.as_str()),
                            weight,
                            scope_id,
                            t_created: now,
                            t_expired: None,
                        })?;
                        tx.commit().map_err(StorageError::backend)?;
                        Ok((Some(new_id), Some(edge_id)))
                    }
                    CrudDecision::Delete => {
                        let tx = conn
                            .unchecked_transaction()
                            .map_err(StorageError::backend)?;
                        cascade_expire(&tx)?;
                        tx.commit().map_err(StorageError::backend)?;
                        Ok((None, None))
                    }
                }
            })
            .await?;

        // Post-commit HNSW sidecar notifications — mirror the per-call port methods the
        // engine previously invoked: Update/Delete expired the old fact (notify_expire),
        // Add/Update inserted a new one (notify_insert). Fired only after the commit.
        // `notify_expire` is infallible; the `notify_insert` `?` is the SOLE carve-out
        // to this method's `Err ⟹ byte-identical` contract: the write SUCCEEDED durably,
        // only the in-memory index is stale (rebuild it, do NOT retry — would duplicate).
        #[cfg(feature = "ann")]
        {
            if matches!(decision, CrudDecision::Update | CrudDecision::Delete) {
                self.hnsw_notify_expire(old_id);
            }
            if let Some(nid) = new_id {
                self.hnsw_notify_insert(nid, &embedding)?;
            }
        }

        Ok((new_id, edge_id))
    }

    // READ — archive candidate selection.
    async fn select_archive_candidates(
        &self,
        expired_before: Timestamp,
    ) -> Result<me_storage::ArchiveCandidates> {
        let dim = self.embed_dim;
        self.block_read(move |conn| {
            // One read transaction: a promote between the reads would otherwise let the
            // pak record the new identity beside vectors made under the old one (#1061).
            let tx = conn
                .unchecked_transaction()
                .map_err(StorageError::backend)?;
            let facts = FactStore::new(&tx, dim).list_archive_candidates(expired_before)?;
            let candidate_ids: Vec<i64> = facts.iter().map(|f| f.id).collect();
            let edges = EdgeStore::new(&tx).list_internal_by_facts(&candidate_ids)?;
            let embedding_identity = crate::store::embedding_meta::load(&tx)?;
            tx.commit().map_err(StorageError::backend)?;
            Ok(me_storage::ArchiveCandidates {
                facts,
                edges,
                embedding_identity,
            })
        })
        .await
    }

    // WRITE — importance-sweep write phase (verbatim tx body of
    // `pruning::policy::prune`, minus the engine-side scoring + in-memory graph
    // reconciliation which the caller owns).
    async fn prune_atomic(
        &self,
        scored: &[(i64, f64)],
        to_expire: &[i64],
        now: Timestamp,
    ) -> Result<(me_types::types::pruning::PruneStats, Vec<i64>)> {
        let dim = self.embed_dim;
        let scored = scored.to_vec();
        let to_expire = to_expire.to_vec();
        let (stats, expired) = self
            .block_write(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(StorageError::backend)?;
                let fact_store = FactStore::new(&tx, dim);
                let edge_store = EdgeStore::new(&tx);

                // Materialize importance scores for every active fact in one
                // bulk UPDATE (#392) instead of an N+1 per-row loop.
                fact_store.update_importance_scores_bulk(&scored)?;
                // Expire the sub-threshold set + cascade edge expiry.
                for &fact_id in &to_expire {
                    fact_store.expire(fact_id, now)?;
                    edge_store.expire_by_fact(fact_id, now)?;
                }
                tx.commit().map_err(StorageError::backend)?;

                let stats = me_types::types::pruning::PruneStats {
                    facts_expired: to_expire.len(),
                    facts_evaluated: scored.len(),
                };
                Ok((stats, to_expire))
            })
            .await?;

        // Post-commit: drop the expired facts from the HNSW index, mirroring the
        // `expire_fact` ordering (notify after the write lock is released).
        #[cfg(feature = "ann")]
        for &fact_id in &expired {
            self.hnsw_notify_expire(fact_id);
        }

        Ok((stats, expired))
    }

    // WRITE
    async fn move_fact_atomic(
        &self,
        id: i64,
        from: i64,
        to: &str,
        now: Timestamp,
        record_at: &str,
        record: &NewEvent,
    ) -> Result<ScopedWrite> {
        let dim = self.embed_dim;
        let to = to.to_owned();
        let record_at = record_at.to_owned();
        let mut record = record.clone();
        let registry = Arc::clone(&self.upcaster_registry);
        self.block_write(move |c| {
            let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
            let scopes = ScopeStore::new(&tx);
            let to_id = scopes.ensure_path(&to)?;
            record.scope_id = scopes.ensure_path(&record_at)?;
            if !FactStore::new(&tx, dim).move_scope(id, from, to_id, now)? {
                return Err(me_types::error::MemoryError::NotFound(format!(
                    "live fact {id} in scope {from}"
                )));
            }
            let event_id = crate::store::events::EventStore::new(&tx, &registry).insert(&record)?;
            let mut chain = scopes.chain(to_id)?;
            chain.extend(scopes.chain(record.scope_id)?);
            tx.commit().map_err(StorageError::backend)?;
            Ok(ScopedWrite {
                id: event_id,
                chain,
            })
        })
        .await
    }

    // WRITE — pre-embedded bootstrap batch (one savepoint) below the seam. The engine
    // parses/extracts/embeds facade-side; this anchors the optional marker event,
    // dedup-with-reinforces the batch, and stamps identity if any created. It does NOT
    // fire the HNSW notify: bootstrap facts enter
    // the vector index only on the next open — kept consistent across both paths.
    async fn ingest_bootstrap_batch_atomic(
        &self,
        marker: Option<&NewEvent>,
        skip_if_present: Option<&EventFilter>,
        facts: Vec<NewFact>,
        fingerprint: &EmbeddingFingerprint,
        expected_dim: usize,
    ) -> Result<BootstrapIngestOutcome> {
        let upcaster = Arc::clone(&self.upcaster_registry);
        let marker = marker.cloned();
        let skip_if_present = skip_if_present.cloned();
        let fingerprint = fingerprint.clone();
        self.block_write(move |conn| {
            // RAII transaction (#1000) — was a manual `SAVEPOINT ingest_bootstrap` dance;
            // now a `Transaction` object so `record_if_absent`'s `&Transaction` contract
            // is met and rollback is by drop. A block_write conn is in autocommit on the
            // normal path (the `test-util` `raw_exec` seam aside), so this begins a fresh
            // tx, as `insert_fact` already does.
            let tx = conn
                .unchecked_transaction()
                .map_err(StorageError::backend)?;
            let outcome = (|| -> Result<BootstrapIngestOutcome> {
                // Authoritative idempotency guard, checked FIRST inside the savepoint
                // (under the write lock): a matching event ⟹ the batch is a no-op. This
                // restores the pre-#816 check-and-write atomicity — before the seam trim
                // the count and the marker insert shared one write connection, so
                // concurrent same-session bootstraps could not both write a marker; after
                // the trim the facade's `count_events` early-out runs on the READ pool,
                // racing this write. Re-checking here closes that TOCTOU (#816 B1).
                if let Some(filter) = &skip_if_present
                    && crate::store::events::EventStore::new(&tx, &upcaster).count(filter)? > 0
                {
                    return Ok(BootstrapIngestOutcome::Skipped);
                }
                // Session path: insert the marker first; its id anchors the batch's
                // provenance (backfilled onto every fact). Memory-dir path: no marker,
                // facts keep their own `source_event_id` (`None`).
                let marker_id = match &marker {
                    Some(marker) => {
                        Some(crate::store::events::EventStore::new(&tx, &upcaster).insert(marker)?)
                    }
                    None => None,
                };
                let fact_store = FactStore::new(&tx, expected_dim);
                let mut out = Vec::with_capacity(facts.len());
                let mut any_created = false;
                for mut fact in facts {
                    if let Some(marker_id) = marker_id {
                        // #520 dedup keys on content, so a reinforced fact keeps its
                        // original source event; only newly-created facts adopt this one.
                        fact.source_event_id = Some(marker_id);
                    }
                    let outcome = fact_store.insert_or_reinforce(&fact)?;
                    any_created |= matches!(outcome, ImportOutcome::Created(_));
                    out.push(outcome);
                }
                // #643: stamp the embedding identity only once a new vector has actually
                // been written, at the tail of the transaction so it commits atomically
                // with the facts it describes.
                if any_created {
                    crate::store::embedding_meta::record_if_absent(
                        &tx,
                        &fingerprint,
                        expected_dim,
                    )?;
                }
                Ok(BootstrapIngestOutcome::Ingested(out))
            })();
            match outcome {
                Ok(out) => {
                    tx.commit().map_err(StorageError::backend)?;
                    Ok(out)
                }
                Err(e) => {
                    // `tx` rolls back on drop — no manual `ROLLBACK TO`/`RELEASE` (whose
                    // failures were previously only logged).
                    drop(tx);
                    Err(e)
                }
            }
        })
        .await
    }

    // -------------------------------------------------------------------------
    // deferred embedding (#1021)
    // -------------------------------------------------------------------------

    // ATOMIC WRITE — the X'' row and its queue entry in one transaction; no vector, so no
    // identity stamp and no HNSW notify.
    async fn insert_fact_deferred(&self, fact: &NewFact, now: Timestamp) -> Result<i64> {
        let fact = fact.clone();
        let dim = self.embed_dim;
        self.block_write(move |c| crate::store::embed_queue::insert_deferred(c, &fact, dim, now))
            .await
    }

    // READ
    async fn next_embedding(&self, now: Timestamp) -> Result<NextEmbedding> {
        self.block_read(move |c| crate::store::embed_queue::next(c, now))
            .await
    }

    // READ
    async fn embed_queue_status(&self) -> Result<EmbedQueueStatus> {
        self.block_read(|c| {
            let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
            crate::store::embed_queue::read_status(&tx)
        })
        .await
    }

    // READ
    async fn embeddings_waiting(&self, ids: &[i64]) -> Result<HashSet<i64>> {
        let ids = ids.to_vec();
        self.block_read(move |c| crate::store::embed_queue::waiting_among(c, &ids))
            .await
    }

    // ATOMIC WRITE — fill the vector, drop the queue row, then index it post-commit.
    async fn complete_embedding(
        &self,
        fact_id: i64,
        embedding: &[f32],
        fingerprint: &EmbeddingFingerprint,
        expected_dim: usize,
        now: Timestamp,
    ) -> Result<()> {
        let embedding = embedding.to_vec();
        let fingerprint = fingerprint.clone();
        let (written_active, embedding) = self
            .block_write(move |c| {
                let written_active = crate::store::embed_queue::complete(
                    c,
                    fact_id,
                    &embedding,
                    &fingerprint,
                    expected_dim,
                    now,
                )?;
                Ok((written_active, embedding))
            })
            .await?;
        // The vector is durably committed, so this `?` can only surface the post-commit
        // `IndexInconsistent` carve-out (rebuild the index, never retry the write).
        #[cfg(feature = "ann")]
        if written_active {
            self.hnsw_notify_insert(fact_id, &embedding)?;
        }
        #[cfg(not(feature = "ann"))]
        let _ = (written_active, embedding);
        Ok(())
    }

    // WRITE
    async fn record_embedding_failure(
        &self,
        fact_id: i64,
        error: &str,
        failure: EmbeddingFailure,
        now: Timestamp,
    ) -> Result<()> {
        let error = error.to_owned();
        self.block_write(move |c| {
            crate::store::embed_queue::record_failure(c, fact_id, &error, failure, now)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use me_types::types::Timestamp;

    use super::super::SqliteBackend;
    use crate::pool::ConnectionPool;
    use crate::store::facts::FactStore;
    use crate::store::upcaster::UpcasterRegistry;
    use me_storage::graph::FactGraph;
    use me_types::error::{ConflictError, MemoryError};
    use me_types::types::{Edge, Fact, FactType, NewEdge, NewFact};

    const DIM: usize = 4;

    /// Build a `NewFact` with the given content and embedding (`scope_id=1`).
    fn fact(content: &str, embedding: [f32; DIM]) -> NewFact {
        NewFact {
            content: content.into(),
            content_hash: String::new(),
            embedding: embedding.to_vec(),
            fact_type: FactType::Episodic,
            t_created: Timestamp::now(),
            t_expired: None,
            t_valid: None,
            t_invalid: None,
            source_event_id: None,
            scope_id: 1,
            base_importance: 0.5,
            access_count: 0,
            last_accessed: Timestamp::now(),
            metadata: serde_json::json!({}),
            is_pinned: false,
        }
    }

    /// Seed facts directly via `FactStore` (write-lock held across the loop),
    /// return the shared pool. Pattern mirrors `search_index.rs::seeded()`.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the write guard is intentionally held across the seed loop"
    )]
    fn seeded(facts: &[NewFact]) -> Arc<ConnectionPool> {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            for f in facts {
                store.insert(f).unwrap();
            }
        }
        pool
    }

    fn backend(pool: Arc<ConnectionPool>) -> SqliteBackend {
        SqliteBackend::from_pool(pool, Arc::new(UpcasterRegistry::new()))
    }

    // -------------------------------------------------------------------------
    // H4 — semantic errors pass through; read-only rejects writes
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn get_fact_missing_yields_not_found() {
        // H4: missing id → NotFound, NOT remapped to Storage(Backend).
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let err = be.get_fact(999).await.unwrap_err();
        assert!(
            matches!(err, MemoryError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn insert_on_read_only_backend_yields_read_only() {
        // H4: write through a read-only pool → ReadOnly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ro.db");
        {
            let _rw = ConnectionPool::open(&path, DIM, 2, None).unwrap();
        }
        let ro = ConnectionPool::open_read_only(&path, DIM, 2).unwrap();
        let be = SqliteBackend::from_pool(Arc::new(ro), Arc::new(UpcasterRegistry::new()));
        let err = be.insert_fact(&fact("x", [0.1; DIM])).await.unwrap_err();
        assert!(matches!(err, MemoryError::ReadOnly), "got {err:?}");
    }

    #[tokio::test]
    async fn expire_on_read_only_backend_yields_read_only() {
        // H4 (expire path): write through a read-only pool → ReadOnly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ro2.db");
        {
            let rw = SqliteBackend::from_pool(
                Arc::new(ConnectionPool::open(&path, DIM, 2, None).unwrap()),
                Arc::new(UpcasterRegistry::new()),
            );
            rw.insert_fact(&fact("x", [0.1; DIM])).await.unwrap();
        }
        let ro = ConnectionPool::open_read_only(&path, DIM, 2).unwrap();
        let be = SqliteBackend::from_pool(Arc::new(ro), Arc::new(UpcasterRegistry::new()));
        let err = be.expire_fact(1, Timestamp::now()).await.unwrap_err();
        assert!(matches!(err, MemoryError::ReadOnly), "got {err:?}");
    }

    // -------------------------------------------------------------------------
    // H2 — scope_ids contract: empty=ALL vs empty=NONE preserved verbatim
    // -------------------------------------------------------------------------

    /// `scope_ids=[]` on `list_pinned` means ALL scopes (empty=ALL).
    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard is intentionally held across the seed block"
    )]
    async fn list_pinned_facts_empty_scope_means_all() {
        // Seed: two pinned facts in scope_id=1 (the only scope guaranteed by schema init).
        // The empty=ALL contract is about the filter being disabled, not about spanning
        // physically distinct scopes — two rows in scope 1 with empty slice must return both.
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            let mut f1 = fact("pinned one", [0.1; DIM]);
            f1.is_pinned = true;
            let mut f2 = fact("pinned two", [0.2; DIM]);
            f2.is_pinned = true;
            store.insert(&f1).unwrap();
            store.insert(&f2).unwrap();
        }
        // Oracle: direct FactStore call with empty slice.
        let oracle: Vec<Fact> = {
            let conn = pool.read().unwrap();
            FactStore::new(&conn, DIM)
                .list_pinned(&[], usize::MAX)
                .unwrap()
        };
        let be = backend(Arc::clone(&pool));
        let got = be.list_pinned_facts(&[], None).await.unwrap();
        // Both should return the same 2 rows (empty = ALL scopes).
        assert_eq!(
            got.len(),
            2,
            "empty scope_ids should return all pinned facts"
        );
        assert_eq!(
            got.iter().map(|f| f.id).collect::<HashSet<_>>(),
            oracle.iter().map(|f| f.id).collect::<HashSet<_>>(),
        );
        // #395: the limit is honored through the port — a cap of 1 returns 1 row.
        let capped = be.list_pinned_facts(&[], Some(1)).await.unwrap();
        assert_eq!(capped.len(), 1, "limit=1 must cap at one pinned fact");
    }

    /// #396: `list_due_facts` honors `exclude` + `limit` through the port, and the
    /// uncapped scheduling shape (`exclude=[]`, `limit=None`) returns every due
    /// fact — matching the direct `FactStore` oracle.
    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard is intentionally held across the seed block"
    )]
    async fn list_due_facts_exclude_and_limit_through_port() {
        use me_types::types::Duration as TimeDelta;

        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let now = Timestamp::now();
        let mut seeded_ids = Vec::new();
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            // Four due facts (ascending t_valid) + one future (never due).
            for i in 0..4 {
                let mut f = fact(&format!("due {i}"), [0.1; DIM]);
                f.t_valid = Some(now - TimeDelta::hours(i64::from(4 - i)));
                seeded_ids.push(store.insert(&f).unwrap());
            }
            let mut future = fact("future", [0.2; DIM]);
            future.t_valid = Some(now + TimeDelta::hours(1));
            store.insert(&future).unwrap();
        }
        let be = backend(Arc::clone(&pool));

        // Uncapped scheduling shape through the port.
        let all_due = be.list_due_facts(now, &[], &[], None).await.unwrap();
        assert_eq!(all_due.len(), 4, "uncapped port returns all due facts");

        // Exclude the earliest, cap at 2 → the next two in t_valid ASC order.
        let exclude = vec![seeded_ids[0]];
        let got = be
            .list_due_facts(now, &[], &exclude, Some(2))
            .await
            .unwrap();
        let got_ids: Vec<i64> = got.iter().map(|f| f.id).collect();
        let oracle: Vec<i64> = all_due
            .iter()
            .filter(|f| f.id != seeded_ids[0])
            .take(2)
            .map(|f| f.id)
            .collect();
        assert_eq!(got_ids, oracle, "port exclude+limit must match filter+take");
        assert!(
            !got_ids.contains(&seeded_ids[0]),
            "excluded id must not appear"
        );
    }

    /// `scope_ids=[]` on `list_facts_by_scopes_recent` means NO scopes (empty=NONE).
    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard is intentionally held across the seed block"
    )]
    async fn list_facts_by_scopes_recent_empty_scope_means_none() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            store.insert(&fact("alpha", [0.1; DIM])).unwrap();
            store.insert(&fact("beta", [0.2; DIM])).unwrap();
        }
        // Oracle: FactStore with empty scope_ids.
        let oracle: Vec<Fact> = {
            let conn = pool.read().unwrap();
            FactStore::new(&conn, DIM)
                .list_by_scopes_recent(&[], 10, &HashSet::new())
                .unwrap()
        };
        let be = backend(Arc::clone(&pool));
        let got = be
            .list_facts_by_scopes_recent(&[], 10, &HashSet::new())
            .await
            .unwrap();
        // Both oracle and backend should return 0 (empty = NO scopes).
        assert!(got.is_empty(), "empty scope_ids should return no facts");
        assert_eq!(got, oracle);
    }

    /// `scope_ids=[]` on `list_active_facts_by_metadata_key_recent` means NO scopes (empty=NONE).
    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard is intentionally held across the seed block"
    )]
    async fn list_active_by_metadata_key_recent_empty_scope_means_none() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            let mut f = fact("with key", [0.1; DIM]);
            f.metadata = serde_json::json!({"insight": {"v": 1}});
            store.insert(&f).unwrap();
        }
        let oracle: Vec<Fact> = {
            let conn = pool.read().unwrap();
            FactStore::new(&conn, DIM)
                .list_active_by_metadata_key_recent(&[], "insight", 10)
                .unwrap()
        };
        let be = backend(Arc::clone(&pool));
        let got = be
            .list_active_facts_by_metadata_key_recent(&[], "insight", 10)
            .await
            .unwrap();
        assert!(got.is_empty(), "empty scope_ids = no scopes");
        assert_eq!(got, oracle);
    }

    // -------------------------------------------------------------------------
    // H3 — marker_key injection guard
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn list_active_by_metadata_key_recent_rejects_invalid_keys() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let invalid_keys = ["", "in'sight", "$.x", "a b", "a;b"];
        for key in invalid_keys {
            let err = be
                .list_active_facts_by_metadata_key_recent(&[1], key, 10)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    MemoryError::Conflict(ConflictError::QueryValidation(_))
                ),
                "key {key:?} should yield QueryValidation, got {err:?}"
            );
        }
    }

    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard is intentionally held across the seed block"
    )]
    async fn list_active_by_metadata_key_recent_happy_path_parity() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            let mut f = fact("with marker", [0.1; DIM]);
            f.metadata = serde_json::json!({"insight": {"v": 1}});
            store.insert(&f).unwrap();
            // A fact without the key — should not appear.
            store.insert(&fact("no marker", [0.2; DIM])).unwrap();
        }
        let oracle: Vec<Fact> = {
            let conn = pool.read().unwrap();
            FactStore::new(&conn, DIM)
                .list_active_by_metadata_key_recent(&[1], "insight", 10)
                .unwrap()
        };
        let be = backend(Arc::clone(&pool));
        let got = be
            .list_active_facts_by_metadata_key_recent(&[1], "insight", 10)
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got, oracle);
    }

    // -------------------------------------------------------------------------
    // Streaming — for_each_fact / for_each_edge / for_each_scope
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn for_each_fact_collects_same_as_direct_store() {
        let pool = seeded(&[
            fact("alpha", [0.1; DIM]),
            fact("beta", [0.2; DIM]),
            fact("gamma", [0.3; DIM]),
        ]);
        let oracle: Vec<i64> = {
            let conn = pool.read().unwrap();
            let mut ids = Vec::new();
            FactStore::new(&conn, DIM)
                .for_each(|f| {
                    ids.push(f.id);
                    Ok(())
                })
                .unwrap();
            ids
        };
        let be = backend(Arc::clone(&pool));
        let mut got: Vec<i64> = Vec::new();
        be.for_each_fact(&mut |f: Fact| {
            got.push(f.id);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(got, oracle);
        assert_eq!(got.len(), 3);
    }

    #[tokio::test]
    async fn for_each_fact_callback_error_propagates_and_stops_early() {
        let pool = seeded(&[
            fact("a", [0.1; DIM]),
            fact("b", [0.2; DIM]),
            fact("c", [0.3; DIM]),
        ]);
        let be = backend(pool);
        let mut count = 0usize;
        let err = be
            .for_each_fact(&mut |_f: Fact| {
                count += 1;
                if count == 2 {
                    return Err(MemoryError::Lineage("stop at 2".into()));
                }
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Lineage(ref m) if m == "stop at 2"),
            "callback error must propagate, got {err:?}"
        );
        assert_eq!(count, 2, "must stop early at the erroring row");
    }

    // -------------------------------------------------------------------------
    // Round-trips
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn fact_insert_get_round_trip() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let f = fact("hello world", [0.1; DIM]);
        let id = be.insert_fact(&f).await.unwrap();
        let got = be.get_fact(id).await.unwrap();
        assert_eq!(got.id, id);
        assert_eq!(got.content, "hello world");
    }

    #[tokio::test]
    async fn expire_fact_excludes_from_list_active() {
        let pool = seeded(&[fact("live", [0.1; DIM]), fact("to_expire", [0.2; DIM])]);
        let be = backend(Arc::clone(&pool));
        // Get the id of the second fact.
        let all = be.list_all_facts().await.unwrap();
        let expire_id = all.iter().find(|f| f.content == "to_expire").unwrap().id;
        be.expire_fact(expire_id, Timestamp::now()).await.unwrap();
        let active = be.list_active_facts(None).await.unwrap();
        assert_eq!(active.len(), 1);
        assert!(
            active.iter().all(|f| f.id != expire_id),
            "expired fact must not appear in list_active_facts"
        );
    }

    #[tokio::test]
    async fn edge_insert_get_list_by_source_round_trip() {
        // Seed a fact first (FK constraint).
        let pool = seeded(&[fact("src", [0.1; DIM]), fact("tgt", [0.2; DIM])]);
        let be = backend(Arc::clone(&pool));
        let all = be.list_all_facts().await.unwrap();
        let src_id = all[0].id;
        let tgt_id = all[1].id;
        let new_edge = NewEdge {
            source_fact_id: src_id,
            target_fact_id: tgt_id,
            relation_type: "related_to".into(),
            weight: 0.9,
            t_created: Timestamp::now(),
            t_expired: None,
            scope_id: 1,
        };
        let edge_id = be.insert_edge(&new_edge).await.unwrap();
        let got: Edge = be.get_edge(edge_id).await.unwrap();
        assert_eq!(got.source_fact_id, src_id);
        assert_eq!(got.target_fact_id, tgt_id);
        assert_eq!(got.relation_type, "related_to");

        let by_source = be.list_active_edges_by_source(src_id).await.unwrap();
        assert_eq!(by_source.len(), 1);
        assert_eq!(by_source[0].id, edge_id);
    }

    #[tokio::test]
    async fn scope_ensure_get_round_trip() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let leaf_id = be
            .ensure_scope_path("user:michael/project:demo")
            .await
            .unwrap();
        let scope = be.get_scope(leaf_id).await.unwrap();
        assert_eq!(scope.label, "project:demo");
        assert_eq!(scope.depth, 2);
    }

    // =========================================================================
    // Stage A — parity + rollback tests for atomic port methods
    // =========================================================================

    use crate::store::embedding_meta;
    use me_storage::schema::SchemaManager;
    use me_types::types::EmbeddingFingerprint;

    fn fp() -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("test-model", "tei", DIM)
    }

    fn mismatched_fp() -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("other-model", "tei", DIM)
    }

    // -------------------------------------------------------------------------
    // insert_fact_atomic
    // -------------------------------------------------------------------------

    /// Happy path: fact is inserted and `fact_id` is returned.
    #[tokio::test]
    async fn insert_fact_atomic_inserts_fact_and_stamps_identity() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let f = fact("hello", [0.1; DIM]);
        let id = be.insert_fact_atomic(&f, &fp(), DIM).await.unwrap();
        assert!(id > 0);
        let got = be.get_fact(id).await.unwrap();
        assert_eq!(got.content, "hello");
        // Identity must now be stamped in the DB.
        let stored = be.load_embedding_fingerprint().await.unwrap();
        assert_eq!(stored, Some(fp()));
    }

    /// Parity: `insert_fact_atomic` produces the same row as a direct
    /// `FactStore::insert` on a pre-stamped store.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn insert_fact_atomic_parity_with_direct_store() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        // Oracle: stamp identity + insert via direct FactStore.
        let oracle_id = {
            let conn = pool.write();
            {
                let tx = conn.unchecked_transaction().unwrap();
                embedding_meta::record_if_absent(&tx, &fp(), DIM).unwrap();
                tx.commit().unwrap();
            }
            FactStore::new(&conn, DIM)
                .insert(&fact("oracle", [0.2; DIM]))
                .unwrap()
        };
        // Subject: insert via port.
        let be = backend(Arc::clone(&pool));
        let subject_id = be
            .insert_fact_atomic(&fact("subject", [0.3; DIM]), &fp(), DIM)
            .await
            .unwrap();

        // Both ids exist and are distinct.
        assert_ne!(oracle_id, subject_id);
        let oracle_row = be.get_fact(oracle_id).await.unwrap();
        let subject_row = be.get_fact(subject_id).await.unwrap();
        assert_eq!(oracle_row.content, "oracle");
        assert_eq!(subject_row.content, "subject");
    }

    /// Crash-injection / rollback: a mismatched fingerprint inside the tx causes
    /// an error — the fact must NOT have been persisted (store byte-identical).
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn insert_fact_atomic_rollback_on_fingerprint_mismatch() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        // Pre-stamp the store with fp(), then try to insert with a mismatched one.
        {
            let conn = pool.write();
            let tx = conn.unchecked_transaction().unwrap();
            embedding_meta::record_if_absent(&tx, &fp(), DIM).unwrap();
            tx.commit().unwrap();
        }
        let be = backend(Arc::clone(&pool));
        let err = be
            .insert_fact_atomic(&fact("bad", [0.1; DIM]), &mismatched_fp(), DIM)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::EmbeddingModelMismatch { .. }),
            "expected EmbeddingModelMismatch, got {err:?}"
        );
        // Store must be byte-identical: no facts inserted.
        let all = be.list_all_facts().await.unwrap();
        assert!(
            all.is_empty(),
            "rollback must leave no fact in the store; got {all:?}"
        );
    }

    /// #1000: `mark_facts_dream_cycled` wraps its per-id `merge_metadata` loop in a
    /// transaction, so a mid-batch failure rolls back the WHOLE batch. Without the wrap,
    /// the first (valid) id would autocommit its `dream_cycle` marker and the call would
    /// still return `Err` — silently excluding that fact from every later cycle. This is
    /// the regression witness cross-model review of #1000 asked for; it is mutation-proof
    /// (neutralize the `unchecked_transaction()` in `mark_facts_dream_cycled` and the
    /// final assertion fails because `real_id` ends up stamped).
    #[tokio::test]
    async fn mark_facts_dream_cycled_rolls_back_on_partial_failure() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend(Arc::clone(&pool));
        // One real fact, then mark it alongside a non-existent id: the loop stamps
        // `real_id` first, then hits `NotFound` on 9999.
        let real_id = be
            .insert_fact_atomic(&fact("real", [0.1; DIM]), &fp(), DIM)
            .await
            .unwrap();
        let err = be
            .mark_facts_dream_cycled(&[real_id, 9999], 7, Timestamp::now())
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::NotFound(_)),
            "expected NotFound on the missing id, got {err:?}"
        );
        // CRUX: the whole batch rolled back — `real_id` must NOT carry a `dream_cycle`
        // marker, so it is still eligible for future cycles.
        let f = be.get_fact(real_id).await.unwrap();
        assert!(
            f.metadata.get("dream_cycle").is_none(),
            "partial mark must roll back: real_id was stamped despite the batch failing"
        );
    }

    /// #614 orphan-vector guard: a fresh (un-stamped) store must accept the
    /// first insert (establishing identity) and reject a second insert whose
    /// declared fingerprint disagrees.
    #[tokio::test]
    async fn insert_fact_atomic_orphan_vector_guard_614() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        // First insert: establishes fp() as the stored identity.
        let id1 = be
            .insert_fact_atomic(&fact("first", [0.1; DIM]), &fp(), DIM)
            .await
            .unwrap();
        assert!(id1 > 0);
        // Second insert with a different model: must be rejected.
        let err = be
            .insert_fact_atomic(&fact("second", [0.2; DIM]), &mismatched_fp(), DIM)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::EmbeddingModelMismatch { .. }),
            "expected EmbeddingModelMismatch on second insert, got {err:?}"
        );
        // Only the first fact exists.
        assert_eq!(be.list_all_facts().await.unwrap().len(), 1);
    }

    // -------------------------------------------------------------------------
    // insert_facts_batch_atomic
    // -------------------------------------------------------------------------

    /// Happy path: batch inserts all facts and returns ids in order.
    #[tokio::test]
    async fn insert_facts_batch_atomic_inserts_all_facts() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let facts = vec![
            fact("a", [0.1; DIM]),
            fact("b", [0.2; DIM]),
            fact("c", [0.3; DIM]),
        ];
        let paths: Vec<Option<String>> = vec![None, None, None];
        let (ids, scope_ids_to_cache) = be
            .insert_facts_batch_atomic(&facts, &paths, &fp(), DIM)
            .await
            .unwrap();
        assert_eq!(ids.len(), 3);
        assert!(
            scope_ids_to_cache.is_empty(),
            "root-scope paths produce no cache entries"
        );
        for (i, id) in ids.iter().enumerate() {
            let got = be.get_fact(*id).await.unwrap();
            let expected_content = ["a", "b", "c"][i];
            assert_eq!(got.content, expected_content);
        }
    }

    /// Mismatched `facts` / `scope_paths` lengths must return a typed error, not
    /// panic on an out-of-bounds scope-id index inside the savepoint loop.
    #[tokio::test]
    async fn insert_facts_batch_atomic_rejects_length_mismatch() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let facts = vec![fact("a", [0.1; DIM]), fact("b", [0.2; DIM])];
        let paths: Vec<Option<String>> = vec![None]; // one short
        let err = be
            .insert_facts_batch_atomic(&facts, &paths, &fp(), DIM)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Internal(ref m) if m.contains("length mismatch")),
            "expected a length-mismatch Internal error, got {err:?}"
        );
    }

    /// Scope split: a named scope path is resolved inside the savepoint and its id
    /// is returned in `scope_ids_to_cache` for the engine to update `scope_tree`.
    #[tokio::test]
    async fn insert_facts_batch_atomic_returns_scope_ids_to_cache() {
        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let facts = vec![fact("scoped", [0.1; DIM])];
        let paths: Vec<Option<String>> = vec![Some("user:test/project:foo".to_owned())];
        let (ids, scope_ids_to_cache) = be
            .insert_facts_batch_atomic(&facts, &paths, &fp(), DIM)
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
        // The new scope ids must be non-empty (at least one new scope created).
        assert!(
            !scope_ids_to_cache.is_empty(),
            "named scope must produce scope_ids_to_cache"
        );
        // The inserted fact's scope_id must be in the returned set.
        let inserted = be.get_fact(ids[0]).await.unwrap();
        assert!(
            scope_ids_to_cache.contains(&inserted.scope_id) || inserted.scope_id == 1,
            "fact scope_id must be root or in the returned cache set"
        );
    }

    /// Rollback: injecting a dim-mismatch error on the stamp step aborts the
    /// savepoint — no facts are persisted.
    #[tokio::test]
    async fn insert_facts_batch_atomic_rollback_on_stamp_error() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend(Arc::clone(&pool));
        // Pre-stamp with fp() so a mismatched fingerprint fails.
        be.insert_fact_atomic(&fact("seed", [0.9; DIM]), &fp(), DIM)
            .await
            .unwrap();

        let batch = vec![fact("bad1", [0.1; DIM]), fact("bad2", [0.2; DIM])];
        let paths: Vec<Option<String>> = vec![None, None];
        let err = be
            .insert_facts_batch_atomic(&batch, &paths, &mismatched_fp(), DIM)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::EmbeddingModelMismatch { .. }),
            "expected EmbeddingModelMismatch, got {err:?}"
        );
        // Only the seed fact is in the store (the batch was rolled back).
        assert_eq!(
            be.list_all_facts().await.unwrap().len(),
            1,
            "batch rollback must leave only the seed fact"
        );
    }

    // -------------------------------------------------------------------------
    // insert_cosession_edges_atomic
    // -------------------------------------------------------------------------

    /// Happy path: edges are created between all fact pairs (bidirectional).
    #[tokio::test]
    async fn insert_cosession_edges_atomic_creates_bidirectional_edges() {
        let pool = seeded(&[fact("a", [0.1; DIM]), fact("b", [0.2; DIM])]);
        let be = backend(Arc::clone(&pool));
        let all = be.list_all_facts().await.unwrap();
        let fact_ids: Vec<i64> = all.iter().map(|f| f.id).collect();
        let now = Timestamp::now();
        let new_edges = be
            .insert_cosession_edges_atomic(&fact_ids, "co_session", 0.5, 1, now)
            .await
            .unwrap();
        // 2 facts → 2 directed edges (A→B and B→A).
        assert_eq!(new_edges.len(), 2, "expected 2 directed co-session edges");
        // Each entry is (edge_id, src, tgt) — edge_id > 0.
        for (edge_id, src, tgt) in &new_edges {
            assert!(*edge_id > 0);
            assert_ne!(src, tgt);
        }
        // Persisted in the edge table.
        let db_edges = be.list_active_edges().await.unwrap();
        assert_eq!(db_edges.len(), 2);
    }

    /// Idempotent: calling again for the same session creates no duplicate edges.
    #[tokio::test]
    async fn insert_cosession_edges_atomic_is_idempotent() {
        let pool = seeded(&[fact("x", [0.1; DIM]), fact("y", [0.2; DIM])]);
        let be = backend(Arc::clone(&pool));
        let all = be.list_all_facts().await.unwrap();
        let fact_ids: Vec<i64> = all.iter().map(|f| f.id).collect();
        let now = Timestamp::now();
        let first = be
            .insert_cosession_edges_atomic(&fact_ids, "co_session", 0.5, 1, now)
            .await
            .unwrap();
        let second = be
            .insert_cosession_edges_atomic(&fact_ids, "co_session", 0.5, 1, now)
            .await
            .unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(
            second.len(),
            0,
            "idempotent: second call must create no new edges"
        );
        assert_eq!(be.list_active_edges().await.unwrap().len(), 2);
    }

    /// Crash-injection / rollback: including a non-existent `fact_id` triggers a
    /// foreign-key violation mid-transaction (the `edges.source_fact_id` FK on
    /// `facts.id` is enforced). Every edge insert that ran earlier in the tx must
    /// be rolled back — the `edges` table is byte-identical to its state before
    /// the call.
    ///
    /// Proof of atomicity (stronger than `is_err()`): we assert the exact edge
    /// count after the error, not just that an error occurred.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn insert_cosession_edges_atomic_rollback_on_error() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        // Seed two real facts.
        let (real_a, real_b) = {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            let a = store.insert(&fact("p", [0.1; DIM])).unwrap();
            let b = store.insert(&fact("q", [0.2; DIM])).unwrap();
            (a, b)
        };

        let be = backend(Arc::clone(&pool));

        // Assert baseline: no edges exist yet.
        assert!(
            be.list_active_edges().await.unwrap().is_empty(),
            "baseline: edges table must be empty before the call"
        );

        // Pass [real_a, real_b, fake_id]. The method iterates pairs:
        //   (a,b) → insert OK (inside tx, not yet committed)
        //   (b,a) → insert OK
        //   (a,fake) → FK violation: `source_fact_id` references non-existent row
        //   (fake,a) → never reached
        //   (b,fake) → never reached
        // The whole transaction rolls back; no edges are committed.
        let fake_id: i64 = 99_999;
        let fact_ids = vec![real_a, real_b, fake_id];
        let err = be
            .insert_cosession_edges_atomic(&fact_ids, "co_session", 0.5, 1, Timestamp::now())
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Storage(_)),
            "expected a storage/database error from FK violation, got {err:?}"
        );

        // Byte-identical assertion: edges table is still empty — exactly as before.
        let edges_after = be.list_active_edges().await.unwrap();
        assert!(
            edges_after.is_empty(),
            "rollback must leave edges table byte-identical (empty); got {edges_after:?}"
        );
    }

    // -------------------------------------------------------------------------
    // resolve_conflict_atomic — single-transaction conflict resolution
    // (#728 review finding A: the cutover had decomposed this into separate
    // per-call port transactions, losing all-or-nothing semantics.)
    // -------------------------------------------------------------------------

    /// Happy path: an `Update` expires+invalidates the old fact, inserts the
    /// replacement, and creates a `contradicts` edge — all committed together.
    #[tokio::test]
    async fn resolve_conflict_atomic_update_commits_all() {
        let pool = seeded(&[fact("old", [0.1; DIM])]);
        let be = backend(Arc::clone(&pool));
        let old_id = be.list_active_facts(None).await.unwrap()[0].id;

        let new = fact("new", [0.9; DIM]);
        let (new_id, edge_id) = be
            .resolve_conflict_atomic(
                me_traits::CrudDecision::Update,
                old_id,
                &new,
                "contradicts",
                1.0,
                Timestamp::now(),
            )
            .await
            .unwrap();

        let new_id = new_id.expect("Update returns the replacement fact id");
        assert!(edge_id.is_some(), "Update must create a contradicts edge");

        // Old fact expired + invalidated (both bi-temporal columns set).
        let old = be.get_fact(old_id).await.unwrap();
        assert!(old.t_expired.is_some(), "old fact must be expired");
        assert!(old.t_invalid.is_some(), "old fact must be invalidated");
        // Replacement fact active.
        let replacement = be.get_fact(new_id).await.unwrap();
        assert!(replacement.t_expired.is_none(), "new fact must be active");
        // The contradicts edge new → old exists.
        let edges = be.list_active_edges().await.unwrap();
        assert!(
            edges.iter().any(|e| e.source_fact_id == new_id
                && e.target_fact_id == old_id
                && e.relation_type == "contradicts"),
            "a contradicts edge new→old must exist; got {edges:?}"
        );
    }

    /// Rollback (the data-loss guard): if the replacement insert fails mid-transaction
    /// (here via a wrong-dimension embedding, which `FactStore::insert` rejects with
    /// `EmbeddingDimension`), the WHOLE `Update` rolls back — the old fact is STILL
    /// active, not expired+invalidated with no successor, and nothing new is committed.
    #[tokio::test]
    async fn resolve_conflict_atomic_rollback_leaves_old_fact_active() {
        let pool = seeded(&[fact("old", [0.1; DIM])]);
        let be = backend(Arc::clone(&pool));
        let old_id = be.list_active_facts(None).await.unwrap()[0].id;

        // Replacement with a WRONG embedding dimension: inside the tx, expire_and_invalidate
        // runs first (it would commit the old fact's death), THEN FactStore::insert fails.
        let mut bad = fact("bad", [0.5; DIM]);
        bad.embedding = vec![0.5; DIM + 1];

        let err = be
            .resolve_conflict_atomic(
                me_traits::CrudDecision::Update,
                old_id,
                &bad,
                "contradicts",
                1.0,
                Timestamp::now(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::EmbeddingDimension { .. }),
            "expected EmbeddingDimension from the wrong-dim insert, got {err:?}"
        );

        // The transaction must have rolled back: the old fact is STILL active — NOT
        // expired+invalidated with no successor (that would be the silent data loss).
        let old = be.get_fact(old_id).await.unwrap();
        assert!(
            old.t_expired.is_none() && old.t_invalid.is_none(),
            "rollback must leave the old fact active; got t_expired={:?} t_invalid={:?}",
            old.t_expired,
            old.t_invalid
        );
        // Exactly one active fact (the original) — no replacement committed.
        assert_eq!(
            be.list_active_facts(None).await.unwrap().len(),
            1,
            "rollback must leave exactly the original active fact"
        );
    }

    /// #335 (TOCTOU): an `Add` whose `old_id` was expired *after* the arbiter
    /// decided (but before this transaction) must be rejected with `NotFound`
    /// rather than create a `supplements` edge against an already-expired fact.
    /// The in-transaction re-validation is what closes the race.
    #[tokio::test]
    async fn resolve_conflict_atomic_add_on_expired_old_rejects() {
        let pool = seeded(&[fact("old", [0.1; DIM])]);
        let be = backend(Arc::clone(&pool));
        let old_id = be.list_active_facts(None).await.unwrap()[0].id;

        // Expire old_id first — stands in for a concurrent Delete landing in the
        // read→write window.
        be.resolve_conflict_atomic(
            me_traits::CrudDecision::Delete,
            old_id,
            &fact("ignored", [0.0; DIM]),
            "",
            1.0,
            Timestamp::now(),
        )
        .await
        .unwrap();

        // Add against the now-expired old_id must be rejected.
        let err = be
            .resolve_conflict_atomic(
                me_traits::CrudDecision::Add,
                old_id,
                &fact("supplement", [0.5; DIM]),
                "supplements",
                1.0,
                Timestamp::now(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::NotFound(_)),
            "Add against an expired old_id must be NotFound (TOCTOU #335), got {err:?}"
        );

        // Byte-identical on error: the rejected Add wrote nothing — no supplement
        // fact (old is expired ⇒ zero active facts) and no edge.
        assert_eq!(
            be.list_active_facts(None).await.unwrap().len(),
            0,
            "the rejected Add must not have inserted a supplement fact"
        );
        assert!(
            be.list_active_edges().await.unwrap().is_empty(),
            "the rejected Add must not have created a supplements edge"
        );
    }

    // -------------------------------------------------------------------------
    // select_archive_candidates (read method)
    // -------------------------------------------------------------------------

    /// Parity: `select_archive_candidates` matches direct `FactStore::list_archive_candidates`.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn select_archive_candidates_parity_with_direct_store() {
        use me_types::types::Duration;
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let cutoff = Timestamp::now();
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            // Expired fact (qualifies as candidate).
            let mut expired = fact("expired", [0.1; DIM]);
            expired.t_expired = Some(cutoff - Duration::hours(1));
            store.insert(&expired).unwrap();
            // Active fact (must NOT appear as candidate).
            store.insert(&fact("active", [0.2; DIM])).unwrap();
        }
        // Oracle: direct FactStore call.
        let oracle_facts = {
            let conn = pool.read().unwrap();
            crate::store::facts::FactStore::new(&conn, DIM)
                .list_archive_candidates(cutoff + Duration::hours(1))
                .unwrap()
        };
        let be = backend(Arc::clone(&pool));
        let port_facts = be
            .select_archive_candidates(cutoff + Duration::hours(1))
            .await
            .unwrap()
            .facts;
        let oracle_ids: Vec<i64> = oracle_facts.iter().map(|f| f.id).collect();
        let port_ids: Vec<i64> = port_facts.iter().map(|f| f.id).collect();
        assert_eq!(
            oracle_ids, port_ids,
            "port must return same candidates as direct store"
        );
        assert_eq!(port_facts.len(), 1, "only the expired fact qualifies");
    }

    /// #1061: the candidates come with the identity their vectors were made under, read
    /// in the same transaction; an unstamped store records none.
    #[tokio::test]
    async fn select_archive_candidates_reads_the_identity_with_its_candidates() {
        use me_types::types::Duration;
        use me_types::types::EmbeddingFingerprint;
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend(Arc::clone(&pool));
        let later = Timestamp::now() + Duration::hours(1);
        assert_eq!(
            be.select_archive_candidates(later)
                .await
                .unwrap()
                .embedding_identity,
            None
        );
        let identity = EmbeddingFingerprint::new("model", "provider", DIM);
        let conn = pool.write();
        let tx = conn.unchecked_transaction().unwrap();
        crate::store::embedding_meta::store(&tx, &identity).unwrap();
        tx.commit().unwrap();
        drop(conn);
        assert_eq!(
            be.select_archive_candidates(later)
                .await
                .unwrap()
                .embedding_identity,
            Some(identity)
        );
    }

    #[tokio::test]
    async fn bootstrap_batch_skips_under_lock_when_marker_present() {
        // #816 B1: `skip_if_present` is the AUTHORITATIVE idempotency guard — it runs
        // inside the savepoint (under the write lock), so a same-session bootstrap whose
        // marker already exists is forced to a no-op. Deterministic proxy for the
        // concurrent race the pre-fix TOCTOU allowed: pre-seed the marker via a first
        // ingest, then a second call with the matching filter must return `Skipped` and
        // leave the event log unchanged (no duplicate marker — the actual damage).
        use me_storage::{BootstrapIngestOutcome, EventLog};
        use me_types::types::{EmbeddingFingerprint, EventFilter, EventType, NewEvent};

        let be = backend(Arc::new(ConnectionPool::open_memory(DIM).unwrap()));
        let fp = EmbeddingFingerprint::new("mock", "test", DIM);
        let marker = NewEvent {
            timestamp: Timestamp::now(),
            event_type: EventType::SystemEvent,
            payload: serde_json::json!({ "action": "bootstrap_session", "session_id": "s1" }),
            source: "bootstrap".into(),
            session_id: Some("s1".into()),
            scope_id: 1,
            origin_node_id: "bootstrap".into(),
            sequence_id: 0,
            created_at: None,
        };
        let filter = EventFilter {
            session_id: Some("s1".into()),
            source: Some("bootstrap".into()),
            ..EventFilter::default()
        };

        // 1st ingest: the filter matches nothing yet → Ingested (marker + one fact).
        let first = be
            .ingest_bootstrap_batch_atomic(
                Some(&marker),
                Some(&filter),
                vec![fact("a", [0.1; DIM])],
                &fp,
                DIM,
            )
            .await
            .unwrap();
        assert!(
            matches!(first, BootstrapIngestOutcome::Ingested(ref f) if f.len() == 1),
            "first ingest must commit the batch"
        );
        assert_eq!(
            be.count_events(&filter).await.unwrap(),
            1,
            "exactly one marker after the first ingest"
        );

        // 2nd ingest, SAME filter: the marker now exists → Skipped, nothing written.
        let second = be
            .ingest_bootstrap_batch_atomic(
                Some(&marker),
                Some(&filter),
                vec![fact("b", [0.2; DIM])],
                &fp,
                DIM,
            )
            .await
            .unwrap();
        assert!(
            matches!(second, BootstrapIngestOutcome::Skipped),
            "second ingest must skip under the lock when the marker is already present"
        );
        assert_eq!(
            be.count_events(&filter).await.unwrap(),
            1,
            "a skipped ingest must NOT insert a duplicate marker (the pre-fix TOCTOU damage)"
        );
    }

    /// Block `content` as a forget does (#1023).
    fn tombstone(pool: &ConnectionPool, content: &str) {
        pool.write()
            .execute(
                "INSERT INTO fact_tombstones (content_hash, forgotten_at) VALUES (?1, 't')",
                [crate::store::facts::content_hash(content)],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn ingest_bootstrap_batch_reports_blocked_facts() {
        use me_storage::{BootstrapIngestOutcome, ImportOutcome};
        use me_types::types::EmbeddingFingerprint;
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        tombstone(&pool, "forgotten");
        let be = backend(Arc::clone(&pool));
        let fp = EmbeddingFingerprint::new("mock", "test", DIM);
        let marker = me_types::types::NewEvent {
            timestamp: Timestamp::now(),
            event_type: me_types::types::EventType::SystemEvent,
            payload: serde_json::json!({}),
            source: "bootstrap".into(),
            session_id: Some("s".into()),
            scope_id: 1,
            origin_node_id: "bootstrap".into(),
            sequence_id: 0,
            created_at: None,
        };
        for marker in [Some(&marker), None] {
            let outcome = be
                .ingest_bootstrap_batch_atomic(
                    marker,
                    None,
                    vec![fact("forgotten", [0.1; DIM]), fact("fresh", [0.2; DIM])],
                    &fp,
                    DIM,
                )
                .await
                .unwrap();
            let BootstrapIngestOutcome::Ingested(outcomes) = outcome else {
                panic!("no skip filter, so the batch is ingested");
            };
            assert_eq!(outcomes[0], ImportOutcome::Blocked);
            assert!(matches!(
                outcomes[1],
                ImportOutcome::Created(_) | ImportOutcome::Reinforced(_)
            ));
        }
        assert_eq!(
            be.list_all_facts().await.unwrap().len(),
            1,
            "only the fresh fact"
        );
    }

    #[tokio::test]
    async fn batch_and_conflict_inserts_refuse_forgotten_content() {
        use me_types::error::{ConflictError, MemoryError};
        use me_types::types::EmbeddingFingerprint;
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend(Arc::clone(&pool));
        let fp = EmbeddingFingerprint::new("mock", "test", DIM);
        let old = be
            .insert_fact_atomic(&fact("old", [0.3; DIM]), &fp, DIM)
            .await
            .unwrap();
        tombstone(&pool, "forgotten");
        let is_forgotten =
            |e: &MemoryError| matches!(e, MemoryError::Conflict(ConflictError::Forgotten));
        let err = be
            .insert_facts_batch_atomic(
                &[fact("fresh", [0.1; DIM]), fact("forgotten", [0.1; DIM])],
                &[None, None],
                &fp,
                DIM,
            )
            .await
            .unwrap_err();
        assert!(is_forgotten(&err), "{err:?}");
        for decision in [
            me_traits::CrudDecision::Add,
            me_traits::CrudDecision::Update,
        ] {
            let err = be
                .resolve_conflict_atomic(
                    decision,
                    old,
                    &fact("forgotten", [0.1; DIM]),
                    "related",
                    1.0,
                    Timestamp::now(),
                )
                .await
                .unwrap_err();
            assert!(is_forgotten(&err), "{err:?}");
        }
        let all = be.list_all_facts().await.unwrap();
        assert_eq!(all.len(), 1, "nothing written");
        assert!(all[0].t_expired.is_none(), "the old fact stays active");
    }

    #[tokio::test]
    async fn insert_fact_atomic_accepts_forgotten_content() {
        use me_types::types::EmbeddingFingerprint;
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        tombstone(&pool, "asserted again");
        let be = backend(Arc::clone(&pool));
        let fp = EmbeddingFingerprint::new("mock", "test", DIM);
        be.insert_fact_atomic(&fact("asserted again", [0.1; DIM]), &fp, DIM)
            .await
            .unwrap();
    }

    // -------------------------------------------------------------------------
    // deferred embedding (#1021)
    // -------------------------------------------------------------------------

    fn without_vector(content: &str) -> NewFact {
        NewFact {
            embedding: Vec::new(),
            ..fact(content, [0.0; DIM])
        }
    }

    fn count(pool: &ConnectionPool, sql: &str) -> i64 {
        pool.write().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[tokio::test]
    async fn a_deferred_insert_writes_the_row_and_its_queue_entry_together() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend(Arc::clone(&pool));
        let now = Timestamp::now();
        let id = be
            .insert_fact_deferred(&without_vector("later"), now)
            .await
            .unwrap();

        let row: (i64, String, String, i64, Option<String>) = pool
            .write()
            .query_row(
                "SELECT length(f.embedding), q.enqueued_at, q.next_attempt_at, q.attempts, q.failed_at
                   FROM facts f JOIN embed_queue q ON q.fact_id = f.id WHERE f.id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (0, now.to_rfc3339(), now.to_rfc3339(), 0, None),
            "an X'' row, due at once"
        );

        assert!(matches!(
            be.insert_fact_deferred(&fact("has one", [0.1; DIM]), now)
                .await,
            Err(MemoryError::EmbeddingDimension {
                expected: 0,
                actual: DIM
            })
        ));
        assert!(matches!(
            be.insert_fact(&without_vector("no vector")).await,
            Err(MemoryError::EmbeddingDimension {
                expected: DIM,
                actual: 0
            })
        ));
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM facts"), 1);
    }

    /// A store whose facts all wait has no identity, so its first deferred insert records the
    /// dimension the CLI opens it at; the first vector's identity then replaces it.
    #[tokio::test]
    async fn the_store_dimension_is_written_once_and_never_beside_an_identity() {
        use me_storage::SchemaManager;
        use me_types::types::EmbeddingFingerprint;
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend(Arc::clone(&pool));
        let dim = || crate::store::schema::get_config(&pool.write(), "embed_dim").unwrap();
        let now = Timestamp::now();

        let first = be
            .insert_fact_deferred(&without_vector("first"), now)
            .await
            .unwrap();
        assert_eq!(dim(), Some(DIM.to_string()));
        pool.write()
            .execute("UPDATE config SET value = '7' WHERE key = 'embed_dim'", [])
            .unwrap();
        be.insert_fact_deferred(&without_vector("second"), now)
            .await
            .unwrap();
        assert_eq!(dim(), Some("7".into()), "written once");

        be.complete_embedding(
            first,
            &[0.1; DIM],
            &EmbeddingFingerprint::new("mock", "test", DIM),
            DIM,
            now,
        )
        .await
        .unwrap();
        assert_eq!(
            be.load_embedding_fingerprint()
                .await
                .unwrap()
                .map(|fp| fp.dim),
            Some(DIM)
        );
        assert_eq!(dim(), None, "the identity is the store's one dimension");
        be.insert_fact_deferred(&without_vector("third"), now)
            .await
            .unwrap();
        assert_eq!(dim(), None);
    }

    #[tokio::test]
    async fn a_deferred_insert_that_fails_leaves_nothing() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        pool.write()
            .execute_batch(
                "CREATE TRIGGER refuse_queue BEFORE INSERT ON embed_queue
                 BEGIN SELECT RAISE(ABORT, 'queue refused'); END;",
            )
            .unwrap();
        let be = backend(Arc::clone(&pool));
        be.insert_fact_deferred(&without_vector("later"), Timestamp::now())
            .await
            .unwrap_err();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM facts"), 0);
    }

    #[cfg(feature = "ann")]
    #[tokio::test]
    async fn reinforcing_a_deferred_fact_leaves_it_queued_and_unindexed() {
        use crate::search::strategy::SearchConfig;
        use me_storage::{BootstrapIngestOutcome, ImportOutcome, SchemaManager};
        use me_types::types::EmbeddingFingerprint;

        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = SqliteBackend::from_pool(Arc::clone(&pool), Arc::new(UpcasterRegistry::new()))
            .with_search_config(SearchConfig { ann_threshold: 0 })
            .unwrap();
        let now = Timestamp::now();
        let a = be
            .insert_fact_deferred(&without_vector("convention a"), now)
            .await
            .unwrap();
        let b = be
            .insert_fact_deferred(&without_vector("convention b"), now)
            .await
            .unwrap();

        let outcome = be
            .ingest_bootstrap_batch_atomic(
                None,
                None,
                vec![
                    fact("convention a", [1.0, 0.0, 0.0, 0.0]),
                    fact("convention b", [0.0, 1.0, 0.0, 0.0]),
                ],
                &EmbeddingFingerprint::new("mock", "test", DIM),
                DIM,
            )
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BootstrapIngestOutcome::Ingested(ref out)
                if out == &[ImportOutcome::Reinforced(a), ImportOutcome::Reinforced(b)]
        ));
        assert_eq!(
            be.hnsw.as_ref().unwrap().active_count(),
            0,
            "the index never gets a vector its row lacks"
        );
        assert!(
            be.load_embedding_fingerprint().await.unwrap().is_none(),
            "no vector written, so no identity recorded"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM embed_queue q JOIN facts f ON f.id = q.fact_id
                  WHERE length(f.embedding) = 0"
            ),
            2,
            "every row still waits for the drain"
        );
    }
}
