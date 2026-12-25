use crate::error::Result;
use crate::search::MemoryQuery;
use crate::types::search::{QueryDiagnostics, QueryResponse, SearchQuery, SearchResult};

use super::MemoryEngine;

impl MemoryEngine {
    /// Query facts using hybrid search (FTS5 + vector + RRF).
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on query failure.
    /// Returns `MemoryError::Reranker` if a configured [`Reranker`](crate::traits::Reranker)
    /// fails or returns an invalid permutation.
    ///
    /// # Panics
    ///
    /// Panics if internal candidate de-duplication yields an inconsistent
    /// index — an invariant that should never be violated in practice.
    pub async fn query(&self, query: &SearchQuery) -> Result<Vec<SearchResult>> {
        me_query::execute::query(
            self.mem_ctx(),
            &self.scope_tree,
            self.reranker.as_ref(),
            query,
        )
        .await
    }

    /// Execute a composed query using the [`MemoryQuery`] builder.
    ///
    /// Routes to hybrid search (FTS + vector) when text/embedding is present,
    /// or to store-level queries (importance, pinned, period) otherwise.
    /// All code paths enforce the temporal safety invariant: future-dated facts
    /// (`t_valid > now`) are excluded unless overridden by `valid_at` or `period`.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Conflict` if:
    /// - `period_start` is set without `period_end` (or vice versa)
    /// - `valid_at` and `period` are both set (mutually exclusive)
    /// - `period_start` is not before `period_end` (an empty or reversed period)
    /// - `search_mode` conflicts with available text/embedding inputs
    ///
    /// Returns `MemoryError::Storage` on query failure.
    pub async fn execute_query(&self, query: &MemoryQuery) -> Result<QueryResponse> {
        self.execute_query_with_pending_embedding(query, std::future::ready(None))
            .await
    }

    /// [`execute_query`](Self::execute_query) for a query whose embedding is still being
    /// computed: the full-text search runs while `embedding` is pending, and the vector search
    /// starts once it yields.
    ///
    /// The answer is `execute_query`'s for `query` with its embedding set to `e` when
    /// `embedding` yields `Some(e)`, and for `query` as given when it yields `None`, archives
    /// included. Validation reads `query` as given, so an explicit
    /// [`SearchMode`](crate::types::search::SearchMode) needs its inputs on the query, and an
    /// explicit `SearchMode::Fts` ignores the pending embedding everywhere, archive scoring
    /// included (as it ignores the query's own embedding for fact search).
    ///
    /// # Errors
    ///
    /// As [`execute_query`](Self::execute_query).
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine::{MemoryEngine, MemoryQuery};
    ///
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = MemoryEngine::builder(4).build()?;
    /// // The embedder answers later; the full-text search does not wait for it.
    /// let embedding = async { Some(vec![1.0, 0.0, 0.0, 0.0]) };
    /// let response = engine
    ///     .execute_query_with_pending_embedding(&MemoryQuery::new().text("lock file"), embedding)
    ///     .await?;
    /// assert!(response.results.is_empty());
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn execute_query_with_pending_embedding(
        &self,
        query: &MemoryQuery,
        embedding: impl std::future::Future<Output = Option<Vec<f32>>> + Send,
    ) -> Result<QueryResponse> {
        self.query_pending(query, embedding, None::<fn(QueryResponse)>)
            .await
    }

    /// [`execute_query_with_pending_embedding`](Self::execute_query_with_pending_embedding),
    /// handing over the full-text answer first: `full_text` is called at most once, as soon as
    /// the full-text search and its fetch end, with the answer `embedding` yielding `None`
    /// would give, while the vector search keeps running.
    ///
    /// The answer returned is `execute_query_with_pending_embedding`'s. When `embedding`
    /// yields `None`, it is the one handed over, with no second fetch. `full_text` is never
    /// called for a query without text, with an embedding of its own or an explicit
    /// [`SearchMode::Vector`](crate::types::search::SearchMode::Vector), on a missing scope,
    /// or on a store error. The answer handed over is the live store's alone: the archive
    /// fallback (`MemoryQuery::include_archives`) applies to the answer returned, never to
    /// the one handed over. `full_text` runs inside the query's future: it must not block.
    ///
    /// # Errors
    ///
    /// As [`execute_query`](Self::execute_query).
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine::{MemoryEngine, MemoryQuery};
    ///
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = MemoryEngine::builder(4).build()?;
    /// let early = std::sync::Mutex::new(None);
    /// // The embedder never answers: the full-text answer is the answer.
    /// let response = engine
    ///     .execute_query_with_full_text_first(
    ///         &MemoryQuery::new().text("lock file"),
    ///         async { None },
    ///         |answer| *early.lock().unwrap() = Some(answer),
    ///     )
    ///     .await?;
    /// assert_eq!(early.lock().unwrap().as_ref().map(|a| a.results.len()), Some(response.results.len()));
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn execute_query_with_full_text_first(
        &self,
        query: &MemoryQuery,
        embedding: impl std::future::Future<Output = Option<Vec<f32>>> + Send,
        full_text: impl FnOnce(QueryResponse) + Send,
    ) -> Result<QueryResponse> {
        self.query_pending(query, embedding, Some(full_text)).await
    }

    async fn query_pending(
        &self,
        query: &MemoryQuery,
        embedding: impl std::future::Future<Output = Option<Vec<f32>>> + Send,
        full_text: Option<impl FnOnce(QueryResponse) + Send>,
    ) -> Result<QueryResponse> {
        // The archive fallback below needs the embedding that arrived: keep a copy when
        // `me-query` polls the future, which this method never does itself.
        #[cfg(feature = "archive")]
        let arrived = std::sync::OnceLock::new();
        #[cfg(feature = "archive")]
        let embedding = async {
            let embedding = embedding.await;
            if let Some(e) = &embedding {
                let _ = arrived.set(e.clone());
            }
            embedding
        };
        // #117: a provided-but-missing scope yields no results — and the archive fallback
        // below (itself unscoped) MUST be skipped, or it would leak cross-scope archived
        // facts. In the pre-carve engine this was guaranteed structurally (the scope-miss
        // early-return preceded `execute_search_path`, where the archive block lived); the
        // carve carries it explicitly via `QueryExecution::ScopeMissing`, which the `match`
        // below cannot fall through — matching the base's empty-results behaviour exactly.
        // `mut` is only exercised by the `#[cfg(feature = "archive")]` block —
        // a `backend-sqlite`-only (archive-off) build never mutates `response`.
        #[cfg_attr(not(feature = "archive"), allow(unused_mut))]
        let mut response = match me_query::execute_query(
            self.mem_ctx(),
            &self.scope_tree,
            query,
            embedding,
            full_text,
        )
        .await?
        {
            me_query::QueryExecution::ScopeMissing => {
                return Ok(QueryResponse {
                    results: vec![],
                    diagnostics: QueryDiagnostics::default(),
                });
            }
            me_query::QueryExecution::Executed { response, .. } => response,
        };

        // Archive fallback (opt-in, best-effort) — kept in the facade (not moved to
        // `me-query`, #816 / S4 sub-PR 2): `search_archives_fallback` reaches
        // `MemoryEngine`-only state (`self.db_path`/`self.cold`) that `MemoryCtx`
        // does not expose. Gated on the two conditions the original inline
        // `execute_search_path` enforced structurally: (a) the search path was taken
        // (text/embedding present) — re-guarded with `query.has_search()`; and (b) scope
        // resolution did not scope-miss (#117) — guaranteed above by only reaching this
        // point on the `Executed` arm.
        #[cfg(feature = "archive")]
        let resolved = arrived.get().map(|e| query.clone().embedding(e.clone()));
        #[cfg(feature = "archive")]
        let query = resolved.as_ref().unwrap_or(query);
        #[cfg(feature = "archive")]
        if query.has_search() && query.include_archives {
            let limit = query.effective_limit();
            match self.search_archives_fallback(query, limit).await {
                Ok(Some(archive_results)) => {
                    response.diagnostics.archive_paks_scanned = archive_results.paks_scanned;
                    response.diagnostics.archive_paks_unscored = archive_results.paks_unscored;
                    response.diagnostics.archive_search_ms = archive_results.search_ms;
                    response.results.extend(archive_results.results);
                    response.results.sort_by(|a, b| {
                        b.score
                            .partial_cmp(&a.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    response.results.truncate(limit);
                }
                Ok(None) => {}
                Err(e) => {
                    // Archive search is best-effort; silently skip on error.
                    tracing::warn!("archive search fallback failed: {e}");
                }
            }
        }

        Ok(response)
    }
}
