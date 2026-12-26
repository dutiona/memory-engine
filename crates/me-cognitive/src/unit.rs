//! A dream cycle over one visibility class (ADR-0022 §3, #1277): [`run_unit_cycle`].
//!
//! A unit gets its own [`DreamCtx`], over the storage port and its class, and is never handed the
//! engine's, whose methods read and write the whole store. What it proposes is applied by
//! [`apply_in`](crate::apply_in), which refuses a report that leaves the class.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use me_storage::{FactFilter, MemoryCtx};
use me_traits::{
    ConsolidationConfig, ConsolidationStats, DreamCtx, DreamCycle, EmbeddingProvider,
    SummaryGenerator,
};
use me_types::error::{CycleError, MemoryError, Result};
use me_types::limits::MAX_UNIT_FACTS;
use me_types::types::pruning::{PrunePolicy, PruneStats};
use me_types::types::search::{SearchQuery, SearchResult};
use me_types::types::{
    Fact, FactId, MemoryKind, OutcomeCounts, PromoteRequest, PromotionResult, Timestamp,
    VisibilityClass,
};

use crate::{CycleContext, CycleDelta, CycleReport, TimeWindow};

/// The **unapplied** report of one unit, with the class it was made in.
///
/// Only [`run_unit_cycle`] makes one, so a report is never applied under another class.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitReport {
    class: VisibilityClass,
    report: CycleReport,
    refused: Vec<CycleDelta>,
    more: bool,
}

impl UnitReport {
    /// The class the unit ran in.
    #[must_use]
    pub const fn class(&self) -> VisibilityClass {
        self.class
    }

    /// What the cycle proposes, without the retirements a unit may not propose.
    #[must_use]
    pub const fn report(&self) -> &CycleReport {
        &self.report
    }

    /// The retirements the cycle proposed and a unit may not propose: each names a memory that
    /// was not captured in the Home (ADR-0022 §5).
    #[must_use]
    pub fn refused(&self) -> &[CycleDelta] {
        &self.refused
    }

    /// Whether the unit read as many memories as one unit takes
    /// ([`MAX_UNIT_FACTS`]), so more may remain.
    #[must_use]
    pub const fn more(&self) -> bool {
        self.more
    }
}

/// Run `cycle` over the memories of `class` alone. What it is shown, may call and may propose is
/// on the facade's `MemoryEngine::run_unit_cycle`.
///
/// # Errors
///
/// Returns `MemoryError::ReadOnly` if the engine is read-only, or a store or cycle error.
pub async fn run_unit_cycle(
    ctx: MemoryCtx<'_>,
    class: VisibilityClass,
    cycle: &dyn DreamCycle,
) -> Result<UnitReport> {
    ctx.ensure_open()?;
    ctx.ensure_writable()?;
    let window = until_now();
    let prior_wisdom = ctx
        .storage
        .list_pinned_facts(&class.readable(), None)
        .await?;
    let unit = UnitCtx {
        ctx,
        class,
        more: AtomicBool::new(false),
    };
    let cycle_ctx = CycleContext::new(&unit, prior_wisdom, Vec::new(), window);
    let mut report = cycle.run(&cycle_ctx).await?;
    let refused = unit.keep_what_may_be_retired(&mut report).await?;
    let more = unit.more.load(Ordering::Relaxed);
    Ok(UnitReport {
        class,
        report,
        refused,
        more,
    })
}

/// Everything up to now.
fn until_now() -> TimeWindow {
    TimeWindow {
        start: Timestamp::from_timestamp(0, 0).expect("unix epoch is a valid timestamp"),
        end: Timestamp::now(),
    }
}

/// The memories `delta` retires.
fn retired(delta: &CycleDelta) -> &[FactId] {
    match delta {
        CycleDelta::Quarantine { fact_id: id, .. } | CycleDelta::Supersede { old_id: id, .. } => {
            std::slice::from_ref(id)
        }
        CycleDelta::Synthesize { sources, .. } => sources,
        _ => &[],
    }
}

/// What a unit's cycle may call.
struct UnitCtx<'a> {
    ctx: MemoryCtx<'a>,
    class: VisibilityClass,
    /// Set when a read reaches the unit's bound.
    more: AtomicBool,
}

impl UnitCtx<'_> {
    /// The active facts among `ids` that are filed at the unit's Home.
    async fn own(&self, ids: &[FactId]) -> Result<HashMap<FactId, Fact>> {
        let filter = FactFilter::new().scope_ids([self.class.home()]);
        self.ctx.storage.get_facts(ids, &filter).await
    }

    /// Take out of `report` the retirements a unit may not propose, and return them.
    async fn keep_what_may_be_retired(&self, report: &mut CycleReport) -> Result<Vec<CycleDelta>> {
        let ids: Vec<FactId> = report.deltas.iter().flat_map(retired).copied().collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let own = self.own(&ids).await?;
        let refused = report.deltas.extract_if(.., |delta| {
            !retired(delta).iter().all(|id| {
                own.get(id)
                    .is_some_and(|fact| MemoryKind::of(fact).is_captured())
            })
        });
        Ok(refused.collect())
    }
}

const fn refused<T>(capability: &'static str) -> Result<T> {
    Err(MemoryError::Cycle(CycleError::UnitCapability(capability)))
}

#[async_trait::async_trait]
impl DreamCtx for UnitCtx<'_> {
    async fn list_undreamt_in_period(&self, window: TimeWindow) -> Result<Vec<Fact>> {
        // Both bounds are the window's end, which selects what is valid then. The port's period
        // is an overlap: over the whole window, ended memories would take a share of the bound.
        let facts = self
            .ctx
            .storage
            .list_undreamt_facts_in_period(
                window.end,
                window.end,
                &[self.class.home()],
                None,
                Some(MAX_UNIT_FACTS),
            )
            .await?;
        self.more
            .fetch_or(facts.len() == MAX_UNIT_FACTS, Ordering::Relaxed);
        Ok(facts)
    }

    async fn outcome_counts_batch(
        &self,
        fact_ids: &[FactId],
    ) -> Result<HashMap<FactId, OutcomeCounts>> {
        let own: Vec<FactId> = self.own(fact_ids).await?.into_keys().collect();
        self.ctx.storage.count_outcome_signals_batch(&own).await
    }

    async fn query(&self, _query: &SearchQuery) -> Result<Vec<SearchResult>> {
        refused("query")
    }

    async fn list_active_facts(&self, _limit: Option<usize>) -> Result<Vec<Fact>> {
        refused("list_active_facts")
    }

    async fn get_fact(&self, _id: FactId) -> Result<Fact> {
        refused("get_fact")
    }

    async fn consolidate(
        &self,
        _generator: Arc<dyn SummaryGenerator>,
        _embedder: Arc<dyn EmbeddingProvider>,
        _config: &ConsolidationConfig,
    ) -> Result<ConsolidationStats> {
        refused("consolidate")
    }

    async fn prune(&self, _policy: &PrunePolicy) -> Result<PruneStats> {
        refused("prune")
    }

    async fn promote(&self, _req: &PromoteRequest) -> Result<PromotionResult> {
        refused("promote")
    }

    async fn outcome_counts(&self, _fact_id: FactId) -> Result<OutcomeCounts> {
        refused("outcome_counts")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestEngine;
    use crate::{DefaultDreamCycle, apply_in};
    use me_traits::CycleCtx;
    use me_types::limits::MAX_UNIT_FACTS;
    use me_types::types::{Duration, FactType, NewFact};

    const DIM: usize = 4;

    async fn unit() -> (TestEngine, VisibilityClass) {
        let engine = TestEngine::new(DIM).await;
        engine.stamp_identity().await;
        let p = engine
            .storage
            .ensure_scope_path("user:alice/project:p")
            .await
            .unwrap();
        let home = engine.storage.get_scope(p).await.unwrap();
        let user = engine
            .storage
            .get_scope(home.parent_id.unwrap())
            .await
            .unwrap();
        (engine, VisibilityClass::of(&home, &user).unwrap())
    }

    async fn add(
        engine: &TestEngine,
        class: VisibilityClass,
        content: &str,
        ended: Option<Timestamp>,
    ) -> FactId {
        let mut fact = NewFact::builder(content, vec![0.1; DIM], FactType::Semantic)
            .scope_id(class.home())
            .metadata(serde_json::json!({ "capture": "final_message" }))
            .build();
        fact.t_invalid = ended;
        engine.storage.insert_fact(&fact).await.unwrap()
    }

    async fn run(engine: &TestEngine, class: VisibilityClass) -> UnitReport {
        run_unit_cycle(engine.ctx(), class, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_second_run_selects_nothing() {
        let (engine, class) = unit().await;
        for i in 0..3 {
            add(&engine, class, &format!("pattern {i}"), None).await;
        }
        let first = run(&engine, class).await;
        let applied = apply_in(
            engine.ctx(),
            &engine.graph,
            &engine.upcaster_registry,
            Some(first.class()),
            first.report(),
        )
        .await
        .unwrap();
        assert_eq!(applied.promoted, 1);

        let second = run(&engine, class).await;
        assert_eq!(second.report().metadata.processed_ids, [0; 0]);
        assert_eq!(second.report().deltas, []);

        let late = add(&engine, class, "a late memory", None).await;
        let third = run(&engine, class).await;
        assert_eq!(third.report().metadata.processed_ids, [late]);
    }

    #[tokio::test]
    async fn a_fact_whose_validity_ended_is_not_selected() {
        let (engine, class) = unit().await;
        let now = Timestamp::now();
        add(&engine, class, "ended", Some(now - Duration::hours(1))).await;
        let valid = add(&engine, class, "valid", Some(now + Duration::hours(1))).await;
        let ran = run(&engine, class).await;
        assert_eq!(ran.report().metadata.processed_ids, [valid]);
    }

    #[tokio::test]
    async fn a_unit_takes_at_most_its_bound_and_the_next_takes_the_rest() {
        let (engine, class) = unit().await;
        let mut ids = Vec::new();
        for i in 0..MAX_UNIT_FACTS + 3 {
            ids.push(add(&engine, class, &format!("pattern {i}"), None).await);
        }
        let first = run(&engine, class).await;
        assert_eq!(first.report().metadata.processed_ids, ids[..MAX_UNIT_FACTS]);
        assert!(first.more());
        apply_in(
            engine.ctx(),
            &engine.graph,
            &engine.upcaster_registry,
            Some(first.class()),
            first.report(),
        )
        .await
        .unwrap();

        let second = run(&engine, class).await;
        assert_eq!(
            second.report().metadata.processed_ids,
            ids[MAX_UNIT_FACTS..]
        );
        assert!(!second.more());
    }

    #[tokio::test]
    async fn ended_memories_never_fill_a_units_share() {
        let (engine, class) = unit().await;
        let ended = Timestamp::now() - Duration::hours(1);
        for i in 0..MAX_UNIT_FACTS {
            add(&engine, class, &format!("ended {i}"), Some(ended)).await;
        }
        let valid = add(&engine, class, "valid", None).await;
        let ran = run(&engine, class).await;
        assert_eq!(ran.report().metadata.processed_ids, [valid]);
        assert!(!ran.more());
    }

    /// Proposes to quarantine every memory it is shown.
    struct QuarantineAll;

    #[async_trait::async_trait]
    impl DreamCycle for QuarantineAll {
        async fn run(&self, ctx: &dyn CycleCtx) -> Result<CycleReport> {
            let mut report = DefaultDreamCycle::with_defaults().run(ctx).await?;
            report.deltas = report
                .metadata
                .processed_ids
                .iter()
                .map(|&id| quarantine(id))
                .collect();
            Ok(report)
        }
    }

    fn quarantine(fact_id: FactId) -> CycleDelta {
        CycleDelta::Quarantine {
            fact_id,
            reason: "test".to_owned(),
        }
    }

    #[tokio::test]
    async fn a_refused_retirement_is_in_the_unit_report() {
        let (engine, class) = unit().await;
        let written = NewFact::builder("the user wrote this", vec![0.1; DIM], FactType::Semantic)
            .scope_id(class.home())
            .build();
        let written = engine.storage.insert_fact(&written).await.unwrap();
        let captured = add(&engine, class, "captured", None).await;

        let ran = run_unit_cycle(engine.ctx(), class, &QuarantineAll)
            .await
            .unwrap();
        assert_eq!(ran.report().deltas, [quarantine(captured)]);
        assert_eq!(ran.refused(), [quarantine(written)]);
    }

    #[tokio::test]
    async fn a_read_only_engine_runs_no_unit() {
        let (engine, class) = unit().await;
        let cycle = DefaultDreamCycle::with_defaults();
        let refused = run_unit_cycle(engine.ctx_read_only(), class, &cycle).await;
        assert!(matches!(refused, Err(MemoryError::ReadOnly)));
    }
}
