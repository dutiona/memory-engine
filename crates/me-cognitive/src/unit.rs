//! A dream cycle over one visibility class (ADR-0022 §3, #1277): [`run_unit_cycle`].
//!
//! A unit gets its own [`DreamCtx`], over the storage port and its class, and is never handed the
//! engine's, whose methods read and write the whole store. What it proposes is applied by
//! [`apply_unit_deltas`](crate::apply_unit_deltas), which refuses a report that leaves the class.

use std::collections::HashMap;
use std::sync::Arc;

use me_storage::{FactFilter, MemoryCtx};
use me_traits::{
    ConsolidationConfig, ConsolidationStats, DreamCtx, DreamCycle, EmbeddingProvider,
    SummaryGenerator,
};
use me_types::error::{CycleError, MemoryError, Result};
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
}

/// Run `cycle` over the memories of `class` alone.
///
/// - The window is every valid memory of the Home that no cycle has processed yet. It has no
///   start: the `dream_cycle` mark leaves out what was processed.
/// - The prior wisdom is the pinned memories of the Home and, as context, of the user.
/// - The cycle's other [`DreamCtx`] methods are refused with [`CycleError::UnitCapability`], and
///   outcome counts are answered for the Home's memories only.
/// - A delta that would retire a memory the service did not capture is taken out of the report:
///   the user wrote it (ADR-0022 §5).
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
    let unit = UnitCtx { ctx, class };
    let cycle_ctx = CycleContext::new(&unit, prior_wisdom, Vec::new(), window);
    let mut report = cycle.run(&cycle_ctx).await?;
    unit.keep_what_may_be_retired(&mut report).await?;
    Ok(UnitReport { class, report })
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
}

impl UnitCtx<'_> {
    /// The active facts among `ids` that are filed at the unit's Home.
    async fn own(&self, ids: &[FactId]) -> Result<HashMap<FactId, Fact>> {
        let filter = FactFilter::new().scope_ids([self.class.home()]);
        self.ctx.storage.get_facts(ids, &filter).await
    }

    async fn keep_what_may_be_retired(&self, report: &mut CycleReport) -> Result<()> {
        let ids: Vec<FactId> = report.deltas.iter().flat_map(retired).copied().collect();
        if ids.is_empty() {
            return Ok(());
        }
        let own = self.own(&ids).await?;
        report.deltas.retain(|delta| {
            let kept = retired(delta).iter().all(|id| {
                own.get(id)
                    .is_some_and(|fact| MemoryKind::of(fact).is_captured())
            });
            if !kept {
                tracing::info!(
                    home = self.class.home(),
                    facts = ?retired(delta),
                    "a proposed retirement was taken out: it names a memory that was not captured \
                     in this Home"
                );
            }
            kept
        });
        Ok(())
    }
}

const fn refused<T>(capability: &'static str) -> Result<T> {
    Err(MemoryError::Cycle(CycleError::UnitCapability(capability)))
}

#[async_trait::async_trait]
impl DreamCtx for UnitCtx<'_> {
    async fn list_undreamt_in_period(&self, window: TimeWindow) -> Result<Vec<Fact>> {
        let mut facts = self
            .ctx
            .storage
            .list_undreamt_facts_in_period(window.start, window.end, &[self.class.home()], None)
            .await?;
        // The port's period is an overlap, so a memory whose validity ended inside it is listed.
        facts.retain(|fact| fact.t_invalid.is_none_or(|end| end > window.end));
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
    use crate::{DefaultDreamCycle, apply_unit_deltas};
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
        let applied = apply_unit_deltas(
            engine.ctx(),
            &engine.graph,
            &engine.upcaster_registry,
            first.class(),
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
    async fn a_read_only_engine_runs_no_unit() {
        let (engine, class) = unit().await;
        let cycle = DefaultDreamCycle::with_defaults();
        let refused = run_unit_cycle(engine.ctx_read_only(), class, &cycle).await;
        assert!(matches!(refused, Err(MemoryError::ReadOnly)));
    }
}
