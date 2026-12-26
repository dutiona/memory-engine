# Hybrid Search

**Status: Implemented**

The search system combines full-text search (BM25 via SQLite FTS5), vector similarity (brute-force or HNSW via runtime dispatch), and Reciprocal Rank Fusion (RRF) to rank results. Three search modes are available. The query's whole filter applies inside each channel, before it keeps its best candidates.

## Search Modes

```rust
pub enum SearchMode {
    Fts,     // BM25 full-text search only
    Vector,  // Cosine similarity only
    Hybrid,  // Both sources merged via RRF
}
```

### FTS Mode

Uses SQLite FTS5 for BM25-ranked full-text search. Requires `SearchQuery.text` to be set. The query's filters apply at the SQL level.

### Vector Mode

Cosine similarity against all active fact embeddings. Requires `SearchQuery.embedding` to be set. Pure Rust implementation -- no external vector database.

The engine dispatches between two strategies at query time:

- **Brute-force** (default): O(N) scan with `select_nth_unstable_by` partial sort for top-K. Zero overhead, always correct.
- **HNSW** (with `ann` feature): Approximate nearest neighbor via the `hnsw` crate (0.11.0, vendored at `vendor/hnsw` with the #1074 fix). Sublinear query time with a widening loop and brute-force fallback for correctness.

Dispatch is controlled by `SearchConfig::ann_threshold` — the minimum active fact count at which HNSW is preferred. When `ann` is not enabled, brute-force is always used.

```rust
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    // dot product / (norm_a * norm_b)
}
```

See [ANN Search](#ann-approximate-nearest-neighbor) below for HNSW details.

### Hybrid Mode

Runs the FTS and vector searches at once, then merges the two lists with Reciprocal Rank Fusion. A query whose embedding is still being computed (`MemoryEngine::execute_query_with_pending_embedding`) starts its FTS search at once and its vector search when the embedding arrives; when none arrives it is answered from FTS alone, ranked by BM25. `MemoryEngine::execute_query_with_full_text_first` also hands that FTS-alone answer to a callback as soon as the FTS search and its fetch end, while the vector search keeps running.

## Reciprocal Rank Fusion (RRF)

RRF merges two ranked lists into a single ranking. For each item, the RRF score is the sum of `1/(k + rank + 1)` across all lists where it appears (rank is 0-based).

```rust
pub fn rrf_merge(fts: &[(i64, f64)], vec: &[(i64, f32)], k: u32) -> Vec<(i64, f64)> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    for (rank, &(id, _)) in fts.iter().enumerate() {
        *scores.entry(id).or_default() += 1.0 / f64::from(k + rank as u32 + 1);
    }
    for (rank, &(id, _)) in vec.iter().enumerate() {
        *scores.entry(id).or_default() += 1.0 / f64::from(k + rank as u32 + 1);
    }
    // sort descending by score
}
```

The constant `k=60` dampens the impact of rank position. Items appearing in both lists get a boost from both rank contributions.

### The best full-text match without a vector ranks first

A fact stored with a deferred embedding has no vector until the queue embeds it, so the vector search cannot find it. Fusion alone would rank it below every fact that both searches found, however exact its text. Having no vector is missing evidence, not a poor match, so the best full-text match ranks first while it has none. One that fusion put lower moves up with the score of a fact that is first in both lists, `2/(k + 1)`. This also holds for a fact whose embedding failed for good.

The rule moves one fact at most, and only in a search that also ranked by vector. A best match that has its vector stays where fusion ranks it, even when that vector is too far from the query's to be in the vector list. A configured `Reranker` orders the results after it.

## Overfetch Strategy

Each channel ranks 3x the effective target, which is `rerank_depth` (if set) or `limit`, clamped to at least `limit`. Every one of those candidates already passed the query's whole filter, so facts the query refuses take no place, however many of them would outrank the others. The extra candidates give RRF more to fuse, and one of them takes the place of a fact that a concurrent write or the clock removes before hydration. On the HNSW path the window grows on each retry (3x → 6x → 12x) before the search falls back to brute-force. See [ANN Search](#ann-approximate-nearest-neighbor) for details.

```rust
let effective_target = query.rerank_depth.unwrap_or(query.limit).max(query.limit);
let depth = effective_target.saturating_mul(3);
```

## Filtering

### In the channels, before their top-k

Both channels apply the whole filter before they keep their best candidates. The backend compiles it (SQLite: SQL):

- **t_expired IS NULL**: Only active (non-expired) facts.
- **fact_type**: Optional `FactType` filter (Episodic, Semantic, Procedural).
- **scope_ids**: Optional scope restriction (resolved from `ScopeQuery` before search).
- **metadata**: Optional predicates on metadata keys.
- **valid time**: A point query -- `valid_at`, else the instant the channels start, so future-dated facts stay hidden -- admits facts whose valid-time window contains that instant. A period query admits facts overlapping the half-open period `[start, end)`:

```sql
(t_valid IS NULL OR t_valid < end) AND (t_invalid IS NULL OR t_invalid > start)
```

- **pinned** and **minimum importance**: `MemoryQuery::pinned_only` and `min_importance_score`.

Facts with no valid-time bounds pass unconditionally. See [Bi-Temporal Semantics](bi-temporal-semantics.md) for details.

A scoped full-text search on SQLite finds its matches in an index of the scopes, without reading a fact. That index does not hold valid time, pinned or importance, so these are tested on the ranked facts one at a time, best first, until enough pass.

### At hydration, against concurrent writes

The fused candidates are then read back ("hydration") in one backend query under the same filter, with the default instant read again. A fact that was forgotten, moved or unpinned since its channel read, or whose valid time ended during the wait for the query's embedding, is not served. One that starts to be valid during that wait is missed by that search.

## SearchQuery and SearchResult

[`SearchQuery`](../../crates/me-types/src/types/search.rs) holds the query's text and embedding, its mode, its limit, `rerank_depth` and its filters. It is `#[non_exhaustive]`: start from `SearchQuery::new(mode, limit)` and chain the setters, as under [Usage](#usage). Each `SearchResult` holds the fact, its score (RRF for hybrid, BM25 for FTS, cosine for vector), its `match_type`, and the rank and raw score each search gave it (`fts`, `vector`).

`MatchType::Both` indicates the result appeared in both FTS and vector result sets, which typically correlates with higher relevance.

## Reranking (Cross-Encoder Refinement)

**Status: Implemented (Phase 4a)**

After RRF merge and result assembly, the engine can optionally pass candidates through a consumer-provided `Reranker` for cross-encoder scoring. This is the standard two-stage retrieval pattern: fast bi-encoder retrieval (FTS + vector) followed by precise cross-encoder reranking on the top-K candidates.

### Why

Bi-encoder similarity (embedding dot-product) scores query and document independently, which is fast but loses cross-attention signal. Cross-encoders process the (query, document) pair jointly, capturing token-level interactions. Research on four-layer cognitive architectures shows cross-encoder reranking on top-20 candidates improves nDCG@10 by 5-15%.

### How It Works

```
FTS/Vector sources → RRF merge → collect top-N facts → Reranker → truncate to limit
```

1. `hybrid_search()` collects up to `effective_target` candidates (from `rerank_depth` or `limit`, whichever is larger).
2. The engine's `query()` method passes these candidates to the `Reranker` trait (if configured) **outside the read lock** -- safe for slow inference or API calls.
3. The reranker returns reordered results with updated scores.
4. Results are unconditionally truncated to `limit`.

### rerank_depth

`rerank_depth` controls how many candidates the reranker sees before the final truncation to `limit`. It is clamped to at least `limit` -- it can only widen the candidate pool, never shrink it.

```rust
let query = SearchQuery::new(SearchMode::Hybrid, 10)
    .text("memory consolidation")
    .embedding(embedder.embed("memory consolidation")?)
    .rerank_depth(50);  // reranker sees 50 candidates, output truncated to 10
```

When `rerank_depth` is `None`, falls back to `limit`.

### Activation Conditions

The reranker fires when **both** conditions are met:

1. A `Reranker` is configured on the engine (via `MemoryEngine::builder(dim).reranker(...)`).
2. The query has `text` set (cross-encoders need query text).

This means reranking applies to FTS, Hybrid, and Vector+text queries. Pure vector queries without text skip the reranker.

### Error Handling

The `Reranker::rerank()` method is failable (`-> Result<Vec<SearchResult>>`). Errors propagate as `MemoryError::Reranker`. This allows consumers to handle inference failures, timeouts, or API errors gracefully.

### Contract Enforcement

After each `rerank()` call, the engine validates that the output is a valid subset of the input candidates — no fabricated fact IDs, no duplicates, and output length <= input length. Violations produce `MemoryError::Reranker` with a diagnostic message identifying the specific breach. See the [Reranker trait documentation](../../crates/me-traits/src/lib.rs) for the full contract.

See [Extensibility](extensibility.md) for trait definition, implementation example, and engine wiring.

## Content Hashing

Facts are content-hashed with Blake3 at insertion time. The 32-character hex hash is stored in `content_hash`. This supports fast exact-duplicate detection independent of embedding similarity.

## Usage

```rust
// Add `.rerank_depth(50)` to over-fetch for the reranker.
let query = SearchQuery::new(SearchMode::Hybrid, 10)
    .text("memory consolidation")
    .embedding(embedder.embed("memory consolidation")?)
    .valid_at(Timestamp::now())
    .fact_type(FactType::Semantic);

let results = engine.query(&query).await?;
for r in &results {
    println!("[{:.4}] {:?} — {}", r.score, r.match_type, r.fact.content);
}
```

---

## ANN (Approximate Nearest Neighbor)

**Status: Implemented (behind `ann` feature flag)**

When the `ann` feature is enabled and `SearchConfig` is provided, vector search can dispatch to an HNSW (Hierarchical Navigable Small World) index for sublinear query time. The index is approximate: read [Lost recall](#lost-recall) before you enable it.

### Enabling ANN

```toml
[dependencies]
memory-engine = { git = "https://github.com/dutiona/memory-engine", features = ["ann"] }
```

```rust
use memory_engine::MemoryEngine;
use memory_engine::search::SearchConfig;

let engine = MemoryEngine::builder(384)
    .path("memory.db")
    .search_config(SearchConfig {
        ann_threshold: 10_000,  // use HNSW when >= 10K active facts
    })
    .build()?;
```

### Strategy Dispatch

The engine decides per-query whether to use HNSW or brute-force:

```
active_count() >= ann_threshold  →  HNSW
active_count() <  ann_threshold  →  brute-force
```

`active_count()` is O(1) — it reads from the in-memory `fact_to_hnsw` map size, not the database.

Special values:

- `ann_threshold = 0` — always use HNSW (useful for testing)
- `ann_threshold = usize::MAX` — never use HNSW (disables ANN without removing the feature flag); the HNSW index is not built at all in this case

### HNSW Architecture

```
┌─────────────────────────────────────────────┐
│                HnswStrategy                  │
│  ┌────────────────────────────────────────┐  │
│  │           RwLock<HnswInner>            │  │
│  │  ┌──────────────────────────────────┐  │  │
│  │  │  Hnsw<CosineMetric, Vec<f32>>    │  │  │
│  │  │  (M=16, M0=32, ef_construction=200)│ │  │
│  │  ├──────────────────────────────────┤  │  │
│  │  │  index_to_fact: Vec<i64>         │  │  │
│  │  │  (hnsw_index → fact_id)          │  │  │
│  │  ├──────────────────────────────────┤  │  │
│  │  │  fact_to_hnsw: HashMap<i64,usize>│  │  │
│  │  │  (fact_id → current hnsw_index)  │  │  │
│  │  ├──────────────────────────────────┤  │  │
│  │  │  tombstones: HashSet<usize>      │  │  │
│  │  │  (expired hnsw indices)          │  │  │
│  │  └──────────────────────────────────┘  │  │
│  └────────────────────────────────────────┘  │
└─────────────────────────────────────────────┘
```

**CosineMetric** implements `space::Metric<Vec<f32>>` with `Unit = u32`. Cosine distance `(1 - similarity)` is converted to `u32` via `f32::to_bits()`. For non-negative f32 values, the bit representation preserves total order, satisfying the `Ord` requirement. NaN inputs are guarded (treated as orthogonal, distance = 1.0).

### Two-Phase Search

HNSW search uses a two-phase approach to minimize lock contention:

1. **Phase 1 (read lock held):** Query the HNSW graph for candidate fact IDs. Tombstoned indices are excluded. The read lock is released immediately after.

2. **Phase 2 (no lock):** Read the candidates that pass the search's whole filter in one SQL query, load their stored embeddings, and compute exact cosine similarity for final scoring.

This design ensures that the HNSW read lock is held only for the graph traversal (microseconds), not for database I/O.

### Widening Loop

If the filter eliminates too many HNSW candidates, the search widens, and the brute-force scan applies the same filter:

```
Attempt 1: ef=max(100, window),  window=min(limit×3,  index size)
Attempt 2: ef=max(200, window),  window=min(limit×6,  index size)
Attempt 3: ef=max(400, window),  window=min(limit×12, index size)
Fallback:  brute-force (guaranteed correct)
```

Both `ef_search` (search pool accuracy) and `overfetch` (candidate count) are doubled each retry. This prevents the failure mode where increasing only `ef` finds the same small candidate set more accurately without discovering new candidates. `ef` is never below the window, HNSW's own `ef >= k` rule: the walk's pool holds at most `ef` nodes, so a smaller `ef` would cut the window short.

A walk can also return fewer neighbours than the window, because it does not reach every node (#1111). Its prefix is filtered like any other candidate set: an attempt with at least `limit` survivors is served as is, and one with fewer widens like a filtered query.

### Lifecycle Hooks

The HNSW index stays synchronized with the database through lifecycle hooks on `VectorSearchStrategy`:

| Engine method      | Hook called                                 | Timing          |
| ------------------ | ------------------------------------------- | --------------- |
| `add_fact()`       | `notify_insert(fact_id, &embedding)`        | After DB commit |
| `prune()`          | `notify_expire(fact_id)` for each pruned    | After DB commit |
| `resolve_conflict` | `notify_expire` + `notify_insert` as needed | After DB commit |
| `consolidate()`    | `notify_expire(fact_id)` for each deduped   | After DB commit |

Hooks always fire **after** the database transaction commits. This ensures the HNSW index only reflects committed data. The lock ordering is always DB → HNSW (never reversed).

### Tombstone Semantics

Tombstones track **HNSW internal indices** (not fact IDs). This is critical for correctness when a fact is replaced:

1. `notify_expire(42)` → looks up `fact_to_hnsw[42]` → tombstones HNSW index N
2. `notify_insert(42, new_emb)` → tombstones old HNSW index (if any) → inserts new entry at index M → updates `fact_to_hnsw[42] = M`

If tombstones tracked fact IDs instead, step 2 would un-tombstone the old entry (index N), causing stale results near the old embedding.

### Benchmarks

HNSW benchmarks are included behind the `ann` feature:

```bash
cargo bench --features ann -- hnsw_search    # HNSW at 1K/10K/50K/100K
cargo bench -- vector_search                  # brute-force baseline
```

### Lost recall

HNSW can return other facts than the nearest ones, with no error and no warning. When it finds fewer than `k` facts, the engine searches again by brute force; when it finds `k` worse ones, nothing tells. Beyond what any approximate index loses, two known defects of the vendored `hnsw` 0.11.0 lose more ([#1111](https://github.com/dutiona/memory-engine/issues/1111), open):

- **Skipped facts.** The search of the bottom layer skips the facts it already met in the layers above.
- **Duplicates.** A search that enters a group of equal or almost equal vectors can stay in it and reach few other facts. A store that holds the same text many times is the worst case.

Without `ann`, or below `ann_threshold`, the search is exact and has neither. Prefer that unless brute force is too slow on your store, and compare both on your own queries first.

An integration test (`tests/ann_recall_test.rs`) compares HNSW with brute force. Its vectors come from hashes, so it holds no near duplicates and says nothing about them:

- 5,000 facts, 5 diverse queries
- Per-query recall@10 ≥ 0.7
- Average recall@10 ≥ 0.9
