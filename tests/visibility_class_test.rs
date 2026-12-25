//! A consolidation unit stays inside one visibility class and retires nothing by itself (#1277,
//! ADR-0022 §3, §5, §6).
//!
//! [`near`], [`run_unit`] and [`apply_unit`] hold the only calls under test.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::sync::{Arc, Mutex};

use memory_engine::traits::{
    CycleCtx, DeltaProposer, DreamCycle, EmbeddingProvider, SummarizableContent, SummaryGenerator,
};
use memory_engine::{
    AddFactOptions, AddFactRequest, ApplyResult, ConsolidationConfig, ConsolidationProposal,
    CycleDelta, CycleMetadata, CycleReport, DefaultDreamCycle, EmbeddingFingerprint, EventType,
    Fact, FactType, IdentityOutput, LlmDreamCycle, MemoryEngine, MergeGroup, NewEvent, NewFact,
    Outcome, PromoteRequest, PromotionProvenance, PrunePolicy, Result, SearchMode, SearchQuery,
    UnitReport, VisibilityClass, types::Timestamp,
};
use serde_json::json;

const DIM: usize = 4;
const USER: &str = "user:alice";
const P: &str = "user:alice/project:p";
const Q: &str = "user:alice/project:q";

// ── The calls under test ─────────────────────────────────────────────────────

/// One unit's run.
struct Ran {
    unit: UnitReport,
    report: CycleReport,
}

async fn class(engine: &MemoryEngine, home: &str) -> VisibilityClass {
    let id = |path| engine.resolve_scope_path(path).unwrap();
    engine.visibility_class(id(home), id(USER)).await.unwrap()
}

/// The near pairs of `home`, each the older id then the newer.
async fn near(engine: &MemoryEngine, home: &str) -> Vec<(i64, i64)> {
    let class = class(engine, home).await;
    let config = ConsolidationConfig::default();
    let near = engine.near_pairs(class, &config).await.unwrap();
    assert!(near.complete);
    near.pairs.iter().map(|p| (p.older, p.newer)).collect()
}

async fn run_unit(engine: &MemoryEngine, home: &str, cycle: &dyn DreamCycle) -> Ran {
    let class = class(engine, home).await;
    let unit = engine.run_unit_cycle(class, cycle).await.unwrap();
    Ran {
        report: unit.report().clone(),
        unit,
    }
}

async fn apply_unit(engine: &MemoryEngine, ran: &Ran) -> Result<ApplyResult> {
    engine.apply_unit_report(&ran.unit).await
}

// ── Doubles ──────────────────────────────────────────────────────────────────

/// Every text has the same vector: similarity alone says "duplicate" of any two memories.
struct Same;
impl EmbeddingProvider for Same {
    fn embed(&self, _text: &str) -> Result<Vec<f32>> {
        Ok(vec![1.0, 0.0, 0.0, 0.0])
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", DIM)
    }
}

struct Join;
impl SummaryGenerator for Join {
    fn summarize(&self, items: &[SummarizableContent<'_>]) -> Result<String> {
        Ok(items.iter().map(|i| i.text).collect::<Vec<_>>().join(" + "))
    }
}

/// Records what it is shown and answers with fixed merges.
#[derive(Default)]
struct Recorder {
    window: Mutex<Vec<String>>,
    prior: Mutex<Vec<String>>,
    merges: Vec<MergeGroup>,
}
impl DeltaProposer for Recorder {
    fn propose(&self, window: &[Fact], prior: &[Fact]) -> Result<ConsolidationProposal> {
        let texts = |facts: &[Fact]| facts.iter().map(|f| f.content.clone()).collect();
        *self.window.lock().unwrap() = texts(window);
        *self.prior.lock().unwrap() = texts(prior);
        Ok(ConsolidationProposal {
            merges: self.merges.clone(),
        })
    }
}

fn report_of(ctx: &dyn CycleCtx, window: &[Fact], deltas: Vec<CycleDelta>) -> CycleReport {
    CycleReport {
        deltas,
        identity: IdentityOutput::empty(),
        metadata: CycleMetadata {
            cycle_id: 0,
            ran_at: Timestamp::now(),
            time_window: ctx.time_window(),
            facts_selected: window.len(),
            method_version: "stub".into(),
            processed_ids: window.iter().map(|f| f.id).collect(),
        },
        embedding_fingerprint: Some(Box::new(Same.fingerprint())),
    }
}

/// Proposes these deltas, whatever its window holds.
struct Proposes(Vec<CycleDelta>);
#[async_trait::async_trait]
impl DreamCycle for Proposes {
    async fn run(&self, ctx: &dyn CycleCtx) -> Result<CycleReport> {
        let window = ctx.list_undreamt_in_period(ctx.time_window()).await?;
        Ok(report_of(ctx, &window, self.0.clone()))
    }
}

/// Calls every method that reads or writes the whole store, and names those that answered.
struct Prober {
    foreign: i64,
    answered: Mutex<Vec<&'static str>>,
}
#[async_trait::async_trait]
impl DreamCycle for Prober {
    async fn run(&self, ctx: &dyn CycleCtx) -> Result<CycleReport> {
        let window = ctx.list_undreamt_in_period(ctx.time_window()).await?;
        let promote = PromoteRequest {
            content: "probe".into(),
            embedding: vec![1.0, 0.0, 0.0, 0.0],
            embedding_fingerprint: Same.fingerprint(),
            fact_type: FactType::Semantic,
            importance: 0.5,
            scope: None,
            source_fact_ids: vec![self.foreign],
            provenance: provenance(),
            metadata: json!({}),
        };
        let config = ConsolidationConfig::default();
        let calls = [
            ("query", ctx.query(&text_query()).await.is_ok()),
            (
                "list_active_facts",
                ctx.list_active_facts(None).await.is_ok(),
            ),
            ("get_fact", ctx.get_fact(self.foreign).await.is_ok()),
            (
                "outcome_counts",
                ctx.outcome_counts(self.foreign).await.is_ok(),
            ),
            (
                "outcome_counts_batch",
                ctx.outcome_counts_batch(&[self.foreign])
                    .await
                    .is_ok_and(|counts| !counts.is_empty()),
            ),
            ("promote", ctx.promote(&promote).await.is_ok()),
            ("prune", ctx.prune(&PrunePolicy::default()).await.is_ok()),
            (
                "consolidate",
                ctx.consolidate(Arc::new(Join), Arc::new(Same), &config)
                    .await
                    .is_ok(),
            ),
        ];
        *self.answered.lock().unwrap() = calls
            .iter()
            .filter(|(_, ok)| *ok)
            .map(|(name, _)| *name)
            .collect();
        Ok(report_of(ctx, &window, Vec::new()))
    }
}

fn text_query() -> SearchQuery {
    SearchQuery::new(SearchMode::Fts, 5).text("memory")
}

fn provenance() -> PromotionProvenance {
    let now = Timestamp::now();
    PromotionProvenance {
        source_count: 1,
        session_count: 1,
        date_range_start: now,
        date_range_end: now,
        confidence: 0.5,
        method_version: "stub".into(),
        representative_ids: Vec::new(),
    }
}

// ── The store ────────────────────────────────────────────────────────────────

fn captured() -> AddFactOptions {
    AddFactOptions {
        metadata: Some(json!({ "capture": "final_message" })),
        ..AddFactOptions::default()
    }
}

fn pinned() -> AddFactOptions {
    AddFactOptions {
        pinned: Some(true),
        ..captured()
    }
}

/// What `remember` stores: no capture marker.
fn remembered() -> AddFactOptions {
    AddFactOptions {
        metadata: Some(json!({ "machine": "laptop" })),
        ..AddFactOptions::default()
    }
}

async fn store() -> MemoryEngine {
    let engine = MemoryEngine::builder(DIM).build().unwrap();
    for path in [USER, P, Q] {
        engine.ensure_scope_path(path).await.unwrap();
    }
    engine
}

async fn add(engine: &MemoryEngine, home: &str, content: &str, opts: AddFactOptions) -> i64 {
    let request = AddFactRequest {
        content: content.into(),
        fact_type: FactType::Semantic,
        source_event_id: None,
        scope: Some(home.into()),
        opts: Some(opts),
    };
    engine
        .add_fact(&request, Arc::new(Same), None)
        .await
        .unwrap()
}

async fn stands(engine: &MemoryEngine, id: i64) -> bool {
    engine.get_fact(id).await.unwrap().t_expired.is_none()
}

fn llm(proposer: &Arc<Recorder>) -> LlmDreamCycle {
    LlmDreamCycle::new(Arc::clone(proposer) as _, Arc::new(Same))
}

/// The memories a report proposes to retire.
fn retired(report: &CycleReport) -> Vec<i64> {
    report
        .deltas
        .iter()
        .flat_map(|delta| match delta {
            CycleDelta::Quarantine { fact_id, .. } => vec![*fact_id],
            CycleDelta::Supersede { old_id, .. } => vec![*old_id],
            CycleDelta::Synthesize { sources, .. } => sources.clone(),
            _ => Vec::new(),
        })
        .collect()
}

// ── Similarity nominates, inside one Home ────────────────────────────────────

#[tokio::test]
async fn near_identical_memories_of_two_homes_both_stand() {
    let engine = store().await;
    let p = add(&engine, P, "the port is 8080", captured()).await;
    let q = add(&engine, Q, "the port is 8080 here", captured()).await;
    assert_eq!(near(&engine, P).await, [(0, 0); 0]);
    assert!(stands(&engine, p).await && stands(&engine, q).await);
}

#[tokio::test]
async fn a_correction_and_the_memory_it_corrects_both_stand() {
    let engine = store().await;
    let wrong = add(&engine, P, "the limit is 512 bytes", captured()).await;
    let right = add(&engine, P, "the limit is 1024 bytes", captured()).await;
    let pairs = near(&engine, P).await;
    assert!(stands(&engine, wrong).await && stands(&engine, right).await);
    assert_eq!(pairs, [(wrong, right)]);
}

#[tokio::test]
async fn near_pairs_skip_pinned_vectorless_and_ended_memories() {
    let engine = store().await;
    let ended = AddFactOptions {
        t_invalid: Some(Timestamp::parse_rfc3339("2026-01-01T00:00:00Z").unwrap()),
        ..captured()
    };
    let first = add(&engine, P, "first", captured()).await;
    add(&engine, P, "pinned", pinned()).await;
    add(&engine, P, "ended", ended).await;
    let waiting = AddFactRequest {
        content: "waiting".into(),
        fact_type: FactType::Semantic,
        source_event_id: None,
        scope: Some(P.into()),
        opts: Some(captured()),
    };
    engine.add_fact_deferred(&waiting).await.unwrap();
    let last = add(&engine, P, "last", captured()).await;
    assert_eq!(near(&engine, P).await, [(first, last)]);
}

// ── What a unit proposes ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_user_written_memory_is_never_proposed_for_retirement() {
    let engine = store().await;
    let theirs = add(&engine, P, "always run the linter", remembered()).await;
    let twin = add(&engine, P, "always run the linter first", captured()).await;
    for _ in 0..3 {
        engine
            .record_outcome(theirs, Outcome::Negative)
            .await
            .unwrap();
    }
    let ran = run_unit(&engine, P, &DefaultDreamCycle::with_defaults()).await;
    assert_eq!(retired(&ran.report), [0; 0], "three negative outcomes");

    let proposer = Arc::new(Recorder {
        merges: vec![MergeGroup {
            source_ids: vec![theirs, twin],
            summary: "run the linter".into(),
        }],
        ..Recorder::default()
    });
    let ran = run_unit(&engine, P, &llm(&proposer)).await;
    assert_eq!(
        retired(&ran.report),
        [0; 0],
        "a merge with its near-duplicate"
    );
}

#[tokio::test]
async fn a_proposer_sees_one_class_and_the_user_pins() {
    let engine = store().await;
    add(&engine, P, "p memory", captured()).await;
    add(&engine, Q, "q memory", captured()).await;
    add(&engine, USER, "user memory", captured()).await;
    add(&engine, P, "p pin", pinned()).await;
    add(&engine, Q, "q pin", pinned()).await;
    add(&engine, USER, "user pin", pinned()).await;
    let proposer = Arc::new(Recorder::default());
    run_unit(&engine, P, &llm(&proposer)).await;

    let sorted = |texts: &Mutex<Vec<String>>| {
        let mut texts = texts.lock().unwrap().clone();
        texts.sort();
        texts
    };
    assert_eq!(sorted(&proposer.window), ["p memory", "p pin"]);
    assert_eq!(sorted(&proposer.prior), ["p pin", "user pin"]);
}

#[tokio::test]
async fn a_merge_group_that_straddles_classes_is_not_produced() {
    let engine = store().await;
    let p = add(&engine, P, "p memory", captured()).await;
    let q = add(&engine, Q, "q memory", captured()).await;
    let new_fact = NewFact::builder("merged", vec![1.0, 0.0, 0.0, 0.0], FactType::Semantic)
        .scope_id(engine.resolve_scope_path(P).unwrap())
        .build();
    let merge = CycleDelta::Synthesize {
        sources: vec![p, q],
        new_fact,
    };
    let ran = run_unit(&engine, P, &Proposes(vec![merge])).await;
    let applied = apply_unit(&engine, &ran).await;
    assert!(stands(&engine, p).await && stands(&engine, q).await);
    assert_eq!(applied.unwrap().synthesized, 0);
}

// ── What a unit writes ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_memory_moved_after_the_run_is_refused() {
    let engine = store().await;
    let id = add(&engine, P, "p memory", captured()).await;
    engine.record_outcome(id, Outcome::Positive).await.unwrap();
    let ran = run_unit(&engine, P, &DefaultDreamCycle::with_defaults()).await;
    assert_eq!(ran.report.deltas.len(), 1, "one rescoring");

    let from = engine.resolve_scope_path(P).unwrap();
    let record = NewEvent {
        timestamp: Timestamp::now(),
        event_type: EventType::MemoryOp,
        payload: json!({}),
        source: "test".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "test".into(),
        sequence_id: 0,
        created_at: None,
    };
    engine
        .move_fact(id, from, USER, USER, &record)
        .await
        .unwrap();
    let before = engine.get_fact(id).await.unwrap();
    assert!(apply_unit(&engine, &ran).await.is_err());
    assert_eq!(engine.get_fact(id).await.unwrap(), before);
}

/// The redaction gate skips a promotion whose metadata would overflow, and counts it as blocked.
/// It must not judge a memory of another Home so: the report is refused as any other that leaves
/// its class.
#[tokio::test]
async fn an_oversized_promotion_of_another_home_is_refused_not_blocked() {
    let engine = store().await;
    let near_the_limit = AddFactOptions {
        metadata: Some(json!({ "capture": "final_message", "pad": "x".repeat((1 << 20) - 100) })),
        ..AddFactOptions::default()
    };
    let q = add(&engine, Q, "q memory", near_the_limit).await;
    let promote = CycleDelta::Promote {
        fact_id: q,
        provenance: provenance(),
    };
    let ran = run_unit(&engine, P, &Proposes(vec![promote])).await;
    let refused = apply_unit(&engine, &ran).await;
    assert!(refused.is_err(), "{refused:?}");
}

#[tokio::test]
async fn a_promotion_stays_in_its_home() {
    let engine = store().await;
    for i in 0..3 {
        add(&engine, P, &format!("pattern {i}"), captured()).await;
    }
    let ran = run_unit(&engine, P, &DefaultDreamCycle::with_defaults()).await;
    let applied = apply_unit(&engine, &ran).await.unwrap();
    let promoted = engine.get_fact(applied.promoted_fact_ids[0]).await.unwrap();
    assert_eq!(Some(promoted.scope_id), engine.resolve_scope_path(P));
    for key in ["last_dream_cycle_at", "dream_cycle_history"] {
        assert_eq!(engine.get_config(key).await.unwrap(), None, "{key}");
    }
}

#[tokio::test]
async fn a_unit_cycle_cannot_reach_the_store() {
    let engine = store().await;
    add(&engine, P, "p memory", captured()).await;
    let foreign = add(&engine, Q, "q memory", captured()).await;
    engine
        .record_outcome(foreign, Outcome::Negative)
        .await
        .unwrap();
    let prober = Prober {
        foreign,
        answered: Mutex::default(),
    };
    run_unit(&engine, P, &prober).await;
    assert_eq!(*prober.answered.lock().unwrap(), [] as [&str; 0]);
}
