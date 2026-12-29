# memory-engine

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE-MIT)
[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org)

Embedded memory engine for autonomous AI agents.

Provides 5 core primitives for agent long-term memory:

| Primitive       | Description                                              |
| --------------- | -------------------------------------------------------- |
| **Ingest**      | Append events to an immutable log (source of truth)      |
| **Query**       | Hybrid retrieval (FTS5 + vector + graph) with filters    |
| **Consolidate** | Merge, cluster, and integrate memories (dream cycle)     |
| **Prune**       | Decay, expire, and archive stale facts                   |
| **Resolve**     | Bi-temporal conflict arbitration for contradicting facts |

Built on SQLite (WAL mode) with zero network or LLM dependencies in the core crate.
Consumers bring their own embedding model, summarizer, and conflict resolver via traits.

Part of a [four-layer cognitive architecture](https://dutiona.github.io/papers/missing-knowledge-layer/) research project. Companion to [knowledge-base](https://github.com/dutiona/knowledge-base) (Python MCP server, Knowledge layer).

## Quick Example

```rust
use std::sync::Arc;

use memory_engine::search::{SearchMode, SearchQuery};
use memory_engine::{
    AddFactRequest, EmbeddingFingerprint, EmbeddingProvider, FactType, MemoryEngine, MemoryError,
};

// Consumers implement EmbeddingProvider with their model of choice
struct DummyEmbedder;

impl EmbeddingProvider for DummyEmbedder {
    fn embed(&self, _text: &str) -> Result<Vec<f32>, MemoryError> {
        Ok(vec![0.0; 384]) // replace with real embeddings
    }

    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", 384)
    }
}

#[tokio::main]
async fn main() -> Result<(), MemoryError> {
    let engine = MemoryEngine::builder(384).build()?;
    let embedder: Arc<dyn EmbeddingProvider> = Arc::new(DummyEmbedder);

    // Add a fact (embedding computed automatically)
    let request = AddFactRequest {
        content: "Rust's ownership model prevents data races at compile time".into(),
        fact_type: FactType::Semantic,
        source_event_id: None,
        scope: None,
        opts: None,
    };
    engine
        .add_fact(&request, Arc::clone(&embedder), None) // no persistence classifier
        .await?;

    // Query with hybrid search
    let query = SearchQuery::new(SearchMode::Hybrid, 5)
        .text("ownership data races")
        .embedding(embedder.embed("ownership data races")?);
    for r in engine.query(&query).await? {
        println!("[{:.3}] {}", r.score, r.fact.content);
    }
    Ok(())
}
```

## Key Features

- **Hybrid search** — FTS5 (BM25) + vector (cosine) merged via Reciprocal Rank Fusion
- **ANN search** — HNSW index behind `ann` feature flag, with `VectorSearchStrategy` trait for pluggable backends
- **Bi-temporal facts** — 4 timestamps per fact: system time (created/expired) + real-world validity
- **Event sourcing** — append-only log enables replay, audit, and storage migration
- **Trait-based extensibility** — `EmbeddingProvider`, `SummaryGenerator`, `ConflictArbiter`, `PersistenceClassifier`, `Reranker`
- **Hierarchical scoping** — isolate facts by context (e.g., `"user:alice/project:demo"`)
- **Pinned facts** — exempt critical facts from decay and deduplication
- **4-tier resume** — `resume_context()` bootstraps agent sessions with graduated detail levels
- **Introspection** — `explain_fact()`, `replay_events()`, `statistics()`, import/export (JSON + SQLite, gzip/zstd compression)
- **MCP server** — `memory-engine-mcp` serves the model four tools, `recall`, `remember`, `forget` and `set_level`, over authenticated HTTP and files memory under a machine-independent project key, receives each Claude Code session's events on `POST /lifecycle/events`, and imports a machine's copied history on `POST /backfill/uploads`; maintenance runs through `memory-engine-cli`
- **CLI inspector** — `memory-engine-cli` for terminal-based inspection and debugging
- **Thread-safe** — `Send + Sync` via connection pool and `RwLock` caches
- **Zero external services** — SQLite bundled, pure Rust vector search

<details>
<summary>Architecture</summary>

```
Consumer (AI agent, CLI tool, MCP server)
    │
    ▼
┌──────────────────────────────────────┐
│           MemoryEngine               │
│  ingest · add_fact · query           │
│  consolidate · prune · resolve       │
│  resume_context · scoped queries     │
│  explain_fact · statistics           │
├──────────────────────────────────────┤
│  Search                              │
│  ├─ FTS5 (BM25)                      │
│  ├─ Vector (cosine, brute-force)     │
│  ├─ HNSW ANN (feature: ann)         │
│  └─ Hybrid (RRF, k=60)              │
├──────────────────────────────────────┤
│  Storage                             │
│  ├─ SQLite WAL (events, facts, FTS)  │
│  └─ Petgraph (in-memory graph)       │
├──────────────────────────────────────┤
│  Traits (consumer-provided)          │
│  ├─ EmbeddingProvider                │
│  ├─ SummaryGenerator                 │
│  ├─ ConflictArbiter                  │
│  ├─ PersistenceClassifier            │
│  └─ Reranker                         │
├──────────────────────────────────────┤
│  Tooling                             │
│  ├─ memory-engine-mcp (MCP server)   │
│  └─ memory-engine-cli (inspector)    │
└──────────────────────────────────────┘
```

</details>

## Documentation

- [API reference](docs/reference/api.md) (`cargo doc --no-deps -p memory-engine --all-features --open` for the full rustdoc)
- [Design & research basis](docs/design/research-basis.md)
- [Architecture Decision Records](docs/design/adr/)

## Installation

Add to your `Cargo.toml`:

```toml
[dependencies]
memory-engine = { git = "https://github.com/dutiona/memory-engine" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] } # the engine's methods are async
```

For HNSW approximate nearest neighbor search:

```toml
[dependencies]
memory-engine = { git = "https://github.com/dutiona/memory-engine", features = ["ann"] }
```

HNSW is faster on a large store and can miss some of the nearest facts, more so when many facts are near duplicates. See [Lost recall](docs/advanced/hybrid-search.md#lost-recall) before you enable it.

**Requirements:** Rust 1.89+ (edition 2024). No external services needed.

To run the MCP server as a container, see [Server image](docs/getting-started/installation.md#server-image).

To capture Claude Code sessions into a memory-engine server, install the [Claude Code plugin](plugins/memory-engine/README.md): `/plugin install memory-engine --marketplace dutiona/memory-engine`.

## Import Your Past Sessions

Already using Claude Code? Its session logs can fill your store. First see what would be kept, with secrets redacted;
nothing is written. Then import, with an embedding model of yours:

```sh
cargo install --git https://github.com/dutiona/memory-engine memory-engine-cli
memory-engine-cli --db memory.db bootstrap --jsonl-dir ~/.claude/projects --dry-run
memory-engine-cli --db memory.db bootstrap --jsonl-dir ~/.claude/projects --create --embed-dim 768 \
  --embed-url http://localhost:11434/v1/embeddings --embed-model nomic-embed-text
```

If you run a memory-engine server, send them to it instead, each log to the project it came from:

```sh
memory-engine-cli bootstrap --jsonl-dir ~/.claude/projects --server-url https://memory.example.net --dry-run
memory-engine-cli bootstrap --jsonl-dir ~/.claude/projects --server-url https://memory.example.net
```

[Importing your session logs](docs/usage/bootstrapping-sessions.md) says what to look at in the preview, and how to
search, update or take back the import.

## Workspace Crates

| Crate               | Purpose                                          |
| ------------------- | ------------------------------------------------ |
| `memory-engine`     | Core library (5 primitives, traits, storage)     |
| `memory-engine-mcp` | MCP server (`recall`, `remember`, `forget`, `set_level`; session events on `POST /lifecycle/events`; backfill uploads on `POST /backfill/uploads`) |
| `memory-engine-cli` | Terminal inspector and maintenance (query, explain, dump, stats, prune) |
| `memory-engine-plugin-export` | Exports a claude-mem or claude-memory plugin store, one file per project, for `POST /backfill/uploads` |

## Current Status

**Phase 4b complete** (486 tests, ~25K lines Rust). Through 7 phases of development:

| Phase  | Focus                                      | Status                                  |
| ------ | ------------------------------------------ | --------------------------------------- |
| **1**  | Ingest → Query loop                        | Done                                    |
| **2**  | Graph, consolidation, forgetting, conflict | Done                                    |
| **3**  | Hardening & concurrency                    | Done                                    |
| **3a** | ANN search (HNSW)                          | Done                                    |
| **3b** | Temporal memory & agent lifecycle          | Done                                    |
| **4a** | Introspection & data (import/export)       | Done                                    |
| **4b** | MCP server & CLI inspector                 | Done                                    |
| **5**  | Cognitive pipelines (DreamCycle)           | Design complete, implementation pending |

## Research Foundation

Built on analysis of 15 papers (9 core + 6 context adaptation) including CoALA, Graphiti, Mem0, A-Mem, ACE, AWM, Reflexion, GEPA, and APC.
See [research basis](docs/design/research-basis.md) and [ADRs](docs/design/adr/) for the full rationale.

## License

Licensed under either of:

- [MIT license](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
