//! Hybrid search: FTS5 (BM25) + vector (cosine) + Reciprocal Rank Fusion.
//!
//! Extracted from the facade's `search/hybrid.rs` in Wave 2 #816 / S4, sub-PR 2.
//! The sync `&Connection` twin (`hybrid_search`/`collect_candidates`, #631 Stage-C
//! scaffolding kept only as the sync↔port parity oracle) is deleted with this move
//! rather than carried over: the engine has driven [`port_hybrid_search`] exclusively
//! since the #631 cutover (`engine/query.rs`'s `query`/`execute_query`), so the sync
//! oracle and its `port_hybrid_search_parity_with_sync` fusion test served no further
//! purpose. `rank_candidates` (the sync twin's own FTS/vector ranking helper) is
//! deleted for the same reason — `port_hybrid_search` ranks its `(id, score)` pairs
//! inline and never called it.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use me_types::math::cosine_similarity;
use me_types::types::Timestamp;

use me_storage::{FactFilter, SearchIndex, StorageBackend, TemporalFilter};
use me_types::error::Result;
use me_types::types::Fact;
use me_types::types::search::{
    ChannelScore, MatchType, QueryDiagnostics, RRF_K, SearchMode, SearchQuery, SearchResult,
};

/// Reciprocal Rank Fusion merge of two ranked result lists.
///
/// Each item's RRF score = sum of `1 / (k + rank + 1)` across all lists
/// where it appears (rank is 0-based). Returns merged results sorted
/// descending by RRF score.
#[must_use]
pub fn rrf_merge(fts: &[(i64, f64)], vec: &[(i64, f32)], k: u32) -> Vec<(i64, f64)> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    for (rank, &(id, _)) in fts.iter().enumerate() {
        let rank_u32 = u32::try_from(rank).unwrap_or(u32::MAX);
        *scores.entry(id).or_default() +=
            1.0 / f64::from(k.saturating_add(rank_u32).saturating_add(1));
    }
    for (rank, &(id, _)) in vec.iter().enumerate() {
        let rank_u32 = u32::try_from(rank).unwrap_or(u32::MAX);
        *scores.entry(id).or_default() +=
            1.0 / f64::from(k.saturating_add(rank_u32).saturating_add(1));
    }
    let mut merged: Vec<_> = scores.into_iter().collect();
    // Equal scores order by fact id: `HashMap` iteration order is random, and a result list must be
    // reproducible from its log.
    merged.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    merged
}

/// Each id's 1-based rank and raw score in one channel's own list, in list order. An id that
/// repeats keeps its first, best position.
fn channel_scores(list: &[(i64, f64)]) -> HashMap<i64, ChannelScore> {
    let mut scores = HashMap::with_capacity(list.len());
    for (position, &(id, score)) in list.iter().enumerate() {
        scores.entry(id).or_insert(ChannelScore {
            rank: position + 1,
            score,
        });
    }
    scores
}

/// Pure fusion stage of [`port_hybrid_search`]: re-order `ranked` to its rank order, keep the
/// candidates hydration admitted (scope, expiry and valid time), assign `match_type`,
/// truncate to the effective limit, and build the diagnostics. The only inputs
/// are the ranked `(id, score)` list, the per-source id sets, the candidate
/// counts, and the materialized facts — no I/O.
fn assemble_results(
    query: &SearchQuery,
    ranked: Vec<(i64, f64)>,
    fts: &HashMap<i64, ChannelScore>,
    vector: &HashMap<i64, ChannelScore>,
    fts_candidate_count: usize,
    vec_candidate_count: usize,
    mut facts_by_id: HashMap<i64, Fact>,
) -> (Vec<SearchResult>, QueryDiagnostics) {
    // Clamped to at least `limit` so rerank_depth can only widen, never shrink.
    let effective_limit = query.rerank_depth.unwrap_or(query.limit).max(query.limit);
    let ranked_count = ranked.len();
    let mut results = Vec::new();
    for (id, score) in ranked {
        if results.len() >= effective_limit {
            break;
        }
        let Some(fact) = facts_by_id.remove(&id) else {
            tracing::debug!(
                fact = id,
                "candidate not admitted at hydration (scope, expiry or valid time); skipped"
            );
            continue;
        };

        let (fts, vector) = (fts.get(&id).copied(), vector.get(&id).copied());
        let match_type = match (fts.is_some(), vector.is_some()) {
            (true, true) => MatchType::Both,
            (true, false) => MatchType::Fts,
            _ => MatchType::Vector,
        };

        results.push(SearchResult {
            fact,
            score,
            match_type,
            fts,
            vector,
        });
    }

    let diagnostics = QueryDiagnostics {
        candidates_before_filter: ranked_count,
        results_returned: results.len(),
        fts_candidates: fts_candidate_count,
        vector_candidates: vec_candidate_count,
        ..QueryDiagnostics::default()
    };

    (results, diagnostics)
}

/// The two channels' candidate lists of one search, before fusion.
pub(crate) struct Channels {
    pub(crate) fts: Vec<(i64, f64)>,
    pub(crate) vector: Vec<(i64, f64)>,
    /// What the vector channel searched with; `None` when it had no embedding.
    pub(crate) embedding: Option<Vec<f32>>,
    /// How many facts each channel ranked at most.
    pub(crate) depth: usize,
    /// Milliseconds the lexical channel's own call took; `None` when it did not run.
    pub(crate) lexical_ms: Option<u64>,
    /// Milliseconds the vector channel's own call took after the embedding arrived,
    /// never the wait for it; `None` when it did not run.
    pub(crate) vector_ms: Option<u64>,
    /// The whole filter both channels ran under; hydration reads their candidates under it again,
    /// with the search's valid time read anew.
    pub(crate) filter: FactFilter,
}

/// Whole milliseconds elapsed since `started`, saturating at `u64::MAX`.
fn millis_since(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The valid time a search admits, in its channels and at hydration; the backend compiles it with
/// the rest of the visibility filter (ADR-0021 §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValidTime {
    /// Valid at the instant the read is built: the default, so future-dated facts stay hidden.
    Now,
    /// Valid at an explicit instant (`valid_at`).
    At(Timestamp),
    /// Valid at some instant of the half-open period `[start, end)`.
    InPeriod { start: Timestamp, end: Timestamp },
}

impl ValidTime {
    /// The temporal filter of a read built now; `Now` reads the clock here.
    pub(crate) fn temporal(self) -> TemporalFilter {
        match self {
            Self::Now => TemporalFilter::AsOf(Timestamp::now()),
            Self::At(t) => TemporalFilter::AsOf(t),
            Self::InPeriod { start, end } => TemporalFilter::InPeriod { start, end },
        }
    }
}

/// How many admitted facts each channel ranks: more than the limit, for the fusion to choose from.
pub(crate) fn channel_depth(query: &SearchQuery) -> usize {
    query
        .rerank_depth
        .unwrap_or(query.limit)
        .max(query.limit)
        .saturating_mul(3)
}

/// Run the lexical channel over `text` and, at once, the vector channel over the embedding
/// `embedding` yields; a channel with no input answers no candidate.
pub(crate) async fn search_channels<F>(
    index: &dyn SearchIndex,
    text: Option<&str>,
    embedding: F,
    filter: &FactFilter,
    k: usize,
) -> Result<Channels>
where
    F: Future<Output = Option<Vec<f32>>> + Send,
{
    let (channels, ()) = search_channels_then(index, text, embedding, filter, k, |_, _| {
        std::future::ready(Ok(()))
    })
    .await?;
    Ok(channels)
}

/// [`search_channels`], running `then` over the lexical candidates and their time as soon as the
/// lexical channel ends, while the vector channel keeps running: fusion waits for both, and
/// `then`'s output comes back beside the channels. `then` runs only when the lexical channel
/// did, and an error from it fails the search.
pub(crate) async fn search_channels_then<F, H, HF, T>(
    index: &dyn SearchIndex,
    text: Option<&str>,
    embedding: F,
    filter: &FactFilter,
    k: usize,
    then: H,
) -> Result<(Channels, T)>
where
    F: Future<Output = Option<Vec<f32>>> + Send,
    H: FnOnce(Vec<(i64, f64)>, Option<u64>) -> HF + Send,
    HF: Future<Output = Result<T>> + Send,
    T: Default + Send,
{
    // The channels are independent reads: neither waits for the other, and the lexical one
    // never waits for the embedding. Each channel's clock covers only its own call — the
    // vector clock starts after the embedding await returned `Some`.
    let lexical = async {
        match text {
            Some(text) => {
                let started = std::time::Instant::now();
                let fts = index.lexical_search(text, filter, k).await?;
                let lexical_ms = Some(millis_since(started));
                let handed = then(fts.clone(), lexical_ms).await?;
                Ok((fts, lexical_ms, handed))
            }
            None => Result::Ok((vec![], None, T::default())),
        }
    };
    let vector = async {
        match embedding.await {
            Some(embedding) => {
                let started = std::time::Instant::now();
                let vector = index.vector_search(&embedding, filter, k).await?;
                Ok((vector, Some(millis_since(started)), Some(embedding)))
            }
            None => Result::Ok((vec![], None, None)),
        }
    };
    let ((fts, lexical_ms, handed), (vector, vector_ms, embedding)) =
        tokio::try_join!(lexical, vector)?;
    let channels = Channels {
        fts,
        vector,
        embedding,
        depth: k,
        lexical_ms,
        vector_ms,
        filter: filter.clone(),
    };
    Ok((channels, handed))
}

/// Put into the vector list every full-text match whose row holds a vector and that the list does not
/// hold, with its cosine, in the list's order and cut to its depth (#1392). One whose vector landed after
/// the vector channel ran takes the place the channel would have given it; one the channel ranked out
/// is cut again. The channel's score is the same cosine.
fn place_landed(
    fts: &[(i64, f64)],
    vector: &mut Vec<(i64, f64)>,
    depth: usize,
    embedding: &[f32],
    facts: &HashMap<i64, Fact>,
) {
    // A fact dropped since, as a forgotten one, takes no place from another.
    vector.retain(|(id, _)| facts.contains_key(id));
    let listed: HashSet<i64> = vector.iter().map(|&(id, _)| id).collect();
    vector.extend(fts.iter().filter_map(|(id, _)| {
        let stored = &facts.get(id)?.embedding;
        (stored.len() == embedding.len() && !listed.contains(id))
            .then(|| (*id, f64::from(cosine_similarity(embedding, stored))))
    }));
    vector.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    vector.truncate(depth);
}

/// Fuse `channels` by `query.mode` (the caller's resolved mode), fetch the ranked facts under
/// the channels' filter, and assemble the results. `ValidTime::Now` is read again on the line
/// before that read, after any embedding wait.
///
/// The best full-text match ranks first while it has no vector (#1240): it cannot be in the vector
/// list, and that is missing evidence, not a poor match. One that has its vector stays where fusion
/// ranks it, also when the vector landed after the vector channel ran ([`place_landed`]).
pub(crate) async fn fuse_and_fetch(
    storage: &dyn StorageBackend,
    query: &SearchQuery,
    channels: Channels,
    valid_time: ValidTime,
) -> Result<(Vec<SearchResult>, QueryDiagnostics)> {
    let Channels {
        fts,
        mut vector,
        embedding,
        depth,
        lexical_ms,
        vector_ms,
        filter,
    } = channels;
    let (fts_candidate_count, vec_candidate_count) = (fts.len(), vector.len());
    let best_text_match = fts.first().map(|&(id, _)| id);

    let ids: HashSet<i64> = fts.iter().chain(&vector).map(|&(id, _)| id).collect();
    let hydration = FactFilter {
        temporal: valid_time.temporal(),
        ..filter
    };
    let facts_by_id = storage
        .get_facts(&ids.into_iter().collect::<Vec<_>>(), &hydration)
        .await?;
    if let (SearchMode::Hybrid, Some(embedding)) = (query.mode, &embedding) {
        place_landed(&fts, &mut vector, depth, embedding, &facts_by_id);
    }
    let fts_scores = channel_scores(&fts);
    let vec_scores = channel_scores(&vector);

    let mut ranked: Vec<(i64, f64)> = match query.mode {
        SearchMode::Fts => fts,
        SearchMode::Vector => vector,
        SearchMode::Hybrid => {
            // `rrf_merge` fuses by rank position and ignores the vector score
            // value, so the placeholder f32 is irrelevant — the vec rank order
            // (the only thing that matters) is preserved.
            let vec_pairs: Vec<(i64, f32)> = vector.iter().map(|&(id, _)| (id, 0.0)).collect();
            rrf_merge(&fts, &vec_pairs, RRF_K)
        }
    };
    // A search with one channel already has its best match first, with that channel's own score.
    if let Some(best) = best_text_match
        && facts_by_id
            .get(&best)
            .is_some_and(|fact| fact.embedding.is_empty())
        && let Some(place @ 1..) = ranked.iter().position(|&(id, _)| id == best)
    {
        // First in both lists: above the most any other fact can score, 1/(k+1) + 1/(k+2).
        ranked[place].1 = 2.0 / f64::from(RRF_K + 1);
        ranked[..=place].rotate_right(1);
    }
    let (results, mut diagnostics) = assemble_results(
        query,
        ranked,
        &fts_scores,
        &vec_scores,
        fts_candidate_count,
        vec_candidate_count,
        facts_by_id,
    );
    diagnostics.lexical_ms = lexical_ms;
    diagnostics.vector_ms = vector_ms;
    Ok((results, diagnostics))
}

/// Port-driven hybrid search: the engine's live retrieval path.
///
/// The lexical and vector channels, then RRF fusion by the pure `assemble_results`, all
/// through `&dyn StorageBackend`. Called by `execute.rs`'s `query` and `execute_query`.
///
/// # Consistency
///
/// Each channel ranks only facts the query admits (scope set, fact type, metadata, not expired,
/// valid at `query.valid_at`, else at the instant the channels start): refused facts, however many
/// outrank the others, take no place. Their facts come from one later hydration read, after any
/// embedding wait, under the same filter, compiled by the backend. That read is the visibility
/// consistency point: a fact moved out of the scope set, forgotten, expired or erased after a
/// channel saw it, or whose valid time ended meanwhile, is dropped. A later candidate takes its
/// slot when the channels ranked one; otherwise a raced search returns fewer than its limit. A fact
/// that starts to be valid during the wait is not a candidate. A write committed after the
/// hydration read is ordered after this search.
///
/// # Errors
/// Propagates backend errors (`MemoryError::Storage`/`Database`,
/// `EmbeddingDimension` on a wrong-length query embedding).
pub async fn port_hybrid_search(
    storage: &dyn StorageBackend,
    query: &SearchQuery,
    scope_ids: Option<&[i64]>,
) -> Result<(Vec<SearchResult>, QueryDiagnostics)> {
    let valid_time = query.valid_at.map_or(ValidTime::Now, ValidTime::At);
    let filter = FactFilter {
        fact_type: query.fact_type,
        scope_ids: scope_ids.map(<[i64]>::to_vec),
        temporal: valid_time.temporal(),
        metadata: query.metadata.clone(),
        ..FactFilter::default()
    };
    let text = matches!(query.mode, SearchMode::Fts | SearchMode::Hybrid)
        .then_some(query.text.as_deref())
        .flatten();
    let embedding = matches!(query.mode, SearchMode::Vector | SearchMode::Hybrid)
        .then(|| query.embedding.clone())
        .flatten();
    let channels = search_channels(
        storage,
        text,
        std::future::ready(embedding),
        &filter,
        channel_depth(query),
    )
    .await?;
    fuse_and_fetch(storage, query, channels, valid_time).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use me_types::types::{FactType, ScopeQuery};

    // --- rrf_merge pure function tests ---

    #[test]
    fn rrf_merge_known_scores() {
        let fts = vec![(1_i64, -1.5_f64), (2, -1.0)];
        let vec_results = vec![(2_i64, 0.9_f32), (3, 0.8)];

        let merged = rrf_merge(&fts, &vec_results, 60);

        // ID 1: FTS rank 0 → 1/(60+0+1) = 1/61
        // ID 2: FTS rank 1 → 1/(60+1+1) = 1/62, Vec rank 0 → 1/(60+0+1) = 1/61
        // ID 3: Vec rank 1 → 1/(60+1+1) = 1/62
        let scores: HashMap<i64, f64> = merged.into_iter().collect();
        let expected_2 = 1.0 / 62.0 + 1.0 / 61.0;
        let expected_1 = 1.0 / 61.0;
        let expected_3 = 1.0 / 62.0;

        assert!((scores[&2] - expected_2).abs() < 1e-10);
        assert!((scores[&1] - expected_1).abs() < 1e-10);
        assert!((scores[&3] - expected_3).abs() < 1e-10);
    }

    #[test]
    fn rrf_merge_descending_order() {
        let fts = vec![(1_i64, -2.0_f64), (2, -1.0)];
        let vec_results = vec![(2_i64, 0.9_f32), (3, 0.8)];

        let merged = rrf_merge(&fts, &vec_results, 60);
        // ID 2 should be first (appears in both lists)
        assert_eq!(merged[0].0, 2);
    }

    #[test]
    fn rrf_ties_break_by_fact_id() {
        // Ids 2r+1 (vector) and 2r+2 (FTS) share rank r, so thirty pairs tie exactly. An
        // iteration-order tie-break passes by luck with probability 2^-30.
        let fts: Vec<(i64, f64)> = (0..30_i64).map(|r| (2 * r + 2, -1.0)).collect();
        let vec_results: Vec<(i64, f32)> = (0..30_i64).map(|r| (2 * r + 1, 0.5)).collect();

        let ids: Vec<i64> = rrf_merge(&fts, &vec_results, 60)
            .into_iter()
            .map(|(id, _)| id)
            .collect();

        assert_eq!(ids, (1..=60).collect::<Vec<i64>>());
    }

    #[test]
    fn rrf_merge_empty_fts() {
        let fts: Vec<(i64, f64)> = vec![];
        let vec_results = vec![(1_i64, 0.9_f32), (2, 0.8)];

        let merged = rrf_merge(&fts, &vec_results, 60);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].0, 1);
    }

    #[test]
    fn rrf_merge_empty_vec() {
        let fts = vec![(1_i64, -2.0_f64), (2, -1.0)];
        let vec_results: Vec<(i64, f32)> = vec![];

        let merged = rrf_merge(&fts, &vec_results, 60);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].0, 1);
    }

    // --- rrf_merge edge cases (#478) ---

    #[test]
    fn rrf_merge_both_empty() {
        // Nothing in either list → empty fusion (no panic, no spurious entry).
        let fts: Vec<(i64, f64)> = vec![];
        let vec_results: Vec<(i64, f32)> = vec![];
        assert_eq!(rrf_merge(&fts, &vec_results, 60), vec![]);
    }

    #[test]
    fn rrf_merge_k_zero() {
        // k=0 is a valid smoothing constant: the denominator is `0 + rank + 1`,
        // so the rank-0 item scores `1/(0+0+1) = 1.0`. The proptest range starts
        // at 1, so this boundary is otherwise unexercised.
        let fts = vec![(1_i64, -1.0_f64)];
        let vec_results: Vec<(i64, f32)> = vec![];
        let merged = rrf_merge(&fts, &vec_results, 0);
        assert_eq!(merged.len(), 1);
        assert!((merged[0].1 - 1.0).abs() < 1e-10);
    }

    #[test]
    fn rrf_merge_duplicate_ids_within_one_list() {
        // Documents the accumulator behavior: a duplicate id inside ONE input
        // list is NOT deduplicated before scoring — `scores.entry(id)` is hit
        // once per occurrence, so the id's RRF score is the SUM of both ranks'
        // contributions (an unintended double-count, intentionally captured here
        // so a future dedup change is a visible, reviewed behavior break). The
        // HashMap still collapses the id to a single output row.
        let fts = vec![(1_i64, -1.0_f64), (1, -2.0)];
        let vec_results: Vec<(i64, f32)> = vec![];
        let merged = rrf_merge(&fts, &vec_results, 60);
        // Single output row (deduped by the HashMap)...
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].0, 1);
        // ...but its score is rank-0 + rank-1 contributions summed:
        // 1/(60+0+1) + 1/(60+1+1) = 1/61 + 1/62.
        let expected = 1.0 / 61.0 + 1.0 / 62.0;
        assert!((merged[0].1 - expected).abs() < 1e-10);
    }

    // --- SearchQuery builder tests (pure; moved with rrf_merge, not repointed) ---

    #[test]
    fn search_query_new_defaults_all_optionals_to_none() {
        let q = SearchQuery::new(SearchMode::Hybrid, 7);
        assert_eq!(q.mode, SearchMode::Hybrid);
        assert_eq!(q.limit, 7);
        assert!(q.text.is_none());
        assert!(q.embedding.is_none());
        assert!(q.rerank_depth.is_none());
        assert!(q.valid_at.is_none());
        assert!(q.fact_type.is_none());
        assert!(q.scope.is_none());
    }

    #[test]
    fn search_query_builder_chains_set_every_field() {
        let at = me_types::types::Timestamp::now();
        let q = SearchQuery::new(SearchMode::Fts, 3)
            .text("rust")
            .embedding(vec![1.0, 0.0, 0.0, 0.0])
            .mode(SearchMode::Hybrid)
            .limit(9)
            .rerank_depth(20)
            .valid_at(at)
            .fact_type(FactType::Semantic)
            .scope(ScopeQuery::Exact("user:alice".into()));

        assert_eq!(q.text.as_deref(), Some("rust"));
        assert_eq!(q.embedding, Some(vec![1.0, 0.0, 0.0, 0.0]));
        // `mode`/`limit` setters override the `new` arguments (last write wins).
        assert_eq!(q.mode, SearchMode::Hybrid);
        assert_eq!(q.limit, 9);
        assert_eq!(q.rerank_depth, Some(20));
        assert_eq!(q.valid_at, Some(at));
        assert_eq!(q.fact_type, Some(FactType::Semantic));
        assert_eq!(q.scope, Some(ScopeQuery::Exact("user:alice".into())));
    }

    // --- port_hybrid_search behavior tests (XR-4d) ---
    //
    // Against a real `SqliteBackend` built through `me_test_support::factory::SqliteFactory`,
    // which has no `search_config`: the vector channel is always the exact scan.

    use std::sync::Arc;

    use me_storage::StorageBackend;
    use me_test_support::factory::ConformanceBackend;
    use me_types::test_util::{new_fact, new_fact_with_type};
    use me_types::types::NewFact;
    use me_types::types::Timestamp;

    async fn seeded_storage() -> Arc<dyn StorageBackend> {
        me_test_support::factory::SqliteFactory.make().await
    }

    /// Like [`new_fact`], but lets a fixture carry explicit valid-time bounds.
    ///
    /// `new_fact`/`new_fact_with_type` hardcode `t_valid: None, t_invalid: None`, so
    /// the filter's valid time is never exercised by the
    /// other tests above (the `Timestamp::now()` cutoff never excludes a `None`-bounded
    /// fact). This override is the seam the bi-temporal tests need to drive a fact
    /// that is future-dated (`t_valid > cutoff`) or already invalidated
    /// (`t_invalid <= cutoff`).
    fn make_fact_temporal(
        content: &str,
        embedding: Vec<f32>,
        t_valid: Option<Timestamp>,
        t_invalid: Option<Timestamp>,
    ) -> NewFact {
        NewFact {
            t_valid,
            t_invalid,
            ..new_fact(content, embedding)
        }
    }

    #[tokio::test]
    async fn hybrid_search_integration() {
        let storage = seeded_storage().await;
        for (content, embedding) in [
            ("Rust systems programming", vec![1.0, 0.0, 0.0, 0.0]),
            ("Python machine learning", vec![0.0, 1.0, 0.0, 0.0]),
            ("Rust memory safety", vec![0.9, 0.1, 0.0, 0.0]),
            ("JavaScript web development", vec![0.0, 0.0, 1.0, 0.0]),
            ("Rust zero cost abstractions", vec![0.8, 0.2, 0.0, 0.0]),
        ] {
            storage
                .insert_fact(&new_fact(content, embedding))
                .await
                .unwrap();
        }

        let query = SearchQuery::new(SearchMode::Hybrid, 3)
            .text("Rust")
            .embedding(vec![1.0, 0.0, 0.0, 0.0]);

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        assert!(!results.is_empty());
        assert!(results.len() <= 3);
        // Results matching both FTS and vector should have MatchType::Both
        let has_both = results.iter().any(|r| r.match_type == MatchType::Both);
        assert!(has_both);
    }

    #[tokio::test]
    async fn a_result_carries_each_channels_rank_and_score() {
        let storage = seeded_storage().await;
        for (content, embedding) in [
            ("Rust systems programming", vec![1.0, 0.0, 0.0, 0.0]),
            ("Rust memory safety", vec![0.9, 0.1, 0.0, 0.0]),
            ("Python machine learning", vec![0.0, 1.0, 0.0, 0.0]),
            ("JavaScript web development", vec![0.0, 0.0, 1.0, 0.0]),
        ] {
            storage
                .insert_fact(&new_fact(content, embedding))
                .await
                .unwrap();
        }
        let query = SearchQuery::new(SearchMode::Hybrid, 10)
            .text("Rust")
            .embedding(vec![1.0, 0.0, 0.0, 0.0]);

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();

        // A channel's score is present exactly when that channel found the fact, and its rank is
        // the fact's 1-based position in that channel's own list.
        let ranks = |pick: fn(&SearchResult) -> Option<ChannelScore>| {
            let mut ranks: Vec<usize> = results
                .iter()
                .filter_map(|r| pick(r).map(|c| c.rank))
                .collect();
            ranks.sort_unstable();
            ranks
        };
        for r in &results {
            let in_fts = matches!(r.match_type, MatchType::Fts | MatchType::Both);
            let in_vec = matches!(r.match_type, MatchType::Vector | MatchType::Both);
            assert_eq!(r.fts.is_some(), in_fts, "{:?}", r.fact.content);
            assert_eq!(r.vector.is_some(), in_vec, "{:?}", r.fact.content);
        }
        let fts_ranks = ranks(|r| r.fts);
        let vec_ranks = ranks(|r| r.vector);
        assert_eq!(
            fts_ranks,
            (1..=2).collect::<Vec<usize>>(),
            "two facts match the text"
        );
        assert_eq!(vec_ranks[0], 1);
        // The best vector match is the fact whose vector equals the query's.
        let best = results
            .iter()
            .find(|r| r.vector.is_some_and(|c| c.rank == 1))
            .unwrap();
        assert_eq!(best.fact.content, "Rust systems programming");
    }

    // --- A best full-text match without a vector (#1240) ---

    /// Ten facts both channels find, and an exact match for `quokka`, the best full-text match,
    /// stored with `vector` or still waiting for one. Returns the store and the exact match's id.
    async fn exact_among_ten(vector: Option<Vec<f32>>) -> (Arc<dyn StorageBackend>, i64) {
        let storage = seeded_storage().await;
        for i in 0..10_u8 {
            let embedding = vec![1.0, 0.1 * f32::from(i + 1), 0.0, 0.0];
            storage
                .insert_fact(&new_fact(&format!("deploy note {i}"), embedding))
                .await
                .unwrap();
        }
        let waiting = vector.is_none();
        let fact = new_fact("quokka rollback", vector.unwrap_or_default());
        let id = if waiting {
            storage.insert_fact_deferred(&fact, Timestamp::now()).await
        } else {
            storage.insert_fact(&fact).await
        };
        (storage, id.unwrap())
    }

    fn exact_query(mode: SearchMode, limit: usize) -> SearchQuery {
        SearchQuery::new(mode, limit).text("quokka OR deploy")
    }

    #[tokio::test]
    async fn the_best_full_text_match_without_a_vector_ranks_first() {
        let (storage, exact) = exact_among_ten(None).await;
        let query = exact_query(SearchMode::Hybrid, 10).embedding(vec![1.0, 0.0, 0.0, 0.0]);

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();

        let ids: Vec<i64> = results.iter().map(|r| r.fact.id).collect();
        assert_eq!(ids.len(), 10);
        assert_eq!(ids[0], exact, "{ids:?}");
        assert!(results[0].vector.is_none());
        assert!((results[0].score - 2.0 / 61.0).abs() < 1e-12);
        assert!(results.windows(2).all(|w| w[0].score >= w[1].score));
    }

    #[tokio::test]
    async fn a_text_only_answer_keeps_its_scores() {
        let (storage, exact) = exact_among_ten(None).await;
        for mode in [SearchMode::Fts, SearchMode::Hybrid] {
            let query = exact_query(mode, 10);
            let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
            assert_eq!(results[0].fact.id, exact, "{mode:?}");
            let expected = match mode {
                SearchMode::Fts => results[0].fts.unwrap().score,
                _ => 1.0 / 61.0,
            };
            assert!((results[0].score - expected).abs() < 1e-12, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn an_embedded_exact_match_is_ranked_by_rrf_alone() {
        let query_vector = vec![1.0, 0.0, 0.0, 0.0];
        let (storage, exact) = exact_among_ten(Some(query_vector.clone())).await;
        let query = exact_query(SearchMode::Hybrid, 10).embedding(query_vector.clone());
        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        assert_eq!(results[0].fact.id, exact, "first in both lists");

        // Far from the query: the vector list ranks nine others, and that is evidence against it.
        let (storage, exact) = exact_among_ten(Some(vec![-1.0, 0.0, 0.0, 0.0])).await;
        let query = exact_query(SearchMode::Hybrid, 3).embedding(query_vector);
        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.fact.id != exact));
    }

    #[tokio::test]
    async fn search_mode_fts_only() {
        let storage = seeded_storage().await;
        storage
            .insert_fact(&new_fact("Rust language", vec![1.0, 0.0, 0.0, 0.0]))
            .await
            .unwrap();
        storage
            .insert_fact(&new_fact("Python language", vec![0.0, 1.0, 0.0, 0.0]))
            .await
            .unwrap();

        let query = SearchQuery::new(SearchMode::Fts, 10).text("Rust");

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].match_type, MatchType::Fts);
    }

    #[tokio::test]
    async fn search_mode_vector_only() {
        let storage = seeded_storage().await;
        storage
            .insert_fact(&new_fact("fact one", vec![1.0, 0.0, 0.0, 0.0]))
            .await
            .unwrap();
        storage
            .insert_fact(&new_fact("fact two", vec![0.0, 1.0, 0.0, 0.0]))
            .await
            .unwrap();

        let query = SearchQuery::new(SearchMode::Vector, 1).embedding(vec![1.0, 0.0, 0.0, 0.0]);

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].match_type, MatchType::Vector);
        assert_eq!(results[0].fact.content, "fact one");
    }

    #[tokio::test]
    async fn hybrid_search_fact_type_filter() {
        let storage = seeded_storage().await;
        storage
            .insert_fact(&new_fact_with_type(
                "semantic fact",
                vec![1.0, 0.0, 0.0, 0.0],
                FactType::Semantic,
            ))
            .await
            .unwrap();
        storage
            .insert_fact(&new_fact_with_type(
                "episodic fact",
                vec![0.9, 0.1, 0.0, 0.0],
                FactType::Episodic,
            ))
            .await
            .unwrap();

        let query = SearchQuery::new(SearchMode::Fts, 10)
            .text("fact")
            .fact_type(FactType::Semantic);

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].fact.fact_type, FactType::Semantic);
    }

    // --- bi-temporal filter tests (#325, #1242, #1243) ---
    //
    // The valid time of the search's filter is otherwise never exercised by the tests above: every other fixture is `t_valid: None,
    // t_invalid: None`, so the `Timestamp::now()` cutoff never excludes anything.
    // `make_fact_temporal` supplies the explicit bounds these three branches need.

    #[tokio::test]
    async fn hybrid_search_excludes_future_t_valid() {
        // A fact whose valid-time starts in the future (`t_valid > cutoff`) is a
        // scheduled/not-yet-true fact: it must NOT surface in a regular query
        // (valid_at = None → cutoff = now).
        let storage = seeded_storage().await;
        let future = Timestamp::now() + me_types::types::Duration::hours(1);
        storage
            .insert_fact(&new_fact("present rust fact", vec![1.0, 0.0, 0.0, 0.0]))
            .await
            .unwrap();
        storage
            .insert_fact(&make_fact_temporal(
                "future rust fact",
                vec![0.9, 0.1, 0.0, 0.0],
                Some(future),
                None,
            ))
            .await
            .unwrap();

        let query = SearchQuery::new(SearchMode::Fts, 10).text("rust");

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        // The future-dated fact is filtered out; only the present one survives.
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].fact.content, "present rust fact");
    }

    #[tokio::test]
    async fn hybrid_search_excludes_past_t_invalid() {
        // A fact invalidated in the past (`t_invalid <= cutoff`) is no longer
        // true at query time and must be excluded.
        let storage = seeded_storage().await;
        let past = Timestamp::now() - me_types::types::Duration::hours(1);
        storage
            .insert_fact(&new_fact("current rust fact", vec![1.0, 0.0, 0.0, 0.0]))
            .await
            .unwrap();
        storage
            .insert_fact(&make_fact_temporal(
                "stale rust fact",
                vec![0.9, 0.1, 0.0, 0.0],
                None,
                Some(past),
            ))
            .await
            .unwrap();

        let query = SearchQuery::new(SearchMode::Fts, 10).text("rust");

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].fact.content, "current rust fact");
    }

    #[tokio::test]
    async fn hybrid_search_valid_at_time_travel() {
        // Time-travel: an explicit `valid_at` in the future moves the cutoff so a
        // future-dated fact (`t_valid <= valid_at`) becomes visible, while the
        // same fact stays invisible to a now-cutoff query (proved by the
        // `excludes_future_t_valid` test above).
        let storage = seeded_storage().await;
        let future_valid = Timestamp::now() + me_types::types::Duration::hours(1);
        let travel_to = future_valid + me_types::types::Duration::seconds(1);
        storage
            .insert_fact(&make_fact_temporal(
                "scheduled rust fact",
                vec![1.0, 0.0, 0.0, 0.0],
                Some(future_valid),
                None,
            ))
            .await
            .unwrap();

        let query = SearchQuery::new(SearchMode::Fts, 10)
            .text("rust")
            .valid_at(travel_to);

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        // With the cutoff advanced past `t_valid`, the future fact is now visible.
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].fact.content, "scheduled rust fact");
    }

    #[tokio::test]
    async fn hybrid_search_present_survives_overfetch_attrition() {
        // Each channel keeps `3 * limit` candidates. Twenty future or ended facts, more than
        // that, outrank the one present fact in both channels: its text is the longest, and
        // equal vectors rank by age. It must be found all the same (#1243).
        let storage = seeded_storage().await;
        let future = Timestamp::now() + me_types::types::Duration::hours(1);
        let past = Timestamp::now() - me_types::types::Duration::hours(1);

        for i in 0..10 {
            storage
                .insert_fact(&make_fact_temporal(
                    &format!("future rust fact {i}"),
                    vec![1.0, 0.0, 0.0, 0.0],
                    Some(future),
                    None,
                ))
                .await
                .unwrap();
            storage
                .insert_fact(&make_fact_temporal(
                    &format!("stale rust fact {i}"),
                    vec![1.0, 0.0, 0.0, 0.0],
                    None,
                    Some(past),
                ))
                .await
                .unwrap();
        }
        storage
            .insert_fact(&new_fact(
                "present rust fact plus two words",
                vec![1.0, 0.0, 0.0, 0.0],
            ))
            .await
            .unwrap();

        for mode in [SearchMode::Fts, SearchMode::Vector, SearchMode::Hybrid] {
            let query = SearchQuery::new(mode, 3)
                .text("rust")
                .embedding(vec![1.0, 0.0, 0.0, 0.0]);
            let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
            let found: Vec<&str> = results.iter().map(|r| r.fact.content.as_str()).collect();
            assert_eq!(found, ["present rust fact plus two words"], "{mode:?}");
        }
    }

    // --- rerank_depth widening tests (#480) ---
    //
    // Invariant: `effective_limit = rerank_depth.unwrap_or(limit).max(limit)` —
    // the candidate pool can only widen, never shrink. The existing coverage is a
    // full-engine test; these drive the invariant directly through `port_hybrid_search`.

    #[tokio::test]
    async fn rerank_depth_smaller_than_limit_clamped_to_limit() {
        // rerank_depth (1) < limit (3): the `.max(limit)` clamps the effective
        // limit back up to `limit`, so the result count is NOT shrunk to 1.
        let storage = seeded_storage().await;
        for i in 0..5 {
            storage
                .insert_fact(&new_fact(
                    &format!("rust fact number {i}"),
                    vec![1.0, 0.0, 0.0, 0.0],
                ))
                .await
                .unwrap();
        }

        let query = SearchQuery::new(SearchMode::Fts, 3)
            .text("rust")
            .rerank_depth(1);

        let (results, _diag) = port_hybrid_search(&*storage, &query, None).await.unwrap();
        // Clamped UP to limit (3), not shrunk to rerank_depth (1).
        assert_eq!(results.len(), 3);
    }

    #[tokio::test]
    async fn rerank_depth_larger_than_limit_widens_pool() {
        // rerank_depth (9) > limit (3): the effective limit widens to 9, so up to
        // 9 candidates pass the assemble truncation (here 5 distinct facts match).
        let storage = seeded_storage().await;
        for i in 0..5 {
            storage
                .insert_fact(&new_fact(
                    &format!("rust fact number {i}"),
                    vec![1.0, 0.0, 0.0, 0.0],
                ))
                .await
                .unwrap();
        }

        // Baseline: limit=3, no rerank_depth → truncated to 3.
        let base_query = SearchQuery::new(SearchMode::Fts, 3).text("rust");
        let (base_results, _) = port_hybrid_search(&*storage, &base_query, None)
            .await
            .unwrap();
        assert_eq!(base_results.len(), 3, "baseline truncates to limit");

        // Widened: limit=3, rerank_depth=9 → effective limit 9 admits all 5.
        let widened_query = SearchQuery::new(SearchMode::Fts, 3)
            .text("rust")
            .rerank_depth(9);
        let (widened_results, _) = port_hybrid_search(&*storage, &widened_query, None)
            .await
            .unwrap();
        assert_eq!(
            widened_results.len(),
            5,
            "rerank_depth widens the candidate pool above limit before truncation"
        );
    }

    mod proptest_rrf {
        use super::*;
        use proptest::prelude::*;

        fn fts_list(max_len: usize) -> impl Strategy<Value = Vec<(i64, f64)>> {
            proptest::collection::vec((1..1000i64, any::<f64>()), 0..max_len)
        }

        fn vec_list(max_len: usize) -> impl Strategy<Value = Vec<(i64, f32)>> {
            proptest::collection::vec((1..1000i64, any::<f32>()), 0..max_len)
        }

        proptest! {
            #[test]
            fn all_input_ids_appear_in_output(
                fts in fts_list(32),
                vec_results in vec_list(32),
                k in 0..120u32,
            ) {
                let merged = rrf_merge(&fts, &vec_results, k);
                let merged_ids: std::collections::HashSet<i64> =
                    merged.iter().map(|&(id, _)| id).collect();
                for &(id, _) in &fts {
                    prop_assert!(merged_ids.contains(&id),
                        "FTS id {id} missing from merged output");
                }
                for &(id, _) in &vec_results {
                    prop_assert!(merged_ids.contains(&id),
                        "Vec id {id} missing from merged output");
                }
            }

            #[test]
            fn descending_order(
                fts in fts_list(16),
                vec_results in vec_list(16),
                k in 0..120u32,
            ) {
                let merged = rrf_merge(&fts, &vec_results, k);
                for window in merged.windows(2) {
                    prop_assert!(window[0].1 >= window[1].1,
                        "not descending: {} < {}", window[0].1, window[1].1);
                }
            }

            #[test]
            fn scores_are_positive(
                fts in fts_list(16),
                vec_results in vec_list(16),
                k in 0..120u32,
            ) {
                let merged = rrf_merge(&fts, &vec_results, k);
                for &(id, score) in &merged {
                    prop_assert!(score > 0.0,
                        "id {id} has non-positive RRF score {score}");
                }
            }
        }
    }

    // --- Hydration: a write between the channel reads and the fact read (#1239) ---

    mod hydration {
        use me_types::test_util::new_event;
        use me_types::types::search::{SearchMode, SearchQuery};
        use me_types::types::{Duration, ForgetOutcome, Timestamp};

        use super::super::{ValidTime, channel_depth, fuse_and_fetch, search_channels};
        use super::{new_fact, seeded_storage};
        use me_storage::{FactFilter, StorageBackend, TemporalFilter};

        /// The store, its Home, the target and control ids, and the query pinned at `cutoff`,
        /// whose channels already ranked both facts.
        struct Raced {
            storage: std::sync::Arc<dyn StorageBackend>,
            home: i64,
            target: i64,
            control: i64,
            query: SearchQuery,
            channels: super::super::Channels,
            cutoff: Timestamp,
        }

        async fn channels_read() -> Raced {
            let storage = seeded_storage().await;
            let home = storage.ensure_scope_path("home").await.unwrap();
            let mut ids = Vec::new();
            for (content, embedding) in [
                ("kestrel nests", vec![1.0, 0.0, 0.0, 0.0]),
                ("kestrel eggs", vec![0.0, 1.0, 0.0, 0.0]),
            ] {
                let mut fact = new_fact(content, embedding);
                fact.scope_id = home;
                ids.push(storage.insert_fact(&fact).await.unwrap());
            }
            // Pinned before the racing write's instant, so the race, not the clock, decides.
            let cutoff = Timestamp::now();
            let query = SearchQuery::new(SearchMode::Fts, 10)
                .text("kestrel")
                .valid_at(cutoff);
            let filter = FactFilter::new()
                .scope_ids([home])
                .temporal(TemporalFilter::AsOf(cutoff));
            let channels = search_channels(
                &*storage,
                Some("kestrel"),
                std::future::ready(None),
                &filter,
                channel_depth(&query),
            )
            .await
            .unwrap();
            let mut ranked: Vec<i64> = channels.fts.iter().map(|&(id, _)| id).collect();
            ranked.sort_unstable();
            assert_eq!(ranked, ids, "both facts were ranked before the race");
            Raced {
                storage,
                home,
                target: ids[0],
                control: ids[1],
                query,
                channels,
                cutoff,
            }
        }

        async fn served(raced: Raced) -> Vec<i64> {
            let valid_time = ValidTime::At(raced.cutoff);
            let (results, _) =
                fuse_and_fetch(&*raced.storage, &raced.query, raced.channels, valid_time)
                    .await
                    .unwrap();
            results.iter().map(|r| r.fact.id).collect()
        }

        #[tokio::test]
        async fn a_fact_moved_out_of_scope_after_its_channel_read_is_not_served() {
            let raced = channels_read().await;
            raced
                .storage
                .move_fact_atomic(
                    raced.target,
                    raced.home,
                    "elsewhere",
                    raced.cutoff + Duration::seconds(1),
                    "home",
                    &new_event("test", None),
                )
                .await
                .unwrap();
            let control = raced.control;
            assert_eq!(served(raced).await, vec![control]);
        }

        #[tokio::test]
        async fn a_fact_forgotten_after_its_channel_read_is_not_served() {
            let raced = channels_read().await;
            let (outcome, _) = raced
                .storage
                .forget_fact(
                    raced.target,
                    &[raced.home],
                    "wrong",
                    raced.cutoff + Duration::seconds(1),
                    "home",
                    &new_event("test", None),
                )
                .await
                .unwrap();
            assert_eq!(outcome, ForgetOutcome::Forgotten);
            let control = raced.control;
            assert_eq!(served(raced).await, vec![control]);
        }
    }

    // --- A vector stored between the vector channel and the fact read (#1392) ---

    mod landing {
        use me_types::types::search::{SearchMode, SearchQuery, SearchResult};
        use me_types::types::{EmbeddingFingerprint, Timestamp};

        use super::super::{ValidTime, fuse_and_fetch, search_channels};
        use super::{new_fact, seeded_storage};
        use me_storage::{FactFilter, TemporalFilter};

        const QUERY: [f32; 4] = [1.0, 0.0, 0.0, 0.0];

        /// A search for `kestrel` over two embedded facts, the first near the query and the second
        /// far, and a third stored without a vector, which gets `landed` after the channels ran.
        /// The vector list counts as full at `depth`. Returns each fact's vector rank.
        async fn raced(depth: usize, landed: [f32; 4]) -> [Option<usize>; 3] {
            raced_with(&[], depth, landed).await
        }

        /// [`raced`], with `gone` at the head of the vector list: facts no row is left of.
        async fn raced_with(
            gone: &[(i64, f64)],
            depth: usize,
            landed: [f32; 4],
        ) -> [Option<usize>; 3] {
            let storage = seeded_storage().await;
            let near = storage
                .insert_fact(&new_fact("kestrel nests", vec![0.8, 0.6, 0.0, 0.0]))
                .await
                .unwrap();
            let far = storage
                .insert_fact(&new_fact("kestrel eggs", vec![0.0, 1.0, 0.0, 0.0]))
                .await
                .unwrap();
            let late = storage
                .insert_fact_deferred(&new_fact("kestrel hunts", vec![]), Timestamp::now())
                .await
                .unwrap();
            let filter = FactFilter::new().temporal(TemporalFilter::AsOf(Timestamp::now()));
            let mut channels = search_channels(
                &*storage,
                Some("kestrel"),
                std::future::ready(Some(QUERY.to_vec())),
                &filter,
                3,
            )
            .await
            .unwrap();
            let listed: Vec<i64> = channels.vector.iter().map(|&(id, _)| id).collect();
            assert_eq!(listed, [near, far], "the third had no vector yet");
            channels.vector.splice(0..0, gone.iter().copied());
            channels.depth = depth;

            let fingerprint = EmbeddingFingerprint::new("test-model", "tei", 4);
            storage
                .complete_embedding(late, &landed, &fingerprint, 4, Timestamp::now())
                .await
                .unwrap();
            let query = SearchQuery::new(SearchMode::Hybrid, 10)
                .text("kestrel")
                .embedding(QUERY.to_vec());
            let (results, _) = fuse_and_fetch(&*storage, &query, channels, ValidTime::Now)
                .await
                .unwrap();
            let rank = |id| {
                let of = |r: &&SearchResult| r.fact.id == id;
                results.iter().find(of).unwrap().vector.map(|v| v.rank)
            };
            [near, far, late].map(rank)
        }

        #[tokio::test]
        async fn a_vector_landed_since_takes_its_place_in_the_list() {
            assert_eq!(raced(3, QUERY).await, [Some(2), Some(3), Some(1)]);
            assert_eq!(
                raced(2, QUERY).await,
                [Some(2), None, Some(1)],
                "a full list stays as deep"
            );
        }

        #[tokio::test]
        async fn a_vector_landed_far_from_the_query_gains_nothing() {
            let far = [-1.0, 0.0, 0.0, 0.0];
            assert_eq!(raced(3, far).await, [Some(1), Some(2), Some(3)], "last");
            assert_eq!(raced(2, far).await, [Some(1), Some(2), None], "ranked out");
        }

        #[tokio::test]
        async fn a_fact_dropped_since_takes_no_place_from_another() {
            // The channel ranked a fact first that is gone when the rows are read.
            let gone = [(i64::MAX, 0.9)];
            assert_eq!(raced_with(&gone, 2, QUERY).await, [Some(2), None, Some(1)]);
        }

        #[tokio::test]
        async fn a_fact_that_a_full_list_ranked_out_gets_no_score() {
            // One place deep: `kestrel nests` takes it, and nobody else comes near enough.
            let storage = seeded_storage().await;
            let near = storage
                .insert_fact(&new_fact("kestrel nests", vec![0.8, 0.6, 0.0, 0.0]))
                .await
                .unwrap();
            let far = storage
                .insert_fact(&new_fact("kestrel", vec![0.0, 1.0, 0.0, 0.0]))
                .await
                .unwrap();
            let filter = FactFilter::new().temporal(TemporalFilter::AsOf(Timestamp::now()));
            let mut channels = search_channels(
                &*storage,
                Some("kestrel"),
                std::future::ready(Some(QUERY.to_vec())),
                &filter,
                1,
            )
            .await
            .unwrap();
            assert_eq!(channels.vector.len(), 1);
            channels.fts = vec![(far, -2.0), (near, -1.0)];
            let query = SearchQuery::new(SearchMode::Hybrid, 10)
                .text("kestrel")
                .embedding(QUERY.to_vec());
            let (results, _) = fuse_and_fetch(&*storage, &query, channels, ValidTime::Now)
                .await
                .unwrap();
            let far = results.iter().find(|r| r.fact.id == far).unwrap();
            assert!(far.vector.is_none(), "it was compared, and ranked out");
        }
    }

    // --- The channel stage: concurrency (#1228) ---

    mod channels {
        use std::sync::Arc;
        use std::time::Duration;

        use me_storage::FactFilter;
        use me_test_support::doubles::GatedIndex;
        use tokio::sync::{Barrier, Notify, oneshot};

        use super::super::{search_channels, search_channels_then};

        const PATIENCE: Duration = Duration::from_secs(5);

        #[tokio::test]
        async fn both_channels_are_in_flight_at_once() {
            // Each channel answers only once the other has started: run one after the other,
            // the first waits forever.
            let barrier = Arc::new(Barrier::new(2));
            let (lexical, vector) = (Arc::clone(&barrier), barrier);
            let index = GatedIndex::new(
                move |_| {
                    let barrier = Arc::clone(&lexical);
                    async move {
                        barrier.wait().await;
                        Ok(vec![(1, -1.0)])
                    }
                },
                move |_| {
                    let barrier = Arc::clone(&vector);
                    async move {
                        barrier.wait().await;
                        Ok(vec![(2, 0.9)])
                    }
                },
            );
            let filter = FactFilter::default();
            let search = search_channels(
                &index,
                Some("kestrel"),
                std::future::ready(Some(vec![1.0; 4])),
                &filter,
                3,
            );
            let channels = tokio::time::timeout(PATIENCE, search)
                .await
                .expect("one channel waited for the other")
                .unwrap();
            assert_eq!(channels.fts, vec![(1, -1.0)]);
            assert_eq!(channels.vector, vec![(2, 0.9)]);
        }

        #[tokio::test]
        async fn the_lexical_channel_never_waits_for_the_embedding() {
            // The embedding arrives only after the lexical channel has started.
            let started = Arc::new(Notify::new());
            let fired = Arc::clone(&started);
            let index = GatedIndex::new(
                move |_| {
                    let fired = Arc::clone(&fired);
                    async move {
                        fired.notify_one();
                        Ok(vec![])
                    }
                },
                |embedding| async move { Ok(vec![(7, f64::from(embedding[0]))]) },
            );
            let (tx, rx) = oneshot::channel();
            let filter = FactFilter::default();
            let search = search_channels(
                &index,
                Some("kestrel"),
                async move { rx.await.ok() },
                &filter,
                3,
            );
            let driver = async move {
                started.notified().await;
                tx.send(vec![0.5; 4]).unwrap();
            };
            let (channels, ()) =
                tokio::time::timeout(PATIENCE, async { tokio::join!(search, driver) })
                    .await
                    .expect("the lexical channel waited for the embedding");
            assert_eq!(channels.unwrap().vector, vec![(7, 0.5)]);
        }

        #[tokio::test]
        async fn the_vector_channel_keeps_running_during_the_handover() {
            // The embedding arrives only once the handover has begun, and the handover ends only
            // once the vector search has started: a handover that held the vector channel back
            // waits forever.
            let (began, gate) = oneshot::channel::<()>();
            let vector_started = Arc::new(Notify::new());
            let fired = Arc::clone(&vector_started);
            let index = GatedIndex::new(
                |_| async move { Ok(vec![(1, -1.0)]) },
                move |_| {
                    let fired = Arc::clone(&fired);
                    async move {
                        fired.notify_one();
                        Ok(vec![(2, 0.9)])
                    }
                },
            );
            let filter = FactFilter::default();
            let search = search_channels_then(
                &index,
                Some("kestrel"),
                async move { gate.await.ok().map(|()| vec![1.0; 4]) },
                &filter,
                3,
                |fts, lexical_ms| async move {
                    began.send(()).unwrap();
                    vector_started.notified().await;
                    Ok(Some((fts, lexical_ms.is_some())))
                },
            );
            let (channels, handed) = tokio::time::timeout(PATIENCE, search)
                .await
                .expect("the handover held the vector channel back")
                .unwrap();
            assert_eq!(handed, Some((vec![(1, -1.0)], true)));
            assert_eq!(channels.fts, vec![(1, -1.0)]);
            assert_eq!(channels.vector, vec![(2, 0.9)]);
            assert!(channels.vector_ms.is_some());
        }

        #[tokio::test]
        async fn a_search_without_text_runs_no_handover() {
            let index = GatedIndex::new(
                |_| async move { Ok(vec![(1, -1.0)]) },
                |_| async move { Ok(vec![(2, 0.9)]) },
            );
            let filter = FactFilter::default();
            let (channels, handed) = search_channels_then(
                &index,
                None,
                std::future::ready(Some(vec![1.0; 4])),
                &filter,
                3,
                |_, _| async { Ok(true) },
            )
            .await
            .unwrap();
            assert!(!handed);
            assert_eq!(channels.vector, vec![(2, 0.9)]);
        }

        #[tokio::test]
        async fn channel_times_exclude_the_embedding_wait() {
            // The vector channel's clock starts only once the embedding arrived: its reported
            // time excludes the (slow) embedding wait, while the lexical channel — which never
            // waits for the embedding — is timed around its own call.
            let index = GatedIndex::new(
                |_| async move {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Ok(vec![(1, -1.0)])
                },
                |_| async move { Ok(vec![(2, 0.9)]) },
            );
            let filter = FactFilter::default();
            let channels = search_channels(
                &index,
                Some("kestrel"),
                async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Some(vec![1.0; 4])
                },
                &filter,
                3,
            )
            .await
            .unwrap();
            assert!(
                channels.lexical_ms >= Some(30),
                "lexical channel timed: {:?}",
                channels.lexical_ms
            );
            assert!(channels.vector_ms.is_some());
            assert!(
                channels.vector_ms < Some(200),
                "vector time excluded the embedding wait: {:?}",
                channels.vector_ms
            );

            // A channel that did not run reports no time at all.
            let channels = search_channels(
                &index,
                None,
                async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Some(vec![1.0; 4])
                },
                &filter,
                3,
            )
            .await
            .unwrap();
            assert_eq!(channels.lexical_ms, None);

            let channels = search_channels(
                &index,
                Some("kestrel"),
                std::future::ready(None),
                &filter,
                3,
            )
            .await
            .unwrap();
            assert_eq!(channels.vector_ms, None);
        }
    }
}
