//! Integration tests for Phase 4a Inspection APIs.
//!
//! Tests exercise all 5 inspection methods through the public `MemoryEngine` API.
//! No direct store access — edges are generated via `consolidate()` or `resolve_conflict()`.

#![allow(clippy::unwrap_used)] // test/bench code: panic-on-unwrap is the intended failure signal (#725)

use memory_engine::EmbeddingFingerprint;
use memory_engine::engine::MemoryEngine;
use memory_engine::error::Result;
use memory_engine::inspect::types::*;
use memory_engine::traits::EmbeddingProvider;
use memory_engine::types::{AddFactOptions, AddFactRequest, FactType};
use memory_engine::types::{Duration, Timestamp};

const DIM: usize = 4;

struct TestEmbed;
impl EmbeddingProvider for TestEmbed {
    fn embed(&self, _text: &str) -> Result<Vec<f32>> {
        Ok(vec![0.25; DIM])
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", DIM)
    }
}

/// Full lifecycle: add facts with various states, then exercise all inspection APIs.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one end-to-end lifecycle exercise; reads better whole than split
async fn inspection_lifecycle() {
    let engine = MemoryEngine::builder(DIM).build().unwrap();
    let embedder: std::sync::Arc<dyn EmbeddingProvider> = std::sync::Arc::new(TestEmbed);

    // --- Setup: create facts in different states ---

    // Active fact
    let active_id = engine
        .add_fact(
            &AddFactRequest {
                content: "active fact".into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: None,
            },
            embedder.clone(),
            None,
        )
        .await
        .unwrap();

    // Pinned fact
    let pin_opts = AddFactOptions {
        pinned: Some(true),
        ..Default::default()
    };
    let pinned_id = engine
        .add_fact(
            &AddFactRequest {
                content: "pinned fact".into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: Some(pin_opts),
            },
            std::sync::Arc::new(TestEmbed) as std::sync::Arc<dyn EmbeddingProvider>,
            None,
        )
        .await
        .unwrap();

    // Due fact: recorded two hours ago for one hour ago
    let due_opts = AddFactOptions {
        t_created: Some(Timestamp::now() - Duration::hours(2)),
        t_valid: Some(Timestamp::now() - Duration::hours(1)),
        ..Default::default()
    };
    let due_id = engine
        .add_fact(
            &AddFactRequest {
                content: "due fact".into(),
                fact_type: FactType::Episodic,
                source_event_id: None,
                scope: None,
                opts: Some(due_opts),
            },
            std::sync::Arc::new(TestEmbed) as std::sync::Arc<dyn EmbeddingProvider>,
            None,
        )
        .await
        .unwrap();

    // --- statistics() ---
    let stats = engine.statistics().await.unwrap();
    assert_eq!(stats.facts.total, 3);
    assert_eq!(stats.facts.active, 3);
    assert_eq!(stats.facts.pinned, 1);
    assert_eq!(stats.facts.due, 1); // only the due fact
    assert!(stats.scopes.total >= 1); // at least root
    assert!(stats.storage.main_db_bytes > 0);

    // --- explain_fact() ---
    let active_exp = engine.explain_fact(active_id).await.unwrap();
    assert!(matches!(active_exp.state, FactState::Active));
    assert_eq!(active_exp.scope_path, "/");

    let pinned_exp = engine.explain_fact(pinned_id).await.unwrap();
    assert!(matches!(pinned_exp.state, FactState::Pinned));
    assert!(pinned_exp.provenance.is_pinned);

    let due_exp = engine.explain_fact(due_id).await.unwrap();
    assert!(matches!(due_exp.state, FactState::Due { .. }));

    // --- fact_history() ---
    let due_hist = engine.fact_history(due_id).await.unwrap();
    assert_eq!(due_hist.fact_id, due_id);
    // Due fact has t_created + t_valid = 2 entries
    assert_eq!(due_hist.timeline.len(), 2);
    // A reminder is recorded before the date from which it is valid.
    assert!(matches!(
        due_hist.timeline[0].kind,
        HistoryEventKind::Created
    ));
    assert!(matches!(
        due_hist.timeline[1].kind,
        HistoryEventKind::BecameValid
    ));

    let active_hist = engine.fact_history(active_id).await.unwrap();
    assert_eq!(active_hist.timeline.len(), 1);
    assert!(matches!(
        active_hist.timeline[0].kind,
        HistoryEventKind::Created
    ));

    // --- replay_events() ---
    // No events ingested via ingest() — replay should return empty with default filter
    let events = engine
        .replay_events(&ReplayFilter::default())
        .await
        .unwrap();
    // Events from add_fact are not logged (add_fact doesn't call ingest), so 0
    assert_eq!(events.len(), 0);

    // --- dump_state() ---
    let dir = tempfile::tempdir().unwrap();
    let json_path = dir.path().join("snapshot.json");
    engine
        .dump_state(&DumpFormat::Json(json_path.clone()))
        .await
        .unwrap();

    // Verify the dump is valid JSON containing our facts
    let content = std::fs::read_to_string(&json_path).unwrap();
    let snapshot: EngineSnapshot = serde_json::from_str(&content).unwrap();
    assert_eq!(snapshot.facts.len(), 3);
    assert_eq!(snapshot.embed_dim, DIM);
    assert!(snapshot.schema_version > 0);

    // SQLite dump works for in-memory engine (VACUUM INTO supports :memory: since SQLite 3.27).
    let sqlite_path = dir.path().join("snapshot.db");
    engine
        .dump_state(&DumpFormat::Sqlite(sqlite_path.clone()))
        .await
        .unwrap();
    assert!(sqlite_path.exists());
}

/// Test `explain_fact` for a not-found ID returns proper error.
#[tokio::test]
async fn explain_fact_not_found() {
    let engine = MemoryEngine::builder(DIM).build().unwrap();
    let err = engine.explain_fact(999);
    assert!(err.await.is_err());
}

/// Test `fact_history` for a not-found ID returns proper error.
#[tokio::test]
async fn fact_history_not_found() {
    let engine = MemoryEngine::builder(DIM).build().unwrap();
    let err = engine.fact_history(999);
    assert!(err.await.is_err());
}

/// `list_due` stamps `surfaced_at` on first return, and subsequent calls
/// preserve the original timestamp (idempotent stamping).
#[tokio::test]
async fn stamp_surfaced_on_list_due() {
    let engine = MemoryEngine::builder(DIM).build().unwrap();
    let now = Timestamp::now();

    // A reminder recorded two hours ago for one hour ago is due.
    let opts = AddFactOptions {
        t_created: Some(now - Duration::hours(2)),
        t_valid: Some(now - Duration::hours(1)),
        ..Default::default()
    };
    engine
        .add_fact(
            &AddFactRequest {
                content: "due reminder".into(),
                fact_type: FactType::Episodic,
                source_event_id: None,
                scope: None,
                opts: Some(opts),
            },
            std::sync::Arc::new(TestEmbed) as std::sync::Arc<dyn EmbeddingProvider>,
            None,
        )
        .await
        .unwrap();

    // First call: surfaced_at should be stamped.
    let due1 = engine.list_due(now, None).await.unwrap();
    assert_eq!(due1.len(), 1);
    let ts1 = due1[0]
        .surfaced_at
        .expect("surfaced_at should be Some after first list_due");

    // Second call: surfaced_at must be identical (not re-stamped).
    let due2 = engine
        .list_due(now + Duration::seconds(5), None)
        .await
        .unwrap();
    assert_eq!(due2.len(), 1);
    let ts2 = due2[0]
        .surfaced_at
        .expect("surfaced_at should still be Some on second call");
    assert_eq!(ts1, ts2, "surfaced_at must not change across calls");
}

/// D13 (#1020): a read-only engine exports `SQLite` while another connection holds the
/// write lock, so a backup never needs the server stopped.
#[tokio::test]
async fn a_read_only_engine_exports_sqlite_while_a_writer_holds_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("live.db");
    let writer = MemoryEngine::builder(DIM).path(db.clone()).build().unwrap();
    let embedder: std::sync::Arc<dyn EmbeddingProvider> = std::sync::Arc::new(TestEmbed);
    for content in ["first fact", "second fact"] {
        writer
            .add_fact(
                &AddFactRequest {
                    content: content.to_owned(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::clone(&embedder),
                None,
            )
            .await
            .unwrap();
    }

    let side = rusqlite::Connection::open(&db).unwrap();
    side.execute_batch("BEGIN IMMEDIATE").unwrap();

    let reader = MemoryEngine::builder(DIM)
        .path(db.clone())
        .read_only(true)
        .build()
        .unwrap();
    let copy = dir.path().join("backup.db");
    reader
        .dump_state(&DumpFormat::Sqlite(copy.clone()))
        .await
        .unwrap();
    side.execute_batch("ROLLBACK").unwrap();

    let restored = rusqlite::Connection::open(&copy).unwrap();
    let n: i64 = restored
        .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2);
    drop(writer);
}
