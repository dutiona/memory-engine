# Bi-Temporal Semantics

**Status: Implemented**

memory-engine uses a 4-timestamp bi-temporal model for every fact, inspired by the Graphiti paper (arXiv 2410.13790). This separates _when the engine recorded something_ from _when that something is true in the real world_.

## The 4-Timestamp Model

Every `Fact` carries four temporal fields:

| Field       | Axis        | Meaning                                           |
| ----------- | ----------- | ------------------------------------------------- |
| `t_created` | System time | When the engine inserted this fact                |
| `t_expired` | System time | When the engine retired this fact (soft deletion) |
| `t_valid`   | Valid time  | When this fact becomes true in the real world     |
| `t_invalid` | Valid time  | When this fact stops being true in the real world |

```rust
pub struct Fact {
    // ... other fields ...
    pub t_created: Timestamp,
    pub t_expired: Option<Timestamp>,
    pub t_valid: Option<Timestamp>,
    pub t_invalid: Option<Timestamp>,
}
```

System time is managed by the engine. Valid time is set by the consumer via `AddFactOptions`.

## System Time: Engine-Managed

`t_created` is set automatically when a fact is inserted. `t_expired` is set by internal operations -- consolidation dedup, the decay prune, conflict resolution, or the model's `forget` retraction. The consumer never sets these directly.

Facts are **soft-deleted**: the engine sets `t_expired` rather than removing the row. This preserves the full audit trail. A fact with `t_expired = Some(...)` is invisible to active queries but still exists in the database.

```rust
// The engine expires facts, never hard-deletes them
fact_store.expire(fact_id, now)?;  // sets t_expired = now
```

## Valid Time: Consumer-Set

Valid time represents when a fact holds in the real world. Both fields are optional -- a fact with no valid-time bounds is considered always-valid (within its system-time window).

Set valid time through `AddFactOptions`:

```rust
use memory_engine::types::{AddFactOptions, Duration, Timestamp};

let now = Timestamp::now();
let opts = AddFactOptions {
    t_valid: Some(now - Duration::hours(1)),   // became true 1 hour ago
    t_invalid: Some(now + Duration::hours(24)), // stops being true in 24 hours
    ..Default::default()
};

let id = engine.add_fact(
    &AddFactRequest {
        content: "deployment freeze until tomorrow".into(),
        fact_type: FactType::Semantic,
        opts: Some(opts),
        ..Default::default()
    },
    &embedder,
    None,
)?;
```

## Temporal Queries

The `SearchQuery` struct has a `valid_at` filter. When set, results are restricted to facts whose valid-time window contains the query timestamp.

```rust
let query = SearchQuery::new(SearchMode::Fts, 10)
    .text("deployment")
    .valid_at(Timestamp::now()); // only facts valid right now
let results = engine.query(&query).await?;
```

The FTS/vector channels run under `t_expired IS NULL` only; the fused candidates are then read back ("hydration") in one backend query whose channel filter is narrowed to the query's valid time. The backend compiles the predicate (SQLite: SQL), never Rust code:

- A point query -- `valid_at`, else the instant the read is built, so future-dated facts stay hidden -- admits facts whose valid-time window contains that instant.
- A period query admits facts overlapping the half-open period `[start, end)`: `(t_valid IS NULL OR t_valid < end) AND (t_invalid IS NULL OR t_invalid > start)`.
- Facts with no valid-time bounds pass through unconditionally.
- Expired facts are excluded at the SQL level, in both the channels and hydration.

Because valid time still applies after the channels' top-k, the 3x overfetch in hybrid search compensates for candidates dropped at hydration (scope, expiry, valid time) and by the remaining post-filters (importance, pinned); a period query widens further (`rerank_depth` = 3x limit), but a matching fact ranked beyond that candidate pool can still be missed.

## Conflict Resolution and Bi-Temporal Expiry

When conflict resolution produces an `Update` or `Delete` decision, the engine sets both `t_expired` and `t_invalid` on the old fact. This marks the fact as both system-retired and real-world-invalidated:

```rust
// Internal: expire_and_invalidate sets both timestamps
"UPDATE facts SET t_expired = ?1, t_invalid = ?1
 WHERE id = ?2 AND t_expired IS NULL"
```

This distinguishes conflict-driven invalidation (both timestamps set) from prune-driven expiry (only `t_expired` set).

The model's `forget` retraction (#1023) sets both too, `t_expired` to `coalesce(t_expired, now)` and `t_invalid` to
`min(coalesce(t_invalid, now), now)`, and is told apart by its tombstone, which keeps the two prior values:
`memory-engine-cli unforget` writes them back exactly, so a fact pruned before it was forgotten stays expired.

## Use Cases

**Scheduling (future facts)**. A fact with `t_valid` in the future is invisible to present-time queries but appears when `valid_at` advances past the threshold:

```rust
let opts = AddFactOptions {
    t_valid: Some(Timestamp::now() + Duration::days(7)),
    ..Default::default()
};
engine.add_fact(
    &AddFactRequest {
        content: "new API version goes live next week".into(),
        fact_type: FactType::Semantic,
        opts: Some(opts),
        ..Default::default()
    },
    &embedder, None,
)?;
```

The scheduling API provides active retrieval of due facts without requiring a full query:

```rust
// Get root-scope facts whose t_valid has arrived.
// Pass a scope path (e.g. Some("user:alice")) to check child scopes;
// None resolves to the root scope only.
let due_facts = engine.list_due(Timestamp::now(), None)?;
for fact in &due_facts {
    println!("Now due: {}", fact.content);
}

// Scheduling hint: when should I poll again?
if let Some(next) = engine.next_due_time(None)? {
    println!("Next fact becomes due at: {}", next);
}
```

`list_due(now, scope)` returns active facts where `t_valid <= now` and `t_valid IS NOT NULL`, excluding bi-temporally invalidated facts (`t_invalid <= now`). On first return, each fact's `surfaced_at` column is stamped with the current time so callers can distinguish newly-due facts from previously-surfaced ones. `next_due_time(scope)` returns the earliest `t_valid` among facts where `t_valid > now`, allowing the consumer to schedule its next poll without busy-waiting. Both methods resolve `None` to the root scope only — pass an explicit scope path to include child scopes.

**Historical queries**. Query what the agent knew at a past point in time by setting `valid_at` to a historical timestamp.

**Bounded validity**. Facts with both `t_valid` and `t_invalid` model time-bounded truths -- meeting schedules, temporary policies, seasonal patterns.
