//! The Rust examples of the README and of four guides, compiled and run (#1299): each page's example
//! must be the code of this file, so an API change that breaks one fails here.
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

    // The file-backed engine of step 2 is created in the working directory.
    let home = tempfile::tempdir().unwrap();
    std::env::set_current_dir(&home).unwrap();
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
    use std::sync::Arc;

    use memory_engine::{AddFactRequest, EmbeddingProvider, FactType};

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

    let event_id = engine.ingest(&event).await?;

    // Later, extract a fact from this event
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
    use std::sync::Arc;

    use memory_engine::search::{SearchMode, SearchQuery};
    use memory_engine::{AddFactRequest, EmbeddingProvider, FactType, MemoryEngine};

    let engine = MemoryEngine::builder(384).build()?;
    let embedder: Arc<dyn EmbeddingProvider> = Arc::new(quickstart::DummyEmbedder);
    use memory_engine::types::{AddFactOptions, Duration, Timestamp};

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

/// Code without its layout: no white space, no trailing comma, no visibility, which only this file
/// needs.
fn bare(code: &str) -> String {
    let mut bare: String = code.replace("pub ", "").split_whitespace().collect();
    for close in [")", "]", "}"] {
        bare = bare.replace(&format!(",{close}"), close);
    }
    bare
}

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
    ] {
        let mut examples = 0;
        for block in text.split("```rust\n").skip(1) {
            let code = block.split("\n```").next().unwrap();
            // A type or a signature quoted from the crate, not an example.
            if code.starts_with("pub ") {
                continue;
            }
            assert!(here.contains(&bare(code)), "{page} differs:\n{code}");
            examples += 1;
        }
        assert!(examples > 0, "{page} holds no example");
    }
}
