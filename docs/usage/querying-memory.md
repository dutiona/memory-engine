# Querying Memory

memory-engine supports three search modes: full-text search (FTS5 with BM25 ranking), vector similarity (cosine distance), and hybrid search (Reciprocal Rank Fusion merge of both). All queries go through `engine.query(&search_query)`.

## The `SearchQuery` struct

[`SearchQuery`](../../crates/me-types/src/types/search.rs) is `#[non_exhaustive]`: start from `SearchQuery::new(mode, limit)` and chain a setter for each other field.

| Field       | Description                                                                       |
| ----------- | --------------------------------------------------------------------------------- |
| `text`      | Query string for FTS. Required when `mode` is `Fts` or `Hybrid`.                  |
| `embedding` | Query vector for similarity search. Required when `mode` is `Vector` or `Hybrid`. |
| `mode`      | `Fts`, `Vector`, or `Hybrid`.                                                     |
| `limit`     | Maximum number of results to return.                                              |
| `valid_at`  | Optional temporal filter -- only return facts valid at this point in time.        |
| `fact_type` | Optional filter by `FactType` (Episodic, Semantic, Procedural).                   |
| `scope`     | Optional scope-aware filter (see below).                                          |

## Search modes

### `SearchMode::Fts`

Keyword search using SQLite FTS5 with BM25 ranking. Requires `text` to be set. Good for exact term matches.

### `SearchMode::Vector`

Cosine similarity search against stored embeddings. Requires `embedding` to be set. Good for semantic similarity even when exact terms differ.

### `SearchMode::Hybrid`

Runs both FTS and vector search, then merges results using Reciprocal Rank Fusion (RRF) with k=60. Over-fetches 3x the requested limit from each source before merging to improve result quality. This is the recommended mode for most use cases -- it combines the precision of keyword matching with the recall of semantic similarity.

## The `SearchResult` struct

Each [`SearchResult`](../../crates/me-types/src/types/search.rs) holds the `fact`, its `score`, its `match_type` and the rank and raw score each search gave it (`fts`, `vector`; `None` when that search did not find the fact). `match_type` says which source found it: for these modes `Fts`, `Vector` or `Both`.

## Basic example

```rust
use memory_engine::search::{SearchQuery, SearchMode};

let query = SearchQuery::new(SearchMode::Hybrid, 10)
    .text("memory safety")
    .embedding(embedder.embed("memory safety")?);
let results = engine.query(&query).await?;

for result in &results {
    println!("[{:.4}] {:?} — {}",
        result.score, result.match_type, result.fact.content);
}
```

## Temporal filtering

Set `valid_at` to filter facts by their real-world validity window (`t_valid` / `t_invalid`). A fact is included only if:

- `t_valid` is unset or `<= valid_at`, AND
- `t_invalid` is unset or `> valid_at`

The filter applies inside the FTS and vector queries, before they keep their best matches, so facts outside the window never push a valid one out of the results.

```rust
use memory_engine::types::Timestamp;

let query = SearchQuery::new(SearchMode::Fts, 5)
    .text("API latency")
    .valid_at(Timestamp::now());  // only facts valid right now
let results = engine.query(&query).await?;
```

Expired facts (`t_expired IS NOT NULL`) are always excluded at the SQL level -- you never see soft-deleted facts in results.

## Fact type filtering

Restrict results to a specific `FactType`:

```rust
let query = SearchQuery::new(SearchMode::Fts, 10)
    .text("deploy")
    .fact_type(FactType::Procedural);  // only how-to knowledge
let results = engine.query(&query).await?;
```

The fact type filter is pushed into the SQL query too, so it does not reduce result count below `limit` unexpectedly.

## Scope-aware queries

Use `ScopeQuery` to restrict results by hierarchical scope. Scope paths are consumer-facing strings like `"user:michael/project:demo"`.

```rust
pub enum ScopeQuery {
    Exact(String),     // Facts at exactly this scope path
    Subtree(String),   // Facts at this scope and all descendants
    Ancestors(String), // Facts at this scope and all ancestors up to root
    Inherited(String), // Ancestors + subtree (full inherited context)
    ExactSet(Vec<String>), // Facts at exactly any of these paths, nothing above or below
}
```

| Variant     | Use case                                                                                    |
| ----------- | ------------------------------------------------------------------------------------------- |
| `Exact`     | Facts scoped to exactly one node.                                                           |
| `Subtree`   | Everything under a project or user, including nested scopes.                                |
| `Ancestors` | Facts this scope inherits from parent scopes (e.g., user preferences visible to a project). |
| `Inherited` | Combines `Ancestors` and `Subtree` -- the full context visible to a scope.                  |
| `ExactSet`  | Several unrelated nodes at once, filtered before ranking (the MCP `recall` reads its bucket or project plus `user:<user>` this way). A set that resolves to no node matches nothing. |

```rust
use memory_engine::types::ScopeQuery;

// Facts at this scope, its ancestors and everything below it
let query = SearchQuery::new(SearchMode::Fts, 10)
    .text("config")
    .scope(ScopeQuery::Inherited("user:michael/project:demo".into()));
let results = engine.query(&query).await?;
```

Scope resolution happens against an in-memory scope tree (loaded from SQLite on engine open). If the scope path does not exist, the query returns an empty result set rather than falling through to an unscoped search.
