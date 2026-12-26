# Quickstart

A minimal end-to-end example: open an engine, ingest an event, add a fact, and query it.

## 1. Implement EmbeddingProvider

The engine has no built-in embedding model. You provide one via the `EmbeddingProvider` trait:

```rust
use memory_engine::{EmbeddingFingerprint, EmbeddingProvider, MemoryError};

struct DummyEmbedder;

impl EmbeddingProvider for DummyEmbedder {
    fn embed(&self, _text: &str) -> Result<Vec<f32>, MemoryError> {
        // Replace with your embedding model (e.g., ONNX Runtime, API call)
        Ok(vec![0.0; 384])
    }

    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", 384)
    }
}
```

The dimension (384 here) must match what you pass to `MemoryEngine::builder()`.

## 2. Open an Engine

```rust
use std::path::PathBuf;

use memory_engine::MemoryEngine;

// File-backed (for production)
let on_disk = MemoryEngine::builder(384)
    .path(PathBuf::from("my_agent.db"))
    .build()?;

// In-memory (for testing), used below
let engine = MemoryEngine::builder(384).build()?;
```

`MemoryEngine` is `Send + Sync` — wrap in `Arc` to share across threads.

## 3. Ingest an Event

Events form the append-only audit log:

```rust
use memory_engine::types::{EventType, NewEvent, Timestamp};

let event = NewEvent {
    timestamp: Timestamp::now(),
    event_type: EventType::Interaction,
    payload: serde_json::json!({"user": "alice", "message": "What is Rust?"}),
    source: "chat".into(),
    session_id: Some("session-1".into()),
    scope_id: 1, // root scope
    origin_node_id: "local".into(),
    sequence_id: 0,
    created_at: None,
};
let event_id = engine.ingest(&event).await?;
```

## 4. Add a Fact

Facts are derived knowledge the agent has internalized:

```rust
use std::sync::Arc;

use memory_engine::{AddFactRequest, FactType};

let embedder: Arc<dyn EmbeddingProvider> = Arc::new(DummyEmbedder);
let request = AddFactRequest {
    content: "Rust is a systems programming language focused on safety and performance".into(),
    fact_type: FactType::Semantic,
    source_event_id: Some(event_id),
    scope: None,
    opts: None,
};
let fact_id = engine
    .add_fact(&request, Arc::clone(&embedder), None) // no auto-pin classifier
    .await?;
```

## 5. Query

```rust
use memory_engine::search::{SearchMode, SearchQuery};

let query = SearchQuery::new(SearchMode::Hybrid, 5)
    .text("systems programming safety")
    .embedding(embedder.embed("systems programming safety")?);
let results = engine.query(&query).await?;

for r in &results {
    println!("[{:.3}] {}", r.score, r.fact.content);
}
```

Hybrid mode combines FTS5 (keyword) and vector (semantic) results via Reciprocal Rank Fusion.

## Next Steps

- [Core Concepts](core-concepts.md) — events vs facts, bi-temporal model, trait system
- [Adding Facts](../usage/adding-facts.md) — scopes, options, temporal bounds
- [Querying Memory](../usage/querying-memory.md) — search modes, filters, scoped queries
