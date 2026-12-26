//! The Rust examples of the README and of the guides, compiled and mostly run (#1299, #1179): each
//! page's example must be the code of this file, so an API change that breaks one fails here.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)
#![allow(
    unused_variables,
    clippy::items_after_statements,
    clippy::no_effect_underscore_binding
)] // as the guides read best

mod readme {
    use std::sync::Arc;

    use memory_engine::search::{SearchMode, SearchQuery};
    use memory_engine::{
        AddFactRequest, EmbeddingFingerprint, EmbeddingProvider, FactType, MemoryEngine,
        MemoryError,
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
    pub async fn main() -> Result<(), MemoryError> {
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
}

/// The examples that write files name them relative to the working directory, which is the process's:
/// one directory for every test, so none moves another's.
fn in_a_scratch_directory() {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let home = tempfile::tempdir().unwrap();
        std::env::set_current_dir(&home).unwrap();
        home
    });
}

#[test]
fn the_readme_example_runs() {
    readme::main().unwrap();
}

mod quickstart {
    use memory_engine::{EmbeddingFingerprint, EmbeddingProvider, MemoryError};

    pub struct DummyEmbedder;

    impl EmbeddingProvider for DummyEmbedder {
        fn embed(&self, _text: &str) -> Result<Vec<f32>, MemoryError> {
            // Replace with your embedding model (e.g., ONNX Runtime, API call)
            Ok(vec![0.0; 384])
        }

        fn fingerprint(&self) -> EmbeddingFingerprint {
            EmbeddingFingerprint::new("mock", "test", 384)
        }
    }
}

#[tokio::test]
async fn the_quickstart_runs() -> Result<(), memory_engine::MemoryError> {
    use memory_engine::EmbeddingProvider;
    use quickstart::DummyEmbedder;

    in_a_scratch_directory();
    use std::path::PathBuf;

    use memory_engine::MemoryEngine;

    // File-backed (for production)
    let on_disk = MemoryEngine::builder(384)
        .path(PathBuf::from("my_agent.db"))
        .build()?;

    // In-memory (for testing), used below
    let engine = MemoryEngine::builder(384).build()?;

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

    use memory_engine::search::{SearchMode, SearchQuery};

    let query = SearchQuery::new(SearchMode::Hybrid, 5)
        .text("systems programming safety")
        .embedding(embedder.embed("systems programming safety")?);
    let results = engine.query(&query).await?;

    for r in &results {
        println!("[{:.3}] {}", r.score, r.fact.content);
    }
    assert_eq!(results.len(), 1);
    Ok(())
}

#[tokio::test]
async fn the_adding_facts_guide_runs() -> Result<(), memory_engine::MemoryError> {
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
    Ok(())
}

#[tokio::test]
async fn the_recording_events_guide_runs() -> Result<(), memory_engine::MemoryError> {
    use memory_engine::EmbeddingProvider;

    let embedder: Arc<dyn EmbeddingProvider> = Arc::new(quickstart::DummyEmbedder);
    use memory_engine::types::Timestamp;
    use memory_engine::{EventType, MemoryEngine, NewEvent};

    let engine = MemoryEngine::builder(384).build()?;

    let event = NewEvent {
        timestamp: Timestamp::now(),
        event_type: EventType::Interaction,
        payload: serde_json::json!({
            "role": "user",
            "content": "What is the capital of France?"
        }),
        source: "chat-agent".into(),
        session_id: Some("sess-abc123".into()),
        scope_id: 1,
        origin_node_id: "local".into(),
        sequence_id: 0,
        created_at: None,
    };

    let event_id: i64 = engine.ingest(&event).await?;

    use std::sync::Arc;

    use memory_engine::{AddFactRequest, FactType};

    let event_id = engine.ingest(&event).await?;

    // Later, extract a fact from this event, with your EmbeddingProvider in an Arc
    let request = AddFactRequest {
        content: "The capital of France is Paris".into(),
        fact_type: FactType::Semantic,
        source_event_id: Some(event_id),
        scope: None,
        opts: None,
    };
    engine
        .add_fact(&request, Arc::clone(&embedder), None)
        .await?;
    Ok(())
}

#[tokio::test]
async fn the_bi_temporal_guide_runs() -> Result<(), memory_engine::MemoryError> {
    use memory_engine::search::{SearchMode, SearchQuery};
    use memory_engine::{EmbeddingProvider, MemoryEngine};

    let engine = MemoryEngine::builder(384).build()?;
    let embedder: Arc<dyn EmbeddingProvider> = Arc::new(quickstart::DummyEmbedder);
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

    let query = SearchQuery::new(SearchMode::Fts, 10)
        .text("deployment")
        .valid_at(Timestamp::now()); // only facts valid right now
    let results = engine.query(&query).await?;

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

    // Get root-scope facts whose t_valid has arrived.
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
    Ok(())
}

/// An engine with two facts of one session, the second one's ID, and the times around them.
async fn a_session() -> Result<
    (
        memory_engine::MemoryEngine,
        i64,
        [memory_engine::types::Timestamp; 2],
    ),
    memory_engine::MemoryError,
> {
    use std::sync::Arc;

    use memory_engine::types::{EventType, NewEvent, Timestamp};
    use memory_engine::{AddFactRequest, EmbeddingProvider, FactType, MemoryEngine};

    let engine = MemoryEngine::builder(384).build()?;
    let embedder: Arc<dyn EmbeddingProvider> = Arc::new(quickstart::DummyEmbedder);
    let start = Timestamp::now();
    let mut fact_id = 0;
    for content in ["one fact of the session", "another fact of it"] {
        let event = NewEvent {
            timestamp: start,
            event_type: EventType::Interaction,
            payload: serde_json::json!({}),
            source: "chat".into(),
            session_id: Some("session-abc-123".into()),
            scope_id: 1,
            origin_node_id: "local".into(),
            sequence_id: 0,
            created_at: None,
        };
        let request = AddFactRequest {
            content: content.into(),
            fact_type: FactType::Semantic,
            source_event_id: Some(engine.ingest(&event).await?),
            scope: Some("user:alice".into()),
            opts: None,
        };
        fact_id = engine
            .add_fact(&request, Arc::clone(&embedder), None)
            .await?;
    }
    let end = Timestamp::now();
    Ok((engine, fact_id, [start, end]))
}

#[tokio::test]
async fn the_graph_and_forgetting_guides_run() -> Result<(), memory_engine::MemoryError> {
    let (engine, fact_id, _) = a_session().await?;
    // Global lookup (backward-compatible):
    let new_edges = engine.link_session_facts("session-abc-123", None).await?;

    // Scope-aware lookup (multi-tenant safe):
    let new_edges = engine
        .link_session_facts("session-abc-123", Some("user:alice"))
        .await?;
    println!("Created {new_edges} co-session edges");

    let degree = engine.graph_degree(fact_id);
    println!("Fact {fact_id} has {degree} connections");

    let neighbors = engine.graph_neighbors(fact_id);
    for neighbor_id in &neighbors {
        let fact = engine.get_fact(*neighbor_id).await?;
        println!("  -> {}: {}", neighbor_id, fact.content);
    }

    let component = engine.graph_component(fact_id);
    println!("Component has {} facts", component.len());

    let (nodes, edges) = engine.graph_stats();
    println!("Graph: {nodes} nodes, {edges} edges");
    assert_eq!((nodes, edges), (2, 2));

    use std::collections::HashMap;

    use memory_engine::PrunePolicy;
    use memory_engine::types::FactType;

    let mut overrides = HashMap::new();
    overrides.insert(FactType::Episodic, 30.0); // 30-day half-life
    overrides.insert(FactType::Procedural, 365.0); // 1-year half-life

    let policy = PrunePolicy {
        half_life_overrides: overrides,
        ..PrunePolicy::default()
    };

    let policy = PrunePolicy {
        min_importance: 0.3,
        ..PrunePolicy::default()
    };
    let stats = engine.prune(&policy).await?;
    Ok(())
}

#[tokio::test]
async fn the_inspection_guide_runs() -> Result<(), memory_engine::MemoryError> {
    let (engine, fact_id, [start, end]) = a_session().await?;
    in_a_scratch_directory();
    let stats = engine.statistics().await?;
    println!("Active facts: {}", stats.facts.active);
    println!("Pinned facts: {}", stats.facts.pinned);
    println!("Due facts:    {}", stats.facts.due);
    println!(
        "Edges:        {}/{} active/total",
        stats.edges.active, stats.edges.total
    );
    println!("DB size:      {} bytes", stats.storage.main_db_bytes);

    use memory_engine::inspect::FactState;

    let explanation = engine.explain_fact(fact_id).await?;
    match &explanation.state {
        FactState::Active => println!("Alive and well"),
        FactState::Expired { reason } => println!("Expired: {reason:?}"),
        FactState::Pinned => println!("Pinned (never pruned)"),
        FactState::Due {
            t_valid,
            surfaced_at,
        } => {
            println!("Due since {t_valid}, surfaced_at={surfaced_at:?}");
        }
        FactState::Invalidated { t_invalid } => {
            println!("Invalidated at {t_invalid}");
        }
    }
    println!("Scope: {}", explanation.scope_path);
    println!("Graph degree: {}", explanation.graph_context.degree);

    let explanation = engine.explain_fact(fact_id).await?;
    if let Some(event) = &explanation.provenance.source_event {
        println!("Created from event {}: {:?}", event.id, event.event_type);
        println!("Payload: {}", event.payload);
    }

    let history = engine.fact_history(fact_id).await?;
    for entry in &history.timeline {
        println!("{}: {:?}", entry.timestamp, entry.kind);
    }
    // Output (sorted by timestamp):
    // 2026-03-01T10:00:00Z: BecameValid
    // 2026-03-01T12:00:00Z: Created
    // 2026-03-02T00:00:00Z: BecameInvalid

    use memory_engine::inspect::types::{ReplayFilter, ReplayOrder};

    // Replay events 10–50 with raw payloads (no upcasting).
    // `ReplayFilter` is `#[non_exhaustive]`, so construct via `default()` + fields.
    let mut filter = ReplayFilter::default();
    filter.id_range = Some((10, 50));
    let events = engine.replay_events(&filter).await?;

    // Replay by time window with upcasted payloads
    let mut filter = ReplayFilter::default();
    filter.since = Some(start);
    filter.until = Some(end);
    filter.upcast = true;
    filter.order = ReplayOrder::TimestampOrder;
    let events = engine.replay_events(&filter).await?;

    use memory_engine::inspect_types::DumpFormat;

    // JSON snapshot (works for both file-backed and in-memory)
    engine
        .dump_state(&DumpFormat::Json("snapshot.json".into()))
        .await?;

    // Gzip-compressed JSON (requires `compress-gzip` feature)
    engine
        .dump_state(&DumpFormat::JsonGzip("snapshot.json.gz".into()))
        .await?;

    // Zstd-compressed JSON (requires `compress-zstd` feature)
    engine
        .dump_state(&DumpFormat::JsonZstd("snapshot.json.zst".into()))
        .await?;

    // SQLite backup via VACUUM INTO (file-backed and in-memory)
    engine
        .dump_state(&DumpFormat::Sqlite("backup.db".into()))
        .await?;

    use std::path::Path;

    use memory_engine::engine::{EngineConfig, MemoryEngine};

    // Restore JSON snapshot into a new file-backed engine.
    // config.embed_dim must match the snapshot's embed_dim.
    let config = EngineConfig::new("restored.db".into(), 384);
    let restored = MemoryEngine::restore_json(Path::new("snapshot.json"), &config)?;

    // Restore into a new in-memory engine (auto-detects compression).
    let restored = MemoryEngine::restore_json_memory(Path::new("snapshot.json.gz"))?;

    // Restore from a SQLite backup (only accepts dump_sqlite() output).
    let config = EngineConfig::new("from_backup.db".into(), 384);
    let restored = MemoryEngine::restore_sqlite(Path::new("backup.db"), &config)?;

    // Inspect an existing engine.
    let stats = engine.statistics().await?;
    let explanation = engine.explain_fact(fact_id).await?;

    // Restore into a fresh in-memory engine: synchronous (auto-detects compression).
    let restored = MemoryEngine::restore_json_memory(Path::new("snapshot.json.gz"))?;
    Ok(())
}

/// The crates the outlines name and this workspace does not depend on.
mod reqwest {
    pub mod blocking {
        pub struct Client;
    }
}

/// An engine of 384 dimensions with one memory in a project of Alice's and one at her own level, the
/// ids of both scopes, and the embedder that wrote them.
async fn a_project() -> Result<
    (
        memory_engine::MemoryEngine,
        [i64; 2],
        std::sync::Arc<dyn memory_engine::EmbeddingProvider>,
    ),
    memory_engine::MemoryError,
> {
    use memory_engine::{AddFactRequest, EmbeddingProvider, FactType, MemoryEngine};

    let engine = MemoryEngine::builder(384).build()?;
    let embedder: std::sync::Arc<dyn EmbeddingProvider> =
        std::sync::Arc::new(quickstart::DummyEmbedder);
    for scope in ["user:alice/project:demo", "user:alice"] {
        let request = AddFactRequest {
            content: format!("config of {scope}"),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: Some(scope.into()),
            opts: None,
        };
        engine
            .add_fact(&request, std::sync::Arc::clone(&embedder), None)
            .await?;
    }
    let scopes = ["user:alice/project:demo", "user:alice"]
        .map(|scope| engine.resolve_scope_path(scope).unwrap());
    Ok((engine, scopes, embedder))
}

#[tokio::test]
async fn the_conflict_guide_runs() -> std::result::Result<(), memory_engine::MemoryError> {
    use std::sync::Arc;

    use memory_engine::{AddFactRequest, EmbeddingFingerprint, EmbeddingProvider, MemoryEngine};

    struct Four;

    impl EmbeddingProvider for Four {
        fn embed(&self, _text: &str) -> Result<Vec<f32>> {
            Ok(vec![0.1; 4])
        }

        fn fingerprint(&self) -> EmbeddingFingerprint {
            EmbeddingFingerprint::new("mock", "test", 4)
        }
    }

    let engine = MemoryEngine::builder(4).build()?;
    let request = AddFactRequest {
        content: "old content".into(),
        fact_type: FactType::Semantic,
        source_event_id: None,
        scope: None,
        opts: None,
    };
    let old_fact_id = engine.add_fact(&request, Arc::new(Four), None).await?;
    use memory_engine::error::Result;
    use memory_engine::traits::{ConflictArbiter, CrudDecision};
    use memory_engine::types::{Fact, FactType, NewFact};

    struct RecencyArbiter;

    impl ConflictArbiter for RecencyArbiter {
        fn arbitrate(&self, old_fact: &Fact, new_fact: &Fact) -> Result<CrudDecision> {
            // Newer fact wins -- update to replace the old one
            if new_fact.t_created > old_fact.t_created {
                Ok(CrudDecision::Update)
            } else {
                Ok(CrudDecision::Noop)
            }
        }
    }

    // Resolve: arbiter decides, engine executes
    let candidate = NewFact::builder("new content", vec![0.1; 4], FactType::Semantic).build();
    let result = engine
        .resolve_conflict(&RecencyArbiter, old_fact_id, &candidate)
        .await?;
    match result.decision {
        CrudDecision::Update => println!("replaced fact {}", result.old_fact_id),
        CrudDecision::Noop => println!("kept existing fact"),
        _ => {}
    }
    assert_eq!(result.decision, CrudDecision::Update);
    Ok(())
}

#[tokio::test]
async fn the_consolidation_and_dream_cycle_guides_run() -> Result<(), memory_engine::MemoryError> {
    use std::sync::Arc;

    use memory_engine::traits::{SummarizableContent, SummaryGenerator};
    use memory_engine::{ConsolidationConfig, DefaultDreamCycle};

    struct Joined;

    impl SummaryGenerator for Joined {
        fn summarize(
            &self,
            items: &[SummarizableContent<'_>],
        ) -> Result<String, memory_engine::MemoryError> {
            Ok(items.iter().map(|i| i.text).collect::<Vec<_>>().join(" + "))
        }
    }

    let (engine, [project_scope_id, user_scope_id], embedder) = a_project().await?;
    let generator: Arc<dyn SummaryGenerator> = Arc::new(Joined);
    let class = engine
        .visibility_class(project_scope_id, user_scope_id)
        .await?;
    let near = engine
        .near_pairs(class, &ConsolidationConfig::default())
        .await?;
    for pair in &near.pairs {
        println!("{} and {}: {:.2}", pair.older, pair.newer, pair.similarity);
    }
    let config = ConsolidationConfig::builder().dedup_threshold(0.92).build();
    // Both providers are shared: `consolidate` takes an `Arc<dyn SummaryGenerator>` and an `Arc<dyn EmbeddingProvider>`.
    let stats = engine
        .consolidate(Arc::clone(&generator), Arc::clone(&embedder), &config)
        .await?;
    println!(
        "deduped={}, clusters={}, global={}",
        stats.duplicates_removed, stats.clusters_created, stats.global_summaries
    );
    let class = engine
        .visibility_class(project_scope_id, user_scope_id)
        .await?;
    let unit = engine
        .run_unit_cycle(class, &DefaultDreamCycle::with_defaults())
        .await?;
    // ... show `unit.report()` to whoever decides ...
    let applied = engine.apply_unit_report(&unit).await?;
    Ok(())
}

#[allow(dead_code, clippy::unnecessary_literal_bound)] // as the guide reads best
mod extensibility {
    use std::sync::Arc;

    use memory_engine::EmbeddingProvider;
    use memory_engine::error::Result;
    use memory_engine::search::cosine_similarity;
    use memory_engine::traits::{ConflictArbiter, CrudDecision};
    use memory_engine::types::Fact;

    use super::reqwest;

    struct SemanticArbiter {
        embedder: Arc<dyn EmbeddingProvider>,
        similarity_threshold: f32,
    }

    impl ConflictArbiter for SemanticArbiter {
        fn arbitrate(&self, old_fact: &Fact, new_fact: &Fact) -> Result<CrudDecision> {
            let sim = cosine_similarity(&old_fact.embedding, &new_fact.embedding);
            if sim > self.similarity_threshold {
                // High similarity: treat as an update (newer replaces older)
                Ok(CrudDecision::Update)
            } else {
                // Low similarity: both facts coexist
                Ok(CrudDecision::Add)
            }
        }
    }

    use memory_engine::ClassifierInput;
    use memory_engine::traits::PersistenceClassifier;

    struct KeywordPinner {
        keywords: Vec<String>,
    }

    impl PersistenceClassifier for KeywordPinner {
        fn should_pin(&self, input: &ClassifierInput) -> bool {
            // Pin facts containing critical keywords
            self.keywords.iter().any(|kw| input.content.contains(kw))
        }
    }

    use memory_engine::search::SearchResult;
    use memory_engine::traits::Reranker;

    pub struct CrossEncoderReranker {
        pub client: reqwest::blocking::Client,
        pub model_url: String,
    }

    impl Reranker for CrossEncoderReranker {
        fn rerank(&self, query: &str, candidates: &[SearchResult]) -> Result<Vec<(usize, f64)>> {
            // Score each (query, document) pair with the cross-encoder
            let mut scored: Vec<(usize, f64)> = candidates
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let score = self.cross_encode(query, &r.fact.content)?;
                    Ok((i, score))
                })
                .collect::<Result<Vec<_>>>()?;

            // Sort by cross-encoder score descending
            scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

            Ok(scored)
        }

        fn name(&self) -> &str {
            "cross_encoder"
        }
    }

    impl CrossEncoderReranker {
        /// The call the guide leaves to its reader.
        #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
        const fn cross_encode(&self, _query: &str, _document: &str) -> Result<f64> {
            Ok(0.0)
        }
    }
}

#[tokio::test]
async fn the_extensibility_guide_runs() -> Result<(), memory_engine::MemoryError> {
    use extensibility::CrossEncoderReranker;
    use memory_engine::{MemoryEngine, PrunePolicy};

    let dim = 384;
    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("reranked.db");
    let [my_reranker, another_reranker] = [(), ()].map(|()| CrossEncoderReranker {
        client: reqwest::blocking::Client,
        model_url: String::new(),
    });
    // File-backed engine with reranker
    let engine = MemoryEngine::builder(dim)
        .path(&db_path)
        .reranker(Box::new(my_reranker))
        .build()?;

    // In-memory engine with reranker (for testing)
    let engine = MemoryEngine::builder(dim)
        .reranker(Box::new(another_reranker))
        .build()?;

    // Check active reranker
    assert_eq!(engine.reranker_name(), Some("cross_encoder"));
    use memory_engine::bootstrap::KeywordExtractor;

    let extractor = KeywordExtractor;
    // Bug + Success → Procedural fact at importance 0.7
    // Convention + any → Procedural fact at importance 0.8
    // Decision + any → Semantic fact at importance 0.6
    let policy = PrunePolicy {
        half_life_days: 90.0,
        min_importance: 0.2,
        recency_weight: 0.4,
        frequency_weight: 0.1,
        graph_degree_weight: 0.3,
        base_importance_weight: 0.2,
        ..PrunePolicy::default()
    };
    engine.prune(&policy).await?;
    Ok(())
}

#[tokio::test]
async fn the_search_guides_run() -> Result<(), memory_engine::MemoryError> {
    use memory_engine::FactType;

    let (engine, _, embedder) = a_project().await?;
    use memory_engine::search::{SearchMode, SearchQuery};

    let query = SearchQuery::new(SearchMode::Hybrid, 10)
        .text("memory safety")
        .embedding(embedder.embed("memory safety")?);
    let results = engine.query(&query).await?;

    for result in &results {
        println!(
            "[{:.4}] {:?} — {}",
            result.score, result.match_type, result.fact.content
        );
    }
    use memory_engine::types::Timestamp;

    let query = SearchQuery::new(SearchMode::Fts, 5)
        .text("API latency")
        .valid_at(Timestamp::now()); // only facts valid right now
    let results = engine.query(&query).await?;
    let query = SearchQuery::new(SearchMode::Fts, 10)
        .text("deploy")
        .fact_type(FactType::Procedural); // only how-to knowledge
    let results = engine.query(&query).await?;
    use memory_engine::types::ScopeQuery;

    // Facts at this scope, its ancestors and everything below it
    let query = SearchQuery::new(SearchMode::Fts, 10)
        .text("config")
        .scope(ScopeQuery::Inherited("user:michael/project:demo".into()));
    let results = engine.query(&query).await?;
    let query = SearchQuery::new(SearchMode::Hybrid, 10)
        .text("memory consolidation")
        .embedding(embedder.embed("memory consolidation")?)
        .rerank_depth(50); // reranker sees 50 candidates, output truncated to 10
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
    in_a_scratch_directory();
    use memory_engine::MemoryEngine;
    use memory_engine::search::SearchConfig;

    let engine = MemoryEngine::builder(384)
        .path("memory.db")
        .search_config(SearchConfig {
            ann_threshold: 10_000, // use HNSW when >= 10K active facts
        })
        .build()?;
    Ok(())
}

mod migration {
    use memory_engine::MemoryEngine;

    #[tokio::main]
    pub async fn main() -> Result<(), memory_engine::MemoryError> {
        let mut engine = MemoryEngine::builder(384).build()?; // construction is synchronous
        // ... await the engine's runtime methods (add_fact, query, …) ...
        engine.close().await?; // close is async — it flushes the sidecar snapshot
        Ok(())
    }
}

#[test]
fn the_builder_guide_runs() -> Result<(), memory_engine::MemoryError> {
    migration::main()?;
    in_a_scratch_directory();
    drop(
        memory_engine::MemoryEngine::builder(384)
            .path("agent.db")
            .build()?,
    );
    use memory_engine::MemoryEngine;

    // In-memory (the common path):
    let engine = MemoryEngine::builder(384).build()?;

    // File-backed, read-only, custom pool:
    let engine = MemoryEngine::builder(384)
        .path("agent.db")
        .read_only(true)
        .read_pool_size(2)
        .build()?;
    let (path, dim) = ("agent.db".into(), 384);
    use memory_engine::EngineConfig;

    // Before:  let mut c = EngineConfig::new(path, dim); c.read_only = true;
    // After:
    let config = EngineConfig::new(path, dim).with_read_only(true);
    Ok(())
}

#[allow(dead_code)] // compiled only: its body is the reader's
mod bootstrapping {
    use super::reqwest;

    use memory_engine::bootstrap::{
        CandidateEpisode, ExtractedFact, SessionExtractor, SessionOutcome,
    };
    use memory_engine::error::Result;

    struct LlmExtractor {
        client: reqwest::blocking::Client,
        api_key: String,
    }

    impl SessionExtractor for LlmExtractor {
        fn extract(
            &self,
            episode: &CandidateEpisode,
            outcome: &SessionOutcome,
        ) -> Result<Vec<ExtractedFact>> {
            // Build a prompt from episode.turns, episode.category,
            // and the session outcome, then call your LLM API.
            // Return one or more ExtractedFact with content, fact_type,
            // importance, category, and metadata.
            todo!("call LLM")
        }
    }
}

#[tokio::test]
async fn the_bootstrapping_guide_runs() -> Result<(), memory_engine::MemoryError> {
    use quickstart::DummyEmbedder as MyEmbedder;

    in_a_scratch_directory();
    std::fs::write("session.jsonl", "")?;
    std::fs::create_dir_all("sessions")?;
    use std::io::Cursor;
    use std::sync::Arc;

    use memory_engine::bootstrap::{BootstrapConfig, KeywordExtractor};
    use memory_engine::{EmbeddingProvider, MemoryEngine};

    let engine = MemoryEngine::builder(384).build()?;
    let embedder: Arc<dyn EmbeddingProvider> = Arc::new(MyEmbedder); // your model
    let config = BootstrapConfig::default();

    // Bootstrap a single session log, such as a copy of ~/.claude/projects/<project>/<session>.jsonl
    let jsonl_data = std::fs::read("session.jsonl")?;
    let report = engine
        .bootstrap_session(
            Cursor::new(jsonl_data),
            Arc::clone(&embedder),
            Arc::new(KeywordExtractor),
            &config,
            None, // no auto-pin classifier
        )
        .await?;

    println!(
        "Processed {} sessions, created {} facts",
        report.sessions_processed, report.facts_created
    );
    use std::path::Path;

    let report = engine
        .bootstrap_directory(
            Path::new("sessions"),
            Arc::clone(&embedder),
            Arc::new(KeywordExtractor),
            &config,
            None,
        )
        .await?;
    {
        use memory_engine::bootstrap::BootstrapConfig;

        let config = BootstrapConfig {
            scope: Some("project:my-app".into()),
            max_turns: 100,
            ..Default::default()
        };
    }
    Ok(())
}

/// Code without its layout: no white space, no trailing comma, no visibility, which only this file
/// needs.
fn bare(code: &str) -> String {
    let mut bare: String = code.replace("pub ", "").split_whitespace().collect();
    for close in [")", "]", "}"] {
        bare = bare.replace(&format!(",{close}"), close);
    }
    bare
}

/// The blocks that are not an example a reader can run, each with the reason.
const NOT_COMPILED: [(&str, &str); 7] = [
    ("fn ebbinghaus_decay", "the inside of the decay prune"),
    (
        "for &fact_id in &to_expire",
        "the inside of the decay prune",
    ),
    ("// dedup.rs", "the inside of dedup, simplified"),
    (
        "// me_consolidate::consolidate",
        "the inside of a consolidation",
    ),
    ("let effective_target", "the inside of a search"),
    (
        "struct OnnxEmbedder",
        "an outline: the model call is left out",
    ),
    (
        "struct LlmSummarizer",
        "an outline: the model call is left out",
    ),
];

#[test]
fn every_example_of_the_pages_is_this_files_code() {
    let here = bare(include_str!("doc_examples_test.rs"));
    for (page, text) in [
        ("README.md", include_str!("../README.md")),
        (
            "quickstart.md",
            include_str!("../docs/getting-started/quickstart.md"),
        ),
        (
            "adding-facts.md",
            include_str!("../docs/usage/adding-facts.md"),
        ),
        (
            "recording-events.md",
            include_str!("../docs/usage/recording-events.md"),
        ),
        (
            "bi-temporal-semantics.md",
            include_str!("../docs/advanced/bi-temporal-semantics.md"),
        ),
        (
            "forgetting.md",
            include_str!("../docs/advanced/forgetting.md"),
        ),
        (
            "graph-relationships.md",
            include_str!("../docs/usage/graph-relationships.md"),
        ),
        ("inspection.md", include_str!("../docs/usage/inspection.md")),
        (
            "conflict-resolution.md",
            include_str!("../docs/advanced/conflict-resolution.md"),
        ),
        (
            "consolidation.md",
            include_str!("../docs/advanced/consolidation.md"),
        ),
        (
            "dream-cycle.md",
            include_str!("../docs/advanced/dream-cycle.md"),
        ),
        (
            "extensibility.md",
            include_str!("../docs/advanced/extensibility.md"),
        ),
        (
            "hybrid-search.md",
            include_str!("../docs/advanced/hybrid-search.md"),
        ),
        (
            "migration-builder.md",
            include_str!("../docs/advanced/migration-builder.md"),
        ),
        (
            "bootstrapping-sessions.md",
            include_str!("../docs/usage/bootstrapping-sessions.md"),
        ),
        (
            "querying-memory.md",
            include_str!("../docs/usage/querying-memory.md"),
        ),
    ] {
        let mut examples = 0;
        for block in text.split("```rust\n").skip(1) {
            let code = block.split("\n```").next().unwrap();
            // A type or a signature quoted from the crate: `api_doc_parity` compares it with the code.
            if code.starts_with("pub ") || code.starts_with("#[non_exhaustive]\npub ") {
                continue;
            }
            if NOT_COMPILED
                .iter()
                .any(|(start, _)| code.starts_with(start))
            {
                continue;
            }
            assert!(here.contains(&bare(code)), "{page} differs:\n{code}");
            examples += 1;
        }
        assert!(examples > 0, "{page} holds no example");
    }
}
