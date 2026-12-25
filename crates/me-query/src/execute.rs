//! Query execution: `MemoryEngine::{query, execute_query}`'s bodies, extracted as free
//! functions over [`MemoryCtx`] (Wave 2 #816 / S4, sub-PR 2).
//!
//! Moved from the facade's `engine/query.rs` verbatim except for one split: the
//! `#[cfg(feature = "archive")]` archive-fallback augmentation in the original
//! `execute_search_path` reached `MemoryEngine`-only state (`self.db_path`/`self.cold`,
//! via `search_archives_fallback`) that `MemoryCtx` does not expose and that `me-query`
//! has no dependency to reach (archive stays a facade concern). `execute_search_path`
//! here ends where the original's archive block began; the facade's `execute_query`
//! delegate applies that block as a post-step over the [`QueryResponse`] carried by
//! [`QueryExecution::Executed`].
//!
//! The original enforced **two** guards on that block by its *position* inside
//! `execute_search_path`: it ran only when (a) the query carried a search term
//! (`has_search()`), and (b) scope resolution had **not** early-returned on a
//! provided-but-missing scope (#117 — a missing scope yields no results, never an
//! unscoped search). The carve re-expresses (a) as an explicit
//! `query.has_search() && query.include_archives` check in the facade, and (b) via
//! [`QueryExecution`]: a scope-miss returns [`QueryExecution::ScopeMissing`], on which
//! the facade returns empty and skips the fallback. Without (b) the archive search —
//! which is itself unscoped (it never filters on `query.scope`) — would leak
//! cross-scope archived facts on a scope-miss, silently breaking the #117 contract.
//!
//! The reranker/result helper functions (`validate_reranker_output`,
//! `fact_to_search_result`) lived in
//! the facade's `engine/mod.rs` rather than `engine/query.rs`, but are consumed
//! exclusively by the query bodies above (verified: no other call site in the
//! workspace) — they move here too.

use std::future::Future;
use std::sync::Arc;

use parking_lot::RwLock;

use me_index::ScopeTree;
use me_storage::{FactFilter, MemoryCtx, spawn_join_err};
use me_traits::Reranker;
use me_types::error::{ConflictError, MemoryError, RerankerError, Result};
use me_types::types::Fact;
use me_types::types::ScopeQuery;
use me_types::types::search::{
    MatchType, MemoryQuery, QueryDiagnostics, QueryResponse, SearchMode, SearchQuery, SearchResult,
};

use crate::hybrid::{
    Channels, ValidTime, channel_bounds, fuse_and_fetch, port_hybrid_search, search_channels_then,
};

/// Resolve a query's optional scope into concrete scope IDs.
///
/// Returns:
/// - `Some(scope_ids)` — scope resolved (or absent, giving `scope_ids == None`
///   for an unscoped search).
/// - `None` — a scope query was provided but the path does not exist. Callers
///   MUST surface this as empty results rather than falling through to an
///   unscoped search.
#[allow(
    clippy::option_option,
    reason = "the two `None`s are distinct: outer None = a scope was requested but \
              does not exist (caller returns no results); inner None = no scope was \
              requested (unscoped search). Collapsing them would lose that distinction."
)]
fn resolve_query_scope_ids(
    scope_tree: &RwLock<ScopeTree>,
    scope: Option<&ScopeQuery>,
) -> Option<Option<Vec<i64>>> {
    // Resolve scope IDs from cache (short-lived read lock). `None` scope → unscoped
    // (`Some(None)`); a requested-but-missing scope → outer `None` (no results); a hit
    // carries its resolved ids (`Some(Some(ids))`).
    scope.map_or(Some(None), |sq| {
        scope_tree.read().resolve_query(sq).map(Some)
    })
}

/// Validate reranker output indices and scores.
///
/// Checks four invariants:
/// 1. Output length does not exceed input length
/// 2. Every index is within `0..num_candidates`
/// 3. No duplicate indices
/// 4. All scores are finite (not NaN or Inf)
fn validate_reranker_output(num_candidates: usize, output: &[(usize, f64)]) -> Result<()> {
    use std::collections::HashSet;

    if output.len() > num_candidates {
        return Err(RerankerError::OutputTooLong {
            output_len: output.len(),
            input_len: num_candidates,
        }
        .into());
    }

    let mut seen = HashSet::with_capacity(output.len());

    for &(idx, score) in output {
        if idx >= num_candidates {
            return Err(RerankerError::OutOfBoundsIndex {
                index: idx,
                num_candidates,
            }
            .into());
        }
        if !seen.insert(idx) {
            return Err(RerankerError::DuplicateIndex { index: idx }.into());
        }
        if !score.is_finite() {
            return Err(RerankerError::NonFiniteScore { score, index: idx }.into());
        }
    }

    Ok(())
}

/// Wrap a `Fact` into a `SearchResult` with `MatchType::ImportanceRank`.
const fn fact_to_search_result(fact: Fact) -> SearchResult {
    SearchResult {
        score: fact.importance_score,
        match_type: MatchType::ImportanceRank,
        fts: None,
        vector: None,
        fact,
    }
}

/// Query facts using hybrid search (FTS5 + vector + RRF).
///
/// # Errors
///
/// Returns `MemoryError::Storage` on query failure.
/// Returns `MemoryError::Reranker` if a configured [`Reranker`] fails or returns an
/// invalid permutation.
///
/// # Panics
///
/// Panics if internal candidate de-duplication yields an inconsistent
/// index — an invariant that should never be violated in practice.
pub async fn query(
    ctx: MemoryCtx<'_>,
    scope_tree: &RwLock<ScopeTree>,
    reranker: Option<&Arc<dyn Reranker>>,
    query: &SearchQuery,
) -> Result<Vec<SearchResult>> {
    ctx.ensure_open()?;
    // Resolve scope. A provided-but-missing scope yields no results rather than
    // an unscoped search (#117).
    let Some(scope_ids) = resolve_query_scope_ids(scope_tree, query.scope.as_ref()) else {
        return Ok(vec![]); // scope doesn't exist → no results
    };

    // Hybrid search runs entirely below the seam (lexical + vector channels +
    // RRF fusion); the backend owns the HNSW-vs-brute dispatch (Stage C).
    let (mut results, _diagnostics) =
        port_hybrid_search(&**ctx.storage, query, scope_ids.as_deref()).await?;

    // Apply reranker if present and query has text (cross-encoder needs query text).
    // Offloaded to the blocking pool — reranking may be slow inference / a blocking
    // HTTP round-trip, and must not park the async executor (also makes a
    // `reqwest::blocking` reranker nested-runtime-safe).
    if let (Some(reranker), Some(text)) = (reranker, query.text.as_ref()) {
        let reranker = Arc::clone(reranker);
        let text = text.clone();
        let (ranked, returned) = tokio::task::spawn_blocking(move || {
            let ranked = reranker.rerank(&text, &results);
            (ranked, results)
        })
        .await
        .map_err(spawn_join_err)?;
        let ranked = ranked?;
        results = returned;
        validate_reranker_output(results.len(), &ranked)?;
        // Reconstruct results from indices — move, don't clone (#144).
        // Safe: validate_reranker_output guarantees unique indices.
        let mut candidates: Vec<_> = results.into_iter().map(Some).collect();
        results = ranked
            .into_iter()
            .map(|(idx, score)| {
                let mut r = candidates[idx].take().expect("index validated as unique");
                r.score = score;
                r
            })
            .collect();
    }

    // Always truncate to limit — rerank_depth may have over-fetched from hybrid_search.
    results.truncate(query.limit);

    Ok(results)
}

/// Outcome of [`execute_query`], distinguishing a #117 scope-miss from an executed query.
///
/// A *provided-but-missing* scope must yield no results — and, critically, callers must
/// **not** fall back to any *unscoped* augmentation (e.g. the facade's archive search),
/// which would leak cross-scope facts. In the pre-carve engine this was enforced
/// *structurally*: the scope-miss early-return preceded `execute_search_path`, inside which
/// the archive block lived, so a scope-miss made the archive path unreachable. Splitting the
/// query body (`me-query`) from the archive augmentation (facade) dissolved that structural
/// guard, so the outcome is now carried explicitly in a type the caller cannot ignore
/// (Wave 2 #816 / S4 — regression caught in sub-PR 2 review).
///
/// The [`ScopeMissing`](QueryExecution::ScopeMissing) variant deliberately carries **no**
/// [`QueryResponse`]: a caller physically cannot reach a response to augment on the
/// scope-miss path, which is what makes the #117 contract un-bypassable at the type level.
#[allow(
    clippy::large_enum_variant,
    reason = "one value per query, taken apart by its caller at once: a box would buy nothing"
)]
#[derive(Debug)]
pub enum QueryExecution {
    /// A scope was provided but does not exist (#117). No results; the caller returns an
    /// empty response and MUST skip any unscoped augmentation such as the archive fallback.
    ScopeMissing,
    /// The query executed (unscoped, or a scope that resolved).
    Executed {
        /// The live results, which the caller MAY augment (e.g. with archived facts).
        response: QueryResponse,
        /// What `query` admits, over the scope ids resolved for `response`: every fact the
        /// caller adds must pass it.
        visible: FactFilter,
    },
}

/// Execute a composed query using the [`MemoryQuery`] builder.
///
/// Routes to hybrid search (FTS + vector) when text/embedding is present,
/// or to store-level queries (importance, pinned, period) otherwise.
/// All code paths enforce the temporal safety invariant: future-dated facts
/// (`t_valid > now`) are excluded unless overridden by `valid_at` or `period`.
///
/// Returns a [`QueryExecution`]: [`Executed`](QueryExecution::Executed) with the response
/// on a normal run, or [`ScopeMissing`](QueryExecution::ScopeMissing) when a scope was
/// provided but does not exist (#117). Does not apply the archive-fallback augmentation
/// (`MemoryQuery::include_archives`) — that stays a facade-only post-step over the
/// [`Executed`](QueryExecution::Executed) response; see the module docs.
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
///
/// # A pending embedding
///
/// `embedding` is the query embedding still being computed: the lexical channel runs while it
/// is pending, and the vector channel starts once it yields. `Some(e)` answers as `query` with
/// its embedding set to `e`; `None` answers as `query` as given. A query with neither text nor
/// an embedding of its own waits for it first (`None`: the store path). Validation reads the
/// query as given, so an explicit [`SearchMode`] needs its inputs on the query; an explicit
/// [`SearchMode::Fts`] never polls `embedding`.
///
/// # A full-text answer first
///
/// `full_text`, when given, is called at most once, as soon as the lexical channel and its
/// fetch end, with the answer `embedding` yielding `None` would give; the vector channel keeps
/// running meanwhile. It is never called for a query without text, with an embedding of its
/// own or an explicit [`SearchMode::Vector`], on a missing scope, or on a store error. When
/// `embedding` then yields `None`, the answer returned is the one handed over, with no second
/// fetch. It runs inside the query's future: it must not block.
pub async fn execute_query<F, H>(
    ctx: MemoryCtx<'_>,
    scope_tree: &RwLock<ScopeTree>,
    query: &MemoryQuery,
    embedding: F,
    full_text: Option<H>,
) -> Result<QueryExecution>
where
    F: Future<Output = Option<Vec<f32>>> + Send,
    H: FnOnce(QueryResponse) + Send,
{
    ctx.ensure_open()?;
    // --- Validation ---
    validate_memory_query(query)?;

    // --- Resolve scope ---
    // A provided-but-missing scope yields no results rather than an unscoped search
    // (#117), AND — because the caller's archive fallback is itself unscoped — that
    // fallback must be suppressed too. Signalled via `QueryExecution::ScopeMissing`.
    let Some(scope_ids) = resolve_query_scope_ids(scope_tree, query.scope.as_ref()) else {
        return Ok(QueryExecution::ScopeMissing);
    };

    let valid_time = valid_time(query);

    let limit = query.effective_limit();

    let response = if query.has_search() {
        let bounds = Bounds {
            scope_ids: scope_ids.as_deref(),
            valid_time,
            limit,
        };
        execute_search_path(ctx, query, bounds, embedding, full_text).await?
    } else if let Some(embedding) = embedding.await {
        let query = query.clone().embedding(embedding);
        let none = std::future::ready(None);
        let bounds = Bounds {
            scope_ids: scope_ids.as_deref(),
            valid_time,
            limit,
        };
        execute_search_path(ctx, &query, bounds, none, full_text).await?
    } else {
        execute_store_path(ctx, query, scope_ids.as_deref(), valid_time, limit).await?
    };
    Ok(QueryExecution::Executed {
        response,
        visible: visible_filter(query, scope_ids, valid_time),
    })
}

/// Everything `query` admits but its minimum importance, which [`FactFilter`] does not carry.
/// `ValidTime::Now` reads the clock here.
fn visible_filter(
    query: &MemoryQuery,
    scope_ids: Option<Vec<i64>>,
    valid_time: ValidTime,
) -> FactFilter {
    FactFilter {
        fact_type: query.fact_type,
        scope_ids,
        pinned: query.pinned_only.then_some(true),
        temporal: valid_time.temporal(),
        metadata: query.metadata.clone(),
        ..FactFilter::default()
    }
}

/// The valid time `query` selects (validation already ran): its period, else its `valid_at`,
/// else the instant each read is built, which hides future-dated facts.
const fn valid_time(query: &MemoryQuery) -> ValidTime {
    match (query.period_start, query.period_end, query.valid_at) {
        (Some(start), Some(end), _) => ValidTime::InPeriod { start, end },
        (_, _, Some(at)) => ValidTime::At(at),
        _ => ValidTime::Now,
    }
}

/// Validate a `MemoryQuery` for conflicting or incomplete options.
fn validate_memory_query(query: &MemoryQuery) -> Result<()> {
    // Period: both start and end must be set, or neither
    if query.period_start.is_some() != query.period_end.is_some() {
        return Err(MemoryError::Conflict(ConflictError::QueryValidation(
            "period_start and period_end must both be set or both unset".into(),
        )));
    }

    if let (Some(start), Some(end)) = (query.period_start, query.period_end)
        && start >= end
    {
        return Err(MemoryError::Conflict(ConflictError::QueryValidation(
            "period_start must be before period_end".into(),
        )));
    }

    // valid_at and period are mutually exclusive
    if query.valid_at.is_some() && query.has_period() {
        return Err(MemoryError::Conflict(ConflictError::QueryValidation(
            "valid_at and period are mutually exclusive".into(),
        )));
    }

    // Search mode compatibility (D7)
    if let Some(ref mode) = query.search_mode {
        match mode {
            SearchMode::Fts if query.text.is_none() => {
                return Err(MemoryError::Conflict(ConflictError::QueryValidation(
                    "SearchMode::Fts requires text to be set".into(),
                )));
            }
            SearchMode::Vector if query.embedding.is_none() => {
                return Err(MemoryError::Conflict(ConflictError::QueryValidation(
                    "SearchMode::Vector requires embedding to be set".into(),
                )));
            }
            SearchMode::Hybrid if query.text.is_none() || query.embedding.is_none() => {
                return Err(MemoryError::Conflict(ConflictError::QueryValidation(
                    "SearchMode::Hybrid requires both text and embedding".into(),
                )));
            }
            _ => {}
        }
    }

    Ok(())
}

/// The search mode: the explicit one, else inferred from the inputs present (D7).
fn infer_search_mode(explicit: Option<SearchMode>, text: bool, embedding: bool) -> SearchMode {
    if let Some(mode) = explicit {
        return mode;
    }
    match (text, embedding) {
        (true, true) => SearchMode::Hybrid,
        (true, false) => SearchMode::Fts,
        (false, true) => SearchMode::Vector,
        // Invariant: callers gate on `has_search()`, so this arm is
        // unreachable in correct usage. Assert it in debug/test builds to
        // catch invariant violations, but fall back to the natural
        // empty-query default in release rather than panicking (#119).
        (false, false) => {
            debug_assert!(false, "infer_search_mode called without has_search()");
            SearchMode::Fts
        }
    }
}

/// What a search answers within: the resolved scopes, the temporal cutoff and the limit.
#[derive(Clone, Copy)]
struct Bounds<'a> {
    scope_ids: Option<&'a [i64]>,
    valid_time: ValidTime,
    limit: usize,
}

/// Search path: the hybrid search's channels and fusion, then post-filter.
///
/// When a post-filter is active, widen the returned candidate pool. Hybrid
/// search's internal overfetch serves its own temporal filter. The vector channel takes
/// the embedding `embedding` yields, else the query's own (see [`execute_query`]), and
/// `full_text` gets the full-text answer first under the same function's rule.
///
/// Ends where the facade's original archive-fallback block began — see the module
/// docs.
async fn execute_search_path<F, H>(
    ctx: MemoryCtx<'_>,
    query: &MemoryQuery,
    bounds: Bounds<'_>,
    embedding: F,
    full_text: Option<H>,
) -> Result<QueryResponse>
where
    F: Future<Output = Option<Vec<f32>>> + Send,
    H: FnOnce(QueryResponse) + Send,
{
    let explicit = query.search_mode;
    let Bounds {
        scope_ids,
        valid_time,
        limit,
    } = bounds;

    // The mode is known once the embedding is: provisional until then.
    let mut search_query = SearchQuery::new(SearchMode::Fts, limit);
    // Widen the pool for what is filtered after the channels' top-k: the hydration filter's
    // period (the channels stay on `t_expired IS NULL`) and the post-filters below.
    if query.has_period() || query.min_importance_score.is_some() || query.pinned_only {
        search_query.rerank_depth = Some(limit.saturating_mul(3));
    }
    search_query.text = query.text.clone();
    search_query.fact_type = query.fact_type;
    search_query.scope = query.scope.clone();
    search_query.metadata = query.metadata.clone();

    // Each channel runs unless an explicit mode leaves it out; an explicit full-text mode
    // never polls the pending embedding.
    let text = (explicit != Some(SearchMode::Vector))
        .then_some(query.text.as_deref())
        .flatten();
    let own = query.embedding.clone();
    // The answer a missing embedding gives is a full-text one only without an embedding of
    // the query's own.
    let full_text = full_text.filter(|_| own.is_none());
    let embedding = async move {
        if explicit == Some(SearchMode::Fts) {
            None
        } else {
            embedding.await.or(own)
        }
    };
    let (filter, overfetch) = channel_bounds(&search_query, scope_ids);
    let storage = &**ctx.storage;
    let mut text_query = search_query.clone();
    text_query.mode = infer_search_mode(explicit, true, false);
    let text_filter = filter.clone();
    let handover = move |fts, lexical_ms| async move {
        let Some(full_text) = full_text else {
            return Ok(None);
        };
        let channels = Channels {
            fts,
            vector: vec![],
            embedded: false,
            lexical_ms,
            vector_ms: None,
            filter: text_filter,
        };
        let (results, diagnostics) =
            fuse_and_fetch(storage, &text_query, channels, valid_time).await?;
        let answer = post_filter(ctx, query, scope_ids, limit, results, diagnostics).await?;
        full_text(answer.clone());
        Ok(Some(answer))
    };
    let (channels, handed) =
        search_channels_then(storage, text, embedding, &filter, overfetch, handover).await?;
    if let Some(answer) = handed.filter(|_| !channels.embedded) {
        return Ok(answer);
    }
    search_query.mode = infer_search_mode(explicit, query.text.is_some(), channels.embedded);
    let (results, diagnostics) =
        fuse_and_fetch(storage, &search_query, channels, valid_time).await?;
    post_filter(ctx, query, scope_ids, limit, results, diagnostics).await
}

/// The search path's post-filters, limit and expired-facts probe, one function for the
/// full-text answer handed over first and for the final one, so the two cannot drift.
async fn post_filter(
    ctx: MemoryCtx<'_>,
    query: &MemoryQuery,
    scope_ids: Option<&[i64]>,
    limit: usize,
    mut results: Vec<SearchResult>,
    mut diagnostics: QueryDiagnostics,
) -> Result<QueryResponse> {
    // Post-filter by importance score
    if let Some(min_score) = query.min_importance_score {
        results.retain(|r| r.fact.importance_score >= min_score);
    }

    // Post-filter by pinned
    if query.pinned_only {
        results.retain(|r| r.fact.is_pinned);
    }

    results.truncate(limit);
    diagnostics.results_returned = results.len();

    // Expired-facts probe (opt-in, FTS-only). Vector-only queries leave
    // `expired_matches` as None (documented limitation).
    if query.include_expired_probe
        && let Some(text) = &query.text
    {
        let expired_count = ctx
            .storage
            .lexical_count_expired(text, query.fact_type.as_ref(), scope_ids)
            .await?;
        diagnostics.expired_matches = Some(expired_count);
    }

    Ok(QueryResponse {
        results,
        diagnostics,
    })
}

/// Store path: no text/vector search, use the storage port directly.
///
/// One importance-ordered listing under a `FactFilter` the backend compiles: scope, type,
/// pinned and valid time all apply before the limit (ADR-0021 §5).
async fn execute_store_path(
    ctx: MemoryCtx<'_>,
    query: &MemoryQuery,
    scope_ids: Option<&[i64]>,
    valid_time: ValidTime,
    limit: usize,
) -> Result<QueryResponse> {
    // One backend read applies every predicate, valid time included, before the limit.
    let filter = visible_filter(query, scope_ids.map(<[i64]>::to_vec), valid_time);
    let facts = ctx
        .storage
        .list_filtered_facts_by_importance(&filter, query.min_importance_score, limit)
        .await?;
    let candidates_before_filter = facts.len();

    let results: Vec<SearchResult> = facts.into_iter().map(fact_to_search_result).collect();
    let diagnostics = QueryDiagnostics {
        candidates_before_filter,
        results_returned: results.len(),
        // Store path has no FTS/vector search — no expired probe possible.
        ..QueryDiagnostics::default()
    };
    Ok(QueryResponse {
        results,
        diagnostics,
    })
}
