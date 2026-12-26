# Adding Facts

Facts are the internalized knowledge in memory-engine. While events are the raw audit trail, facts are what the agent actually knows -- searchable, embeddable, temporally bounded, and organized in a knowledge graph.

## Fact types

Every fact has a `FactType` drawn from the CoALA taxonomy:

```rust
pub enum FactType {
    Episodic,    // What happened: specific events, experiences, observations
    Semantic,    // General knowledge: definitions, relationships, stable truths
    Procedural,  // How-to knowledge: workflows, recipes, tool usage patterns
}
```

**Episodic** facts capture concrete occurrences ("User deployed v2.1 on 2025-03-01"). They tend to decay faster and are good candidates for pruning.

**Semantic** facts capture stable knowledge ("Rust uses RAII for memory management"). They persist longer and form the backbone of the agent's world model.

**Procedural** facts capture processes ("To deploy, run `make release` then `kubectl apply`"). They are high-value and decay slowly.

## The `add_fact` method

`add_fact` takes an `AddFactRequest` struct that bundles the fact's content, type, provenance, scope, and options:

```rust
pub async fn add_fact(
    &self,
    req: &AddFactRequest,
    embedder: Arc<dyn EmbeddingProvider>,
    classifier: Option<Arc<dyn PersistenceClassifier>>,
) -> Result<i64>
```

```rust
pub struct AddFactRequest {
    pub content: String,
    pub fact_type: FactType,
    pub source_event_id: Option<i64>,
    pub scope: Option<String>,
    pub opts: Option<AddFactOptions>,
}
```

| Field             | Description                                                                                           |
| ----------------- | ----------------------------------------------------------------------------------------------------- |
| `content`         | The textual content of the fact.                                                                      |
| `fact_type`       | `Episodic`, `Semantic`, or `Procedural`.                                                              |
| `source_event_id` | Optional link back to the originating event for provenance.                                           |
| `scope`           | Optional hierarchical scope path (e.g., `"user:michael/project:demo"`). `None` means root scope.      |
| `opts`            | Optional `AddFactOptions` with overrides for base importance, metadata, temporal bounds, and pinning. |

The remaining parameters on `add_fact` itself:

| Parameter    | Description                                                             |
| ------------ | ----------------------------------------------------------------------- |
| `embedder`   | Implementation of `EmbeddingProvider` to compute the embedding vector.  |
| `classifier` | Optional `PersistenceClassifier` for auto-pinning. Pass `None` to skip. |

The method computes the embedding **before** acquiring the write lock. This means slow embedding calls (e.g., network API round-trips) do not block concurrent readers.

Returns the database-assigned fact ID.

## The `EmbeddingProvider` trait

Consumers must implement `EmbeddingProvider` to supply embeddings:

```rust
pub trait EmbeddingProvider: Send + Sync {
    fn embed(&self, text: &str) -> Result<Vec<f32>>;
    /// The embedding model's identity, checked against the store's (ADR 0015).
    fn fingerprint(&self) -> EmbeddingFingerprint;
    // embed_batch has a default that calls embed once per text
}
```

The returned vector must match the `embed_dim` configured when opening the engine. A dimension mismatch will return an error at insert time.

Here is a minimal example using a zero-vector embedder (useful for testing, not for production):

```rust
use std::sync::Arc;

use memory_engine::error::Result;
use memory_engine::traits::EmbeddingProvider;
use memory_engine::{AddFactRequest, EmbeddingFingerprint, FactType, MemoryEngine};

struct ZeroEmbedder {
    dim: usize,
}

impl EmbeddingProvider for ZeroEmbedder {
    fn embed(&self, _text: &str) -> Result<Vec<f32>> {
        Ok(vec![0.0; self.dim])
    }

    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", self.dim)
    }
}

let dim = 384;
let engine = MemoryEngine::builder(dim).build()?;
let embedder: Arc<dyn EmbeddingProvider> = Arc::new(ZeroEmbedder { dim });

let request = AddFactRequest {
    content: "Rust guarantees memory safety without a garbage collector".into(),
    fact_type: FactType::Semantic,
    source_event_id: None,
    scope: None,
    opts: None,
};
let fact_id = engine
    .add_fact(&request, Arc::clone(&embedder), None) // no auto-pin classifier
    .await?;
```

## `AddFactOptions`

Override defaults by passing `AddFactOptions`:

```rust
pub struct AddFactOptions {
    pub base_importance: Option<f64>,
    pub metadata: Option<serde_json::Value>,
    pub t_valid: Option<Timestamp>,
    pub t_invalid: Option<Timestamp>,
    pub pinned: Option<bool>,
    // Set by bootstrap, to backdate historical facts:
    pub t_created: Option<Timestamp>,
    pub last_accessed: Option<Timestamp>,
}
```

All fields are `Option` and default to `None`. When `None`:

- `base_importance` defaults to `0.5`
- `metadata` defaults to `{}`
- `t_valid` and `t_invalid` are unset (the fact is valid for all time)
- `pinned` uses the classifier's decision (or `false` if no classifier is provided). Setting `pinned: Some(true)` overrides the classifier.

Example with overrides:

```rust
use memory_engine::types::{AddFactOptions, Timestamp};

let opts = AddFactOptions {
    base_importance: Some(0.9),
    metadata: Some(serde_json::json!({
        "source": "deployment-pipeline",
        "confidence": 0.95
    })),
    t_valid: Some(Timestamp::now()),
    t_invalid: None, // no expiration
    ..Default::default()
};

let request = AddFactRequest {
    content: "Production API latency is 42ms p99".into(),
    fact_type: FactType::Episodic,
    source_event_id: None,
    scope: Some("team:backend/service:api".into()),
    opts: Some(opts),
};
let id = engine
    .add_fact(&request, Arc::clone(&embedder), None)
    .await?;
```

## Bi-temporal timestamps

Facts carry four timestamps. Two are set by the consumer, two are managed by the engine:

| Timestamp   | Set by                          | Meaning                                                                |
| ----------- | ------------------------------- | ---------------------------------------------------------------------- |
| `t_valid`   | Consumer (via `AddFactOptions`) | When the fact became true in the real world.                           |
| `t_invalid` | Consumer (via `AddFactOptions`) | When the fact stopped being true in the real world.                    |
| `t_created` | Engine                          | When the fact was inserted into the database.                          |
| `t_expired` | Engine                          | When the fact was soft-deleted (by pruning or conflict resolution). |

The `t_valid`/`t_invalid` pair represents _validity time_ -- when the fact holds in reality. The `t_created`/`t_expired` pair represents _transaction time_ -- when the database knew about the fact. This bi-temporal model lets you query "what did the agent know at time T?" separately from "what was true at time T?".

## Hierarchical scoping

The `scope` parameter accepts slash-separated paths like `"user:michael/project:demo"`. The engine resolves these paths into an internal scope tree, creating intermediate nodes as needed.

Scoping enables:

- Isolating facts per user, project, or session
- Querying facts with inheritance (a child scope sees its ancestors' facts)
- Different prune policies per scope

When `scope` is `None`, the fact is placed at the root scope (ID 1), which is visible to all scope queries.

```rust
// Facts at different scopes
for (scope, content) in [
    (None, "Global preference"),
    (Some("user:michael"), "Michael's preference"),
    (Some("user:michael/project:demo"), "Project-specific config"),
] {
    let request = AddFactRequest {
        content: content.into(),
        fact_type: FactType::Semantic,
        source_event_id: None,
        scope: scope.map(Into::into),
        opts: None,
    };
    engine
        .add_fact(&request, Arc::clone(&embedder), None)
        .await?;
}
```
