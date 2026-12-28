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

## Valid Time: Consumer-Set

Valid time represents when a fact holds in the real world. Both fields are optional -- a fact with no valid-time bounds is considered always-valid (within its system-time window).

Set valid time through `AddFactOptions`:

```rust
use std::sync::Arc;

use memory_engine::types::{AddFactOptions, Duration, Timestamp};
use memory_engine::{AddFactRequest, FactType};

let now = Timestamp::now();
let opts = AddFactOptions {
    t_valid: Some(now - Duration::hours(1)), // became true 1 hour ago
    t_invalid: Some(now + Duration::hours(24)), // stops being true in 24 hours
    ..Default::default()
};

let request = AddFactRequest {
    content: "deployment freeze until tomorrow".into(),
    fact_type: FactType::Semantic,
    source_event_id: None,
    scope: None,
    opts: Some(opts),
};
let id = engine
    .add_fact(&request, Arc::clone(&embedder), None)
    .await?;
```

## Temporal Queries

The `SearchQuery` struct has a `valid_at` filter. When set, results are restricted to facts whose valid-time window contains the query timestamp.

```rust
let query = SearchQuery::new(SearchMode::Fts, 10)
    .text("deployment")
    .valid_at(Timestamp::now()); // only facts valid right now
let results = engine.query(&query).await?;
```

The FTS and vector channels apply valid time before they keep their best candidates, so facts that are not valid take no place in the results. The backend compiles the predicate (SQLite: SQL), never Rust code:

- A point query -- `valid_at`, else the instant the channels start, so future-dated facts stay hidden -- admits facts whose valid-time window contains that instant.
- A period query admits facts overlapping the half-open period `[start, end)`: `(t_valid IS NULL OR t_valid < end) AND (t_invalid IS NULL OR t_invalid > start)`.
- Facts with no valid-time bounds pass through unconditionally.
- Expired facts are excluded at the SQL level, in both the channels and hydration.

The candidates are then read back ("hydration") under the same filter, with the default instant read again: a fact whose valid time ends during the wait for the query's embedding is not served, and one that starts to be valid during that wait is missed by that search.

## Conflict Resolution and Bi-Temporal Expiry

When conflict resolution produces an `Update` or `Delete` decision, the engine sets both `t_expired` and `t_invalid` on the old fact. This marks the fact as both system-retired and real-world-invalidated:

```sql
UPDATE facts SET t_expired = ?1, t_invalid = ?1
 WHERE id = ?2 AND t_expired IS NULL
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
let request = AddFactRequest {
    content: "new API version goes live next week".into(),
    fact_type: FactType::Semantic,
    source_event_id: None,
    scope: None,
    opts: Some(opts),
};
engine
    .add_fact(&request, Arc::clone(&embedder), None)
    .await?;
```

The scheduling API provides active retrieval of due facts without requiring a full query:

```rust
// Get the root scope's reminders whose t_valid has arrived.
// Pass a scope path (e.g. Some("user:alice")) to check child scopes;
// None resolves to the root scope only.
let due_facts = engine.list_due(Timestamp::now(), None).await?;
for fact in &due_facts {
    println!("Now due: {}", fact.content);
}

// Scheduling hint: when should I poll again?
if let Some(next) = engine.next_due_time(None).await? {
    println!("Next fact becomes due at: {next}");
}
```

`list_due(now, scope)` returns active facts where `t_created < t_valid <= now`, excluding bi-temporally invalidated facts (`t_invalid <= now`): the date has come, and was still ahead when the fact was recorded. A fact whose date was not ahead when it was recorded is no reminder: that is so of every captured or imported memory. Those never surfaced come first, the oldest first; then the others, the latest first. On first return, each fact's `surfaced_at` column is stamped with the current time so callers can distinguish newly-due facts from previously-surfaced ones. `next_due_time(scope)` returns the earliest `t_valid > now` among the same kind of facts, one that is invalid before its date left out, allowing the consumer to schedule its next poll without busy-waiting. Both methods resolve `None` to the root scope only — pass an explicit scope path to include child scopes.

**Historical queries**. Query what the agent knew at a past point in time by setting `valid_at` to a historical timestamp.

**Bounded validity**. Facts with both `t_valid` and `t_invalid` model time-bounded truths -- meeting schedules, temporary policies, seasonal patterns.
