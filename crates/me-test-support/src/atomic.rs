//! Cross-trait **atomic all-or-nothing** contracts: `Ok ⇒ committed; Err ⇒ store
//! byte-identical (transaction rolled back)`.
//!
//! Generalizes the per-store oracle rollback tests (`sqlite/graph.rs`,
//! `sqlite/consolidation.rs`) backend-agnostically. Two injection styles:
//! - **Typed faults** (wrong-dim embedding / mismatched fingerprint) fault mid-tx
//!   WITHOUT dropping a table, so the full-state [`snapshot`] proves no leak ANYWHERE.
//! - **Drop-a-late-table** (`raw_exec`) is used where the typed port can't express the
//!   fault (prune's edge cascade, apply-cycle's config watermark); those read the
//!   specific non-dropped tables (the dropped one is unreadable afterward).

use me_types::types::Timestamp;

use me_types::error::MemoryError;
use me_types::types::cycle_report::{
    ApplyResult, CycleDelta, CycleMetadata, CycleReport, IdentityOutput, TimeWindow,
};
use me_types::types::nightly::{ReportedDelta, UnitRecord};
use me_types::types::{EmbeddingFingerprint, FactType, NewFact};

use super::factory::ConformanceBackend;
use super::fixtures::{DIM, fingerprint, new_event, new_fact, seed_facts, snapshot};

/// A fact whose embedding length deliberately disagrees with `DIM` (the dim injector).
fn wrong_dim_fact(content: &str) -> NewFact {
    NewFact::builder(content, vec![0.1_f32; DIM + 1], FactType::Episodic)
        .scope_id(1)
        .build()
}

/// A fingerprint that disagrees with the established identity (the model injector).
fn mismatched_fingerprint() -> EmbeddingFingerprint {
    EmbeddingFingerprint::new("other-model", "test", DIM)
}

/// `insert_fact_atomic` with a wrong-dim embedding ⇒ `Err`, store byte-identical (#614).
///
/// A non-conforming backend fails this by committing an orphan vector (the full
/// snapshot — facts + fingerprint + every other table — would then differ).
pub async fn insert_fact_atomic_rollback_on_dim_mismatch<F: ConformanceBackend>(f: &F) {
    let be = f.make().await;
    seed_facts(&be, &[new_fact("keeper")]).await;
    let before = snapshot(&be).await;
    let err = be
        .insert_fact_atomic(&wrong_dim_fact("orphan"), &fingerprint(), DIM)
        .await
        .expect_err("wrong-dim embedding must be rejected");
    assert!(
        matches!(err, MemoryError::EmbeddingDimension { .. }),
        "[{}] expected EmbeddingDimension, got {err:?}",
        f.name()
    );
    let after = snapshot(&be).await;
    assert_eq!(
        before,
        after,
        "[{}] insert_fact_atomic Err must leave the store byte-identical (no orphan vector)",
        f.name()
    );
}

/// `insert_facts_batch_atomic` with mismatched `facts`/`scope_paths` lengths ⇒ a
/// precondition `Internal("…length mismatch…")` (no write attempted).
///
/// A non-conforming backend fails this by silently truncating or panicking.
pub async fn insert_facts_batch_atomic_length_mismatch<F: ConformanceBackend>(f: &F) {
    let be = f.make().await;
    let facts = [new_fact("x"), new_fact("y")];
    let scope_paths = [None]; // length 1 ≠ 2 facts
    let err = be
        .insert_facts_batch_atomic(&facts, &scope_paths, &fingerprint(), DIM)
        .await
        .expect_err("facts/scope_paths length mismatch must be rejected");
    assert!(
        matches!(err, MemoryError::Internal(ref m) if m.contains("length mismatch")),
        "[{}] expected Internal(length mismatch), got {err:?}",
        f.name()
    );
}

/// `insert_facts_batch_atomic` with a mismatched fingerprint ⇒ `Err`, store
/// byte-identical (the whole savepoint rolls back — no partial batch).
pub async fn insert_facts_batch_atomic_rollback<F: ConformanceBackend>(f: &F) {
    let be = f.make().await;
    seed_facts(&be, &[new_fact("seed")]).await; // establishes fingerprint() + 1 fact
    let before = snapshot(&be).await;
    let facts = [new_fact("x"), new_fact("y")];
    let scope_paths = [None, None];
    let err = be
        .insert_facts_batch_atomic(&facts, &scope_paths, &mismatched_fingerprint(), DIM)
        .await
        .expect_err("mismatched fingerprint must be rejected");
    assert!(
        matches!(err, MemoryError::EmbeddingModelMismatch { .. }),
        "[{}] expected EmbeddingModelMismatch, got {err:?}",
        f.name()
    );
    let after = snapshot(&be).await;
    assert_eq!(
        before,
        after,
        "[{}] insert_facts_batch_atomic Err must leave the store byte-identical (no partial batch)",
        f.name()
    );
}

/// THE F5 data-loss proof (#631): `resolve_conflict_atomic(Update, …)` with a
/// wrong-dim successor ⇒ `Err`, and the OLD fact is still **active**.
///
/// Inside the transaction `expire_and_invalidate(old)` runs FIRST, then the successor
/// insert faults — so a backend that decomposed this into separate transactions would
/// leave `old` expired with no successor (the exact data-loss class the cutover hit).
/// A non-conforming backend fails this by leaving `old.t_expired = Some(_)`.
pub async fn resolve_conflict_atomic_rollback_leaves_old_active<F: ConformanceBackend>(f: &F) {
    use me_traits::CrudDecision;
    let be = f.make().await;
    let old_id = seed_facts(&be, &[new_fact("old fact")]).await[0];
    let before = snapshot(&be).await;
    let err = be
        .resolve_conflict_atomic(
            CrudDecision::Update,
            old_id,
            &wrong_dim_fact("successor"),
            "contradicts",
            1.0,
            Timestamp::now(),
        )
        .await
        .expect_err("wrong-dim successor must fault the transaction");
    let after = snapshot(&be).await;
    // The named F5 predicate FIRST (targeted message for the data-loss class), then the
    // broad full-state snapshot as the catch-all for any other leak.
    let old = be.get_fact(old_id).await.expect("old fact still present");
    assert!(
        old.t_expired.is_none() && old.t_invalid.is_none(),
        "[{}] F5: rollback must leave the OLD fact active (not expired with no successor), got {err:?}",
        f.name()
    );
    assert_eq!(
        before,
        after,
        "[{}] resolve_conflict_atomic Err must leave the store byte-identical",
        f.name()
    );
}

/// `prune_atomic` whose edge cascade faults mid-tx ⇒ `Err`, the to-expire fact is
/// still active (rollback). Injected by dropping `edges` so the cascade `UPDATE`
/// faults AFTER the fact-expiry step.
///
/// A non-conforming backend fails this by committing the fact expiry before the
/// cascade fault.
pub async fn prune_atomic_rollback<F: ConformanceBackend>(f: &F) {
    let be = f.make().await;
    let ids = seed_facts(&be, &[new_fact("a"), new_fact("b")]).await;
    // Inject: drop `edges` so prune's cascade UPDATE faults after the fact expiry.
    be.raw_exec("DROP TABLE edges")
        .await
        .expect("drop edges (crash injection)");
    let scored: Vec<(i64, f64)> = ids.iter().map(|&id| (id, 0.0)).collect();
    let err = be
        .prune_atomic(&scored, &[ids[0]], Timestamp::now())
        .await
        .expect_err("prune must fault on the dropped edge cascade");
    // `facts` is intact: the victim must still be active (the tx rolled back).
    let facts = be.list_all_facts().await.expect("list_all_facts");
    let victim = facts
        .iter()
        .find(|x| x.id == ids[0])
        .expect("victim fact still present");
    assert!(
        victim.t_expired.is_none(),
        "[{}] prune_atomic Err must leave the fact active (rollback), got {err:?}",
        f.name()
    );
}

/// `apply_cycle_deltas_atomic` whose final config write faults mid-tx ⇒ `Err`, and NO
/// delta committed across facts, events, AND lineage. The report intentionally writes
/// all three (`Quarantine` ⇒ facts, `TagOutcome` ⇒ an `OutcomeSignal` event, `Promote`
/// ⇒ a lineage row) so EVERY rollback assertion is LOAD-BEARING — a non-atomic backend
/// that committed any delta before the config write faults would leak a fact-expiry, an
/// event, or a lineage row (the review BLOCKER class a partial snapshot would miss). A
/// `Quarantine`-only report would make the event/lineage assertions vacuously true.
///
/// Injected by dropping `config` so the final `set_config(last_dream_cycle_at)` at the
/// END of the transaction faults, AFTER all deltas have run.
pub async fn apply_cycle_deltas_atomic_rollback<F: ConformanceBackend>(f: &F) {
    use me_types::types::{Outcome, PromotionProvenance};
    let be = f.make().await;
    let ids = seed_facts(&be, &[new_fact("victim"), new_fact("promotable")]).await;
    let (fact_id, promotable) = (ids[0], ids[1]);
    // Inject: drop `config` so the final watermark write at tx-end faults.
    be.raw_exec("DROP TABLE config")
        .await
        .expect("drop config (crash injection)");
    let start: me_types::types::Timestamp = "2026-06-16T00:00:00Z".parse().expect("parse start");
    let provenance = PromotionProvenance {
        source_count: 1,
        session_count: 1,
        date_range_start: start,
        date_range_end: start,
        confidence: 0.9,
        method_version: "conformance".into(),
        representative_ids: vec![promotable],
    };
    let report = CycleReport {
        deltas: vec![
            // facts write
            CycleDelta::Quarantine {
                fact_id,
                reason: "conformance".into(),
            },
            // event write (OutcomeSignal)
            CycleDelta::TagOutcome {
                fact_id,
                outcome: Outcome::Negative,
            },
            // lineage write
            CycleDelta::Promote {
                fact_id: promotable,
                provenance,
            },
        ],
        identity: IdentityOutput::empty(),
        metadata: CycleMetadata {
            cycle_id: 1,
            ran_at: start,
            time_window: TimeWindow {
                start,
                end: "2026-06-16T01:00:00Z".parse().expect("parse end"),
            },
            facts_selected: 2,
            method_version: "conformance".into(),
            processed_ids: vec![fact_id, promotable],
        },
        embedding_fingerprint: None,
    };
    let registry = me_storage::UpcasterRegistry::new();
    let err = be
        .apply_cycle_deltas_atomic(&report, DIM, &registry, None)
        .await
        .expect_err("apply must fault on the dropped config write");
    // Targeted reads of the non-dropped tables (config is gone): the Quarantine must
    // have rolled back, and nothing may have leaked into lineage or events.
    let facts = be.list_all_facts().await.expect("list_all_facts");
    let victim = facts
        .iter()
        .find(|x| x.id == fact_id)
        .expect("victim fact still present");
    assert!(
        victim.t_expired.is_none(),
        "[{}] apply_cycle Err must leave the fact un-quarantined (rollback), got {err:?}",
        f.name()
    );
    let mut lineage = Vec::new();
    be.for_each_lineage(&mut |e| {
        lineage.push(e);
        Ok(())
    })
    .await
    .expect("for_each_lineage");
    assert!(
        lineage.is_empty(),
        "[{}] apply_cycle rollback must leak no lineage row",
        f.name()
    );
    let events = be
        .list_events(&me_types::types::EventFilter::default())
        .await
        .expect("list_events");
    assert!(
        events.is_empty(),
        "[{}] apply_cycle rollback must leak no event row",
        f.name()
    );
}

/// A store with facts of three Homes, and the class of the project P under test.
struct Classed {
    be: std::sync::Arc<dyn me_storage::StorageBackend>,
    class: me_types::types::VisibilityClass,
    /// The Homes of the user and of another project.
    elsewhere: [i64; 2],
    /// Captured memories of P, then one the user wrote there.
    own: [i64; 3],
    remembered: i64,
    /// Captured memories of the other project and of the user.
    foreign: [i64; 2],
}

impl Classed {
    async fn new<F: ConformanceBackend>(f: &F) -> Self {
        let be = f.make().await;
        let mut homes = Vec::new();
        for path in ["user:alice", "user:alice/project:p", "user:alice/project:q"] {
            homes.push(be.ensure_scope_path(path).await.expect("ensure Home"));
        }
        let (user, p, q) = (homes[0], homes[1], homes[2]);
        let class = me_types::types::VisibilityClass::of(
            &be.get_scope(p).await.expect("P"),
            &be.get_scope(user).await.expect("the user"),
        )
        .expect("a class");
        let at = |scope_id: i64, content: &str, metadata: serde_json::Value| {
            let mut fact = new_fact(content);
            fact.scope_id = scope_id;
            fact.metadata = metadata;
            fact
        };
        let captured = || serde_json::json!({ "capture": "final_message" });
        let ids = seed_facts(
            &be,
            &[
                at(p, "own a", captured()),
                at(p, "own b", captured()),
                at(p, "own c", captured()),
                at(p, "remembered", serde_json::json!({ "machine": "laptop" })),
                at(q, "of another project", captured()),
                at(user, "of the user", captured()),
            ],
        )
        .await;
        Self {
            be,
            class,
            elsewhere: [user, q],
            own: [ids[0], ids[1], ids[2]],
            remembered: ids[3],
            foreign: [ids[4], ids[5]],
        }
    }

    async fn apply(&self, report: &CycleReport) -> me_types::error::Result<ApplyResult> {
        let registry = me_storage::UpcasterRegistry::new();
        let class = Some(self.class);
        self.be
            .apply_cycle_deltas_atomic(report, DIM, &registry, class)
            .await
            .map(|(result, ..)| result)
    }
}

fn cycle_report(deltas: Vec<CycleDelta>, processed_ids: Vec<i64>) -> CycleReport {
    let start: Timestamp = "2026-06-16T00:00:00Z".parse().expect("parse start");
    CycleReport {
        deltas,
        identity: IdentityOutput::empty(),
        metadata: CycleMetadata {
            cycle_id: 0,
            ran_at: start,
            time_window: TimeWindow { start, end: start },
            facts_selected: processed_ids.len(),
            method_version: "conformance".into(),
            processed_ids,
        },
        embedding_fingerprint: Some(Box::new(fingerprint())),
    }
}

const fn rescore(fact_id: i64) -> CycleDelta {
    CycleDelta::AdjustScore {
        fact_id,
        adjustment: 1,
    }
}

fn quarantine(fact_id: i64) -> CycleDelta {
    CycleDelta::Quarantine {
        fact_id,
        reason: "conformance".into(),
    }
}

fn promote(fact_id: i64) -> CycleDelta {
    let at: Timestamp = "2026-06-16T00:00:00Z".parse().expect("parse instant");
    CycleDelta::Promote {
        fact_id,
        provenance: me_types::types::PromotionProvenance {
            source_count: 1,
            session_count: 1,
            date_range_start: at,
            date_range_end: at,
            confidence: 0.9,
            method_version: "conformance".into(),
            representative_ids: Vec::new(),
        },
    }
}

fn derived_at(scope_id: i64) -> NewFact {
    NewFact::builder("derived", vec![0.1_f32; DIM], FactType::Semantic)
        .scope_id(scope_id)
        .build()
}

fn merge(sources: Vec<i64>, scope_id: i64) -> CycleDelta {
    CycleDelta::Synthesize {
        sources,
        new_fact: derived_at(scope_id),
    }
}

/// `apply_cycle_deltas_atomic` with a class refuses, store unchanged, every report that names a
/// fact of another Home, the user's included, files a new one elsewhere or retires a memory the
/// user wrote.
pub async fn apply_cycle_deltas_atomic_stays_in_its_class<F: ConformanceBackend>(f: &F) {
    use me_types::error::CycleError;

    let store = Classed::new(f).await;
    let home = store.class.home();
    let [own, bystander, _] = store.own;
    let mut refused = Vec::new();
    for id in store.foreign {
        let (old_id, new_id) = (id, own);
        for delta in [
            rescore(id),
            quarantine(id),
            promote(id),
            CycleDelta::TagOutcome {
                fact_id: id,
                outcome: me_types::types::Outcome::Positive,
            },
            CycleDelta::Supersede { old_id, new_id },
            CycleDelta::Supersede {
                old_id: own,
                new_id: id,
            },
            merge(vec![own, id], home),
        ] {
            refused.push((cycle_report(vec![delta], Vec::new()), Some(id)));
        }
        refused.push((cycle_report(Vec::new(), vec![own, id]), Some(id)));
    }
    let [user, q] = store.elsewhere;
    for scope_id in [1, user, q] {
        for delta in [
            CycleDelta::AddFact(derived_at(scope_id)),
            merge(vec![own], scope_id),
        ] {
            refused.push((cycle_report(vec![delta], Vec::new()), None));
        }
    }
    let before = snapshot(&store.be).await;
    for (mut report, fact) in refused {
        // A valid delta comes first: the whole report is refused, not the foreign part.
        report.deltas.insert(0, rescore(bystander));
        let err = store.apply(&report).await.expect_err("it leaves its class");
        assert!(
            matches!(&err, MemoryError::Cycle(CycleError::OutsideClass { fact_id }) if *fact_id == fact),
            "[{}] {:?}: {err:?}",
            f.name(),
            report.deltas
        );
    }
    let theirs = store.remembered;
    for delta in [
        quarantine(theirs),
        CycleDelta::Supersede {
            old_id: theirs,
            new_id: own,
        },
        merge(vec![own, theirs], home),
    ] {
        let report = cycle_report(vec![delta], Vec::new());
        let err = store.apply(&report).await.expect_err("the user's memory");
        assert!(
            matches!(&err, MemoryError::Cycle(CycleError::UserWritten(id)) if *id == theirs),
            "[{}] {:?}: {err:?}",
            f.name(),
            report.deltas
        );
    }
    assert_eq!(
        before,
        snapshot(&store.be).await,
        "[{}] a refused report writes nothing",
        f.name()
    );
}

/// `apply_cycle_deltas_atomic` with a class files what it derives at the Home, marks what was
/// processed, and leaves the store-wide window and history as they were.
pub async fn apply_cycle_deltas_atomic_files_at_its_home<F: ConformanceBackend>(f: &F) {
    let store = Classed::new(f).await;
    let home = store.class.home();
    let [a, b, c] = store.own;
    let processed = vec![a, b, c, store.remembered];
    let deltas = vec![
        promote(a),
        quarantine(b),
        merge(vec![c], home),
        rescore(store.remembered),
    ];
    let result = store
        .apply(&cycle_report(deltas, processed.clone()))
        .await
        .expect("a report of its own Home");
    for id in [result.promoted_fact_ids[0], result.synthesized_fact_ids[0]] {
        let derived = store.be.get_fact(id).await.expect("derived fact");
        assert_eq!(derived.scope_id, home, "[{}] filed at the Home", f.name());
    }
    for id in processed {
        let fact = store.be.get_fact(id).await.expect("processed fact");
        assert!(
            fact.metadata.get("dream_cycle").is_some(),
            "[{}] fact {id} is marked",
            f.name()
        );
    }
    for key in ["last_dream_cycle_at", "dream_cycle_history"] {
        let value = store.be.get_config(key).await.expect("get_config");
        assert_eq!(value, None, "[{}] {key}", f.name());
    }
}

/// `commit_nightly_unit` that fails once its deltas have run (a segment that does not exist) ⇒
/// `Err`: no score, outcome or mark, and no unit kept.
pub async fn commit_nightly_unit_rolls_back<F: ConformanceBackend>(f: &F) {
    let store = Classed::new(f).await;
    let own = store.own[0];
    let at: Timestamp = "2026-06-16T00:00:00Z".parse().expect("parse instant");
    let reported = |delta| ReportedDelta {
        delta,
        ground: "conformance".into(),
        before: None,
    };
    let record = UnitRecord {
        run: at.to_rfc3339(),
        home: store.class.home(),
        backend: "conformance".into(),
        started_at: at,
        ended_at: at,
        failed: None,
        read: vec![own],
        more: true,
        segments: vec![999_999],
        no_summary: Vec::new(),
        applied: vec![
            reported(rescore(own)),
            reported(CycleDelta::TagOutcome {
                fact_id: own,
                outcome: me_types::types::Outcome::Positive,
            }),
        ],
        held: Vec::new(),
        refused: Vec::new(),
        observed: Vec::new(),
        observed_total: 0,
        pairs_complete: true,
    };
    let before = snapshot(&store.be).await;
    let registry = me_storage::UpcasterRegistry::new();
    let err = store
        .be
        .commit_nightly_unit(store.class, &record, DIM, &registry)
        .await
        .expect_err("an absent segment must fail the unit");
    assert!(
        matches!(err, MemoryError::NotFound(_)),
        "[{}] expected NotFound, got {err:?}",
        f.name()
    );
    assert_eq!(
        before,
        snapshot(&store.be).await,
        "[{}] a failed unit writes nothing",
        f.name()
    );
    let backlog = store.be.nightly_backlog().await.expect("nightly_backlog");
    assert_eq!(backlog, [0_i64; 0], "[{}] and keeps no unit", f.name());
}

/// `insert_event_at` whose event insert fails ⇒ `Err`, store identical: no new path.
pub async fn insert_event_at_rolls_back_its_path<F: ConformanceBackend>(f: &F) {
    let be = f.make().await;
    f.refuse_event_inserts(&be)
        .await
        .expect("refuse_event_inserts");
    let before = snapshot(&be).await;
    be.insert_event_at("a/b", &new_event("sess"))
        .await
        .expect_err("a refused event insert must fail the call");
    assert_eq!(
        before,
        snapshot(&be).await,
        "[{}] no path without its event",
        f.name()
    );
}

/// A seeded fact at scope `a` (returned with `a`'s id).
async fn fact_at_a(
    be: &std::sync::Arc<dyn me_storage::StorageBackend>,
    fact: NewFact,
) -> (i64, i64) {
    let a = be.ensure_scope_path("a").await.expect("ensure a");
    let mut fact = fact;
    fact.scope_id = a;
    (seed_facts(be, &[fact]).await[0], a)
}

/// A stale `from`, an expired fact, a fact whose validity ended, and a missing id each give
/// `NotFound`, store identical: no event, no new scope node at either path.
pub async fn move_fact_atomic_refuses_a_stale_source<F: ConformanceBackend>(f: &F) {
    let now = Timestamp::now();
    let be = f.make().await;
    let (id, a) = fact_at_a(&be, new_fact("live")).await;
    let other = be.ensure_scope_path("other").await.unwrap();
    let (expired, _) = fact_at_a(&be, new_fact("expired")).await;
    be.expire_fact(expired, now).await.expect("expire_fact");
    let mut ended = new_fact("ended");
    ended.t_invalid = Some(now - me_types::types::Duration::seconds(1));
    let (ended, _) = fact_at_a(&be, ended).await;
    let before = snapshot(&be).await;
    for (fact, from, what) in [
        (id, other, "a wrong from"),
        (expired, a, "an expired fact"),
        (ended, a, "an ended validity"),
        (999_999, a, "a missing id"),
    ] {
        let err = be
            .move_fact_atomic(fact, from, "x/y", now, "m", &new_fact_event())
            .await
            .expect_err(what);
        assert!(
            matches!(err, MemoryError::NotFound(_)),
            "[{}] {what}: expected NotFound, got {err:?}",
            f.name()
        );
    }
    assert_eq!(
        before,
        snapshot(&be).await,
        "[{}] nothing written",
        f.name()
    );
}

/// A move whose record insert fails ⇒ `Err`, store identical: the fact unmoved, neither path.
pub async fn move_fact_atomic_rolls_back_when_its_record_fails<F: ConformanceBackend>(f: &F) {
    let be = f.make().await;
    let (id, a) = fact_at_a(&be, new_fact("stays")).await;
    f.refuse_event_inserts(&be)
        .await
        .expect("refuse_event_inserts");
    let before = snapshot(&be).await;
    be.move_fact_atomic(id, a, "x/y", Timestamp::now(), "m", &new_fact_event())
        .await
        .expect_err("a refused record must fail the move");
    assert_eq!(
        before,
        snapshot(&be).await,
        "[{}] no move without its record",
        f.name()
    );
}

fn new_fact_event() -> me_types::types::NewEvent {
    super::fixtures::new_event("sess")
}
