//! Every way a fact's text enters, changes or leaves keeps the full-text index in step with
//! `facts` (#1250). The triggers that do it fire on named columns, so a path they miss would
//! leave a wrong index and no error.
#![cfg(feature = "archive")]
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::path::Path;
use std::sync::Arc;

use memory_engine::engine::EngineConfig;
use memory_engine::error::Result;
use memory_engine::inspect_types::DumpFormat;
use memory_engine::traits::{ConflictArbiter, CrudDecision, DeltaProposer, EmbeddingProvider};
use memory_engine::types::{
    AddFactRequest, ConsolidationProposal, Duration, EraseTarget, EventType, Fact, FactType,
    ForgetOutcome, MergeGroup, NewEvent, NewFact, Timestamp, UnforgetOutcome,
};
use memory_engine::{
    ArchivePolicy, BootstrapConfig, EmbeddingFingerprint, LlmDreamCycle, MemoryEngine,
};

const DIM: usize = 4;
const HOME: &str = "unscoped:laptop";
const SECRET: &str = "AKIAIOSFODNN7EXAMPLE";

struct Embedder;

impl EmbeddingProvider for Embedder {
    fn embed(&self, _text: &str) -> Result<Vec<f32>> {
        Ok(vec![0.5; DIM])
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", DIM)
    }
}

fn embedder() -> Arc<dyn EmbeddingProvider> {
    Arc::new(Embedder)
}

struct Updates;

impl ConflictArbiter for Updates {
    fn arbitrate(&self, _old: &Fact, _new: &Fact) -> Result<CrudDecision> {
        Ok(CrudDecision::Update)
    }
}

/// Merges the two facts it is told to.
struct Merges([i64; 2]);

impl DeltaProposer for Merges {
    fn propose(&self, _window: &[Fact], _prior: &[Fact]) -> Result<ConsolidationProposal> {
        Ok(ConsolidationProposal {
            merges: vec![MergeGroup {
                source_ids: self.0.to_vec(),
                summary: "merged osprey summary".into(),
            }],
        })
    }
}

/// Compare the index with the table. Rank 1 is what reads `facts`: without it, and in
/// `PRAGMA integrity_check`, an index that misses a changed text passes.
fn in_step(db: &Path, path: &str) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO facts_fts(facts_fts, rank) VALUES('integrity-check', 1)",
            [],
        )
        .unwrap_or_else(|e| panic!("{path} left the index out of step with facts: {e}"));
}

async fn remember(engine: &MemoryEngine, content: &str) -> i64 {
    let request = AddFactRequest {
        content: content.into(),
        fact_type: FactType::Semantic,
        source_event_id: None,
        scope: Some(HOME.into()),
        opts: None,
    };
    engine.add_fact(&request, embedder(), None).await.unwrap()
}

/// Restore the store from a JSON dump and from a `SQLite` copy, into `dir`.
async fn restores_stay_in_step(engine: &MemoryEngine, dir: &Path, facts: i64) {
    let json = dir.join("dump.json");
    let copy = dir.join("copy.db");
    for format in [
        DumpFormat::Json(json.clone()),
        DumpFormat::Sqlite(copy.clone()),
    ] {
        engine.dump_state(&format).await.unwrap();
    }
    let from_json = dir.join("from-json.db");
    let from_copy = dir.join("from-copy.db");
    for (target, restored) in [
        (
            &from_json,
            MemoryEngine::restore_json(&json, &EngineConfig::new(from_json.clone(), DIM)),
        ),
        (
            &from_copy,
            MemoryEngine::restore_sqlite(&copy, &EngineConfig::new(from_copy.clone(), DIM)),
        ),
    ] {
        let restored = restored.unwrap();
        assert_eq!(restored.statistics().await.unwrap().facts.total, facts);
        in_step(target, "restore");
    }
}

#[tokio::test]
async fn every_text_path_keeps_the_index_in_step() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let engine = MemoryEngine::builder(DIM).path(&db).build().unwrap();

    let secret = remember(&engine, &format!("kestrel key {SECRET}")).await;
    assert!(
        !engine
            .get_fact(secret)
            .await
            .unwrap()
            .content
            .contains(SECRET)
    );
    in_step(&db, "remember");

    let memories = dir.path().join("memories");
    std::fs::create_dir(&memories).unwrap();
    std::fs::write(memories.join("heron.md"), "The heron stands still.\n").unwrap();
    for (created, reinforced) in [(1, 0), (0, 1)] {
        let report = engine
            .bootstrap_memory_directory(&memories, embedder(), &BootstrapConfig::default(), None)
            .await
            .unwrap();
        assert_eq!(
            (report.facts_created, report.facts_reinforced),
            (created, reinforced)
        );
        in_step(&db, "import");
    }

    let old = remember(&engine, "the nest is in the oak").await;
    let candidate =
        NewFact::builder("the nest is in the elm", vec![0.5; DIM], FactType::Semantic).build();
    let resolution = engine
        .resolve_conflict(&Updates, old, &candidate)
        .await
        .unwrap();
    assert!(resolution.new_fact_id.is_some());
    in_step(&db, "supersede");

    let sources = [
        remember(&engine, "osprey one").await,
        remember(&engine, "osprey two").await,
    ];
    let cycle = LlmDreamCycle::new(Arc::new(Merges(sources)), embedder());
    let report = engine.run_dream_cycle(&cycle).await.unwrap();
    let applied = engine.apply_cycle_report(&report).await.unwrap();
    assert_eq!(applied.synthesized, 1);
    in_step(&db, "merge");

    let record = NewEvent {
        timestamp: Timestamp::now(),
        event_type: EventType::MemoryOp,
        payload: serde_json::json!({ "tool": "forget" }),
        source: "test".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "test".into(),
        sequence_id: 0,
        created_at: None,
    };
    let forgotten = engine
        .forget_fact(secret, &[HOME.into()], "wrong", HOME, &record)
        .await
        .unwrap()
        .0;
    assert_eq!(forgotten, ForgetOutcome::Forgotten);
    in_step(&db, "forget");
    let restored = engine.unforget_fact(secret).await.unwrap();
    assert!(matches!(restored, UnforgetOutcome::Restored { .. }));
    in_step(&db, "unforget");

    let facts = engine.statistics().await.unwrap().facts.total;
    restores_stay_in_step(&engine, dir.path(), facts).await;

    // The superseded fact and the two merged ones.
    let policy = ArchivePolicy {
        expired_before: Timestamp::now() + Duration::hours(1),
        min_facts: 1,
    };
    let archived = engine.archive(&policy).await.unwrap().unwrap();
    assert_eq!(archived.facts_archived, 3);
    in_step(&db, "archive");

    let erased = engine.erase(&EraseTarget::Fact(secret)).await.unwrap();
    assert_eq!(erased.erased_facts, vec![secret]);
    assert_eq!(engine.statistics().await.unwrap().facts.total, facts - 4);
    in_step(&db, "erase");
}
