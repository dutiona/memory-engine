//! The shipped default [`DreamCycle`] implementation.
//!
//! [`DefaultDreamCycle`] is **pure** and **deterministic**: it reads the cycle's
//! window and emits a [`CycleReport`] of proposed deltas, never writing to the store
//! (the caller applies the report via [`apply_cycle_report`](crate::apply_cycle_report)).
//! Because it makes no LLM call and uses a stable iteration order, it is itself
//! immune to context collapse — the delta vocabulary's collapse-resistance (R7) is
//! for *consumer* implementations.
//!
//! Pipeline:
//! 1. **Select** un-dream-cycled facts in the window.
//! 2. **Propose** each imported how-to note for promotion by itself (ADR-0022 §7), then
//!    **cluster** per [`FactType`] with DBSCAN over embeddings; a cluster whose
//!    representative (highest-importance medoid) clears the per-type P75 importance
//!    threshold yields a [`CycleDelta::Promote`].
//! 3. **Rescore** from outcome history: net `positive − negative` (clamped to ±2)
//!    becomes a [`CycleDelta::AdjustScore`]; a fact with a strong, consistently
//!    negative signal is [`CycleDelta::Quarantine`]d out of retrieval.
//!
//! Consolidation (the engine's 3-pass `consolidate()`) is intentionally **not** run
//! here: it mutates the store, which would break this producer's purity and
//! determinism. Operators schedule consolidation as a separate step.
//! Identity computation (ANCHORS/CORE/PREDICTIONS) is #57; this emits
//! [`IdentityOutput::empty`]. Abstract pattern extraction / synthesized `AddFact`
//! (R9), hierarchical composition (R13), and content-based correction detection are
//! deferred to #578.

use me_types::types::Timestamp;
use std::collections::{HashMap, HashSet};

use me_traits::{CycleCtx, DreamCycle};
use me_types::error::Result;
use me_types::types::cycle_report::{CycleDelta, CycleMetadata, CycleReport, IdentityOutput};
use me_types::types::nightly::folded;
use me_types::types::{DreamCycleConfig, Fact, FactId, FactType, PromotionProvenance, is_how_to};

use crate::dbscan::dbscan;

/// DBSCAN neighbourhood radius in cosine *distance* (cos similarity ≥ 0.85).
/// The per-`FactType` `DreamCycleConfig` ratios are retention ratios, NOT distances,
/// so a fixed `eps` is used here; parametric per-type `eps` is deferred to #578.
const EPS: f32 = 0.15;
/// Minimum points (including the core point) for a DBSCAN cluster.
const MIN_PTS: usize = 3;
/// Negative-outcome count at which a fact (with no positives) is quarantined.
const QUARANTINE_NEGATIVE_THRESHOLD: u32 = 3;
/// Identifier stamped into each report's `method_version`.
const METHOD_VERSION: &str = "dbscan-v1";
/// The `method_version` of a promotion that a how-to tag alone proposed, not a cluster.
const HOW_TO_METHOD_VERSION: &str = "how-to-tag-v1";

/// The shipped pure-Rust DBSCAN dream cycle.
///
/// A full, runnable end-to-end example (add facts → run this cycle → apply the report)
/// needs the `MemoryEngine` facade, which this L3 crate cannot depend on — that
/// back-edge is exactly what the Wave 2 #816 / S5 carve removes. The runnable version
/// lives on `memory_engine::MemoryEngine::run_dream_cycle` in the facade crate, where
/// it is a real, executed doctest.
///
/// The shape, for orientation only (deliberately a `text` block, **not** an `ignore`d
/// doctest: an `ignore`d doctest never runs, so it is coverage fiction — and it still
/// occupies a `--list` entry, which would silently corrupt the anti-#903 count):
///
/// ```text
/// let engine = MemoryEngine::builder(2).build()?;
/// // ... add facts via `engine.add_fact(...)` ...
/// let report = engine.run_dream_cycle(&DefaultDreamCycle::with_defaults()).await?;
/// let applied = engine.apply_cycle_report(&report).await?;
/// ```
#[derive(Debug, Clone)]
pub struct DefaultDreamCycle {
    config: DreamCycleConfig,
}

impl DefaultDreamCycle {
    /// The `method_version` of its reports, for a record that has no report to read it from.
    pub const METHOD_VERSION: &'static str = METHOD_VERSION;

    /// The `method_version` in the provenance of a promotion proposed for a how-to tag alone.
    pub const HOW_TO_METHOD_VERSION: &'static str = HOW_TO_METHOD_VERSION;

    /// Construct with an explicit [`DreamCycleConfig`].
    #[must_use]
    pub const fn new(config: DreamCycleConfig) -> Self {
        Self { config }
    }

    /// Construct with the default configuration (Episodic=0.2 / Semantic=0.8 /
    /// Procedural=0.8 retention, P75 promotion percentile).
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(DreamCycleConfig::default())
    }
}

impl Default for DefaultDreamCycle {
    fn default() -> Self {
        Self::with_defaults()
    }
}

/// Nearest-rank percentile of a slice (ascending). Empty → 0.0.
fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    // Defensive clamp: a consumer-supplied `DreamCycleConfig.promotion_percentile`
    // is not guaranteed validated, and an out-of-range value would index wrongly.
    let p = p.clamp(0.0, 1.0);
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let idx = ((p * (v.len() - 1) as f64).round() as usize).min(v.len() - 1);
    v[idx]
}

/// One memory for each text of `bucket`, in the order the texts first appear (#1403).
///
/// A group counts texts, not memories: copies of one text, folded as the retirement rule folds
/// them, are one point, carried by the most important of them (the smallest ID on a tie). The
/// order is the bucket's, never a hash map's, so the clusters stay deterministic.
fn one_for_each_text<'a>(bucket: &[&'a Fact]) -> Vec<&'a Fact> {
    let mut texts: HashMap<String, usize> = HashMap::new();
    let mut carriers: Vec<&Fact> = Vec::new();
    for &fact in bucket {
        let place = *texts.entry(folded(&fact.content)).or_insert(carriers.len());
        match carriers.get_mut(place) {
            None => carriers.push(fact),
            Some(carrier) => {
                let better = fact
                    .base_importance
                    .total_cmp(&carrier.base_importance)
                    .then(carrier.id.cmp(&fact.id))
                    .is_gt();
                if better {
                    *carrier = fact;
                }
            }
        }
    }
    carriers
}

/// Build a promotion provenance envelope describing a cluster.
fn cluster_provenance(cluster: &[FactId], by_id: &HashMap<FactId, &Fact>) -> PromotionProvenance {
    let members: Vec<&Fact> = cluster
        .iter()
        .filter_map(|id| by_id.get(id).copied())
        .collect();
    let start = members
        .iter()
        .map(|f| f.t_created)
        .min()
        .unwrap_or_else(Timestamp::now);
    let end = members
        .iter()
        .map(|f| f.t_created)
        .max()
        .unwrap_or_else(Timestamp::now);
    let mut representative_ids = cluster.to_vec();
    representative_ids.truncate(5);
    #[allow(clippy::cast_possible_truncation)]
    let source_count = cluster.len() as u32;
    #[allow(clippy::cast_precision_loss)]
    let confidence = 1.0 - 1.0 / (cluster.len() as f64);
    PromotionProvenance {
        source_count,
        session_count: 1, // best-effort in v1
        date_range_start: start,
        date_range_end: end,
        confidence,
        method_version: METHOD_VERSION.to_owned(),
        representative_ids,
    }
}

// NOTE — the recursion trap (see crate-root doc) does not reach here: this impl calls
// `ctx.*`, where `ctx: &dyn CycleCtx` is a PARAMETER, not `self`. There is no same-name
// inherent-vs-trait ambiguity to resolve at all.
#[async_trait::async_trait]
impl DreamCycle for DefaultDreamCycle {
    async fn run(&self, ctx: &dyn CycleCtx) -> Result<CycleReport> {
        let window = ctx.time_window();
        let facts = ctx.list_undreamt_in_period(window).await?;
        let processed_ids: Vec<FactId> = facts.iter().map(|f| f.id).collect();
        let by_id: HashMap<FactId, &Fact> = facts.iter().map(|f| (f.id, f)).collect();

        let mut deltas: Vec<CycleDelta> = Vec::new();
        let mut promoted: HashSet<FactId> = HashSet::new();

        // 2a. An imported how-to note is a candidate by itself, whatever its neighbours weigh.
        for fact in facts.iter().filter(|fact| is_how_to(&fact.metadata)) {
            deltas.push(CycleDelta::Promote {
                fact_id: fact.id,
                provenance: PromotionProvenance {
                    source_count: 1,
                    session_count: 1,
                    date_range_start: fact.t_created,
                    date_range_end: fact.t_created,
                    confidence: 1.0,
                    method_version: HOW_TO_METHOD_VERSION.to_owned(),
                    representative_ids: vec![fact.id],
                },
            });
            promoted.insert(fact.id);
        }

        // 2b. Per-FactType DBSCAN → promotion candidates.
        for fact_type in [FactType::Episodic, FactType::Semantic, FactType::Procedural] {
            let bucket: Vec<&Fact> = facts.iter().filter(|f| f.fact_type == fact_type).collect();
            if bucket.len() < MIN_PTS {
                continue;
            }
            let importances: Vec<f64> = bucket.iter().map(|f| f.base_importance).collect();
            let p75 = percentile(&importances, self.config.promotion_percentile);

            let carriers = one_for_each_text(&bucket);
            let points: Vec<(FactId, &[f32])> = carriers
                .iter()
                .map(|f| (f.id, f.embedding.as_slice()))
                .collect();
            for cluster in dbscan(&points, EPS, MIN_PTS) {
                // Representative = highest-importance member (medoid proxy), ties broken
                // by smallest fact id so the choice is deterministic regardless of the
                // input's tie ordering.
                let Some(&medoid) = cluster.iter().max_by(|a, b| {
                    by_id[a]
                        .base_importance
                        .partial_cmp(&by_id[b].base_importance)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.cmp(a)) // smaller id wins the tie
                }) else {
                    continue;
                };
                // A how-to note that leads its cluster is already proposed.
                if !promoted.contains(&medoid) && by_id[&medoid].base_importance >= p75 {
                    deltas.push(CycleDelta::Promote {
                        fact_id: medoid,
                        provenance: cluster_provenance(&cluster, &by_id),
                    });
                    promoted.insert(medoid);
                }
            }
        }

        // 3. Outcome-driven rescoring + quarantine (skip facts already promoted).
        // Batch-fetch outcome counts in one query (not N+1); a fact with no recorded
        // outcomes is absent from the map → default (zeros). Already-promoted facts are
        // skipped in the loop below, so omit them from the query too.
        let outcome_ids: Vec<FactId> = facts
            .iter()
            .map(|f| f.id)
            .filter(|id| !promoted.contains(id))
            .collect();
        let outcome_counts = ctx.outcome_counts_batch(&outcome_ids).await?;
        for fact in &facts {
            if promoted.contains(&fact.id) {
                continue;
            }
            let counts = outcome_counts.get(&fact.id).copied().unwrap_or_default();
            if counts.positive == 0 && counts.negative >= QUARANTINE_NEGATIVE_THRESHOLD {
                deltas.push(CycleDelta::Quarantine {
                    fact_id: fact.id,
                    reason: "consistent negative outcomes".to_owned(),
                });
                continue;
            }
            let net = i64::from(counts.positive) - i64::from(counts.negative);
            if net != 0 {
                #[allow(clippy::cast_possible_truncation)]
                let adjustment = net.clamp(-2, 2) as i16;
                deltas.push(CycleDelta::AdjustScore {
                    fact_id: fact.id,
                    adjustment,
                });
            }
        }

        let cycle_id = ctx
            .prior_reports()
            .iter()
            .map(|m| m.cycle_id)
            .max()
            .map_or(0, |m| m + 1);

        Ok(CycleReport {
            deltas,
            identity: IdentityOutput::empty(),
            metadata: CycleMetadata {
                cycle_id,
                ran_at: Timestamp::now(),
                time_window: window,
                facts_selected: facts.len(),
                method_version: METHOD_VERSION.to_owned(),
                processed_ids,
            },
            embedding_fingerprint: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cognitive::run_dream_cycle;
    use crate::test_support::TestEngine;
    use me_types::types::Outcome;
    use serde_json::json;

    const DIM: usize = 4;

    #[tokio::test]
    async fn dense_cluster_yields_a_promote_delta() {
        let engine = TestEngine::new(DIM).await;
        // Three identical-embedding Semantic facts → one DBSCAN cluster of 3.
        for i in 0..3 {
            engine
                .add_typed(&format!("pattern {i}"), FactType::Semantic, 0.8)
                .await;
        }
        let report = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        let promotes = report
            .deltas
            .iter()
            .filter(|d| matches!(d, CycleDelta::Promote { .. }))
            .count();
        assert_eq!(
            promotes, 1,
            "expected one promotion, deltas: {:?}",
            report.deltas
        );
        assert_eq!(report.metadata.facts_selected, 3);
    }

    /// The promotions of a report: the memory and the method that proposed it.
    fn promotions(report: &CycleReport) -> Vec<(FactId, &str)> {
        report
            .deltas
            .iter()
            .filter_map(|delta| match delta {
                CycleDelta::Promote {
                    fact_id,
                    provenance,
                } => Some((*fact_id, provenance.method_version.as_str())),
                _ => None,
            })
            .collect()
    }

    /// One of 24 directions no two of which are neighbours: the 8 axes and the 16 diagonals of
    /// the store's four dimensions, at least 60 degrees apart.
    fn apart(n: usize) -> Vec<f32> {
        if n < 8 {
            let mut vector = vec![0.0; DIM];
            vector[n / 2] = if n % 2 == 0 { 1.0 } else { -1.0 };
            return vector;
        }
        (0..DIM)
            .map(|bit| if (n - 8) >> bit & 1 == 0 { 0.5 } else { -0.5 })
            .collect()
    }

    /// ADR-0022 §7: a how-to tag makes a memory a candidate by itself, whatever the importance
    /// of the memories around it and with no cluster at all.
    #[tokio::test]
    async fn a_how_to_note_is_proposed_whatever_its_neighbours_weigh() {
        let engine = TestEngine::new(DIM).await;
        for n in 0..21 {
            engine
                .add_episodic(&format!("captured {n}"), 0.5, apart(n), json!({}))
                .await;
        }
        let tagged = |concept: &str| json!({ "concepts": ["what-changed", concept] });
        let heavier = engine
            .add_episodic("a gotcha", 0.6, apart(21), tagged("gotcha"))
            .await;
        let level = engine
            .add_episodic("a pattern", 0.5, apart(22), tagged("pattern"))
            .await;
        engine
            .add_episodic("a change", 0.9, apart(23), tagged("discovery"))
            .await;
        let report = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        assert_eq!(
            promotions(&report),
            [(heavier, "how-to-tag-v1"), (level, "how-to-tag-v1")]
        );
        assert_eq!(report.deltas.len(), 2, "{:?}", report.deltas);
        let CycleDelta::Promote { provenance, .. } = &report.deltas[0] else {
            panic!("{:?}", report.deltas);
        };
        assert_eq!((provenance.source_count, provenance.session_count), (1, 1));
        assert_eq!(provenance.representative_ids, [heavier]);
        assert_eq!(provenance.date_range_start, provenance.date_range_end);
        assert!((provenance.confidence - 1.0).abs() < f64::EPSILON);
    }

    /// A cluster led by a how-to note proposes it once, as the how-to note; a cluster led by
    /// another memory still proposes its own.
    #[tokio::test]
    async fn a_tagged_medoid_is_proposed_once() {
        let engine = TestEngine::new(DIM).await;
        let near = |n: usize| {
            let mut vector = apart(0);
            vector[1] = 0.01 * f32::from(u8::try_from(n).unwrap());
            vector
        };
        let lead = engine
            .add_episodic("the lead", 0.8, near(0), json!({ "concepts": ["pattern"] }))
            .await;
        for n in 1..3 {
            engine
                .add_episodic(&format!("beside {n}"), 0.5, near(n), json!({}))
                .await;
        }
        let report = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        assert_eq!(promotions(&report), [(lead, "how-to-tag-v1")]);

        // The tagged memory is not the heaviest of its cluster: both are proposed.
        let engine = TestEngine::new(DIM).await;
        let tagged = engine
            .add_episodic("tagged", 0.5, near(0), json!({ "concepts": ["pattern"] }))
            .await;
        let heaviest = engine
            .add_episodic("heaviest", 0.8, near(1), json!({}))
            .await;
        engine.add_episodic("third", 0.5, near(2), json!({})).await;
        let report = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        assert_eq!(
            promotions(&report),
            [(tagged, "how-to-tag-v1"), (heaviest, "dbscan-v1")]
        );
    }

    #[tokio::test]
    async fn negative_outcomes_rescore_down() {
        let engine = TestEngine::new(DIM).await;
        let id = engine.add_typed("lone fact", FactType::Episodic, 0.5).await;
        engine.record_outcome(id, Outcome::Negative).await;
        engine.record_outcome(id, Outcome::Negative).await;
        let report = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        // single fact → no cluster (min_pts=3) → only the rescore delta.
        assert!(report.deltas.iter().any(|d| matches!(
            d,
            CycleDelta::AdjustScore { fact_id, adjustment: -2 } if *fact_id == id
        )));
    }

    #[tokio::test]
    async fn consistent_negative_outcomes_quarantine() {
        let engine = TestEngine::new(DIM).await;
        let id = engine.add_typed("bad fact", FactType::Episodic, 0.5).await;
        for _ in 0..3 {
            engine.record_outcome(id, Outcome::Negative).await;
        }
        let report = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        assert!(report.deltas.iter().any(|d| matches!(
            d,
            CycleDelta::Quarantine { fact_id, .. } if *fact_id == id
        )));
    }

    /// The provenance of each promotion from a group, in the report's order.
    fn groups(report: &CycleReport) -> Vec<&PromotionProvenance> {
        report
            .deltas
            .iter()
            .filter_map(|delta| match delta {
                CycleDelta::Promote { provenance, .. }
                    if provenance.method_version == METHOD_VERSION =>
                {
                    Some(provenance)
                }
                _ => None,
            })
            .collect()
    }

    async fn cycle(engine: &TestEngine) -> CycleReport {
        run_dream_cycle(engine.ctx(), engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap()
    }

    /// #1403: copies of one text, folded as the retirement rule folds them, are one text: they
    /// agree with nobody.
    #[tokio::test]
    async fn copies_of_one_text_are_no_group() {
        let engine = TestEngine::new(DIM).await;
        for text in ["use ninja", "use ninja", "Use  Ninja\n"] {
            engine.add_typed(text, FactType::Semantic, 0.8).await;
        }
        let report = cycle(&engine).await;
        assert!(groups(&report).is_empty(), "{:?}", report.deltas);
    }

    #[tokio::test]
    async fn a_group_of_two_texts_and_copies_is_no_group() {
        let engine = TestEngine::new(DIM).await;
        for text in ["use ninja", "use ninja", "use ninja", "use make"] {
            engine.add_typed(text, FactType::Semantic, 0.8).await;
        }
        let report = cycle(&engine).await;
        assert!(groups(&report).is_empty(), "{:?}", report.deltas);
    }

    /// #1403: three texts make a group, and a copy of one of them adds nothing to its count.
    #[tokio::test]
    async fn a_copy_adds_nothing_to_a_group() {
        let engine = TestEngine::new(DIM).await;
        let mut ids = Vec::new();
        for text in ["pattern 0", "pattern 1", "pattern 2", "Pattern  0"] {
            ids.push(engine.add_typed(text, FactType::Semantic, 0.8).await);
        }
        let report = cycle(&engine).await;
        let groups = groups(&report);
        let [group] = groups.as_slice() else {
            panic!("one promotion: {:?}", report.deltas);
        };
        assert_eq!(group.source_count, 3, "three texts, not four memories");
        assert!((group.confidence - (1.0 - 1.0 / 3.0)).abs() < 1e-9);
        // One memory for each text: the first three, the copy of the first left out.
        assert_eq!(group.representative_ids, ids[..3]);
    }

    /// The memory that stands for a text is its most important copy, wherever it comes in the
    /// bucket; with equal importance, the smallest ID.
    #[tokio::test]
    async fn a_text_is_carried_by_its_most_important_copy() {
        let engine = TestEngine::new(DIM).await;
        let weak = engine.add_typed("pattern 0", FactType::Semantic, 0.5).await;
        let one = engine.add_typed("pattern 1", FactType::Semantic, 0.8).await;
        let two = engine.add_typed("pattern 2", FactType::Semantic, 0.8).await;
        let strong = engine
            .add_typed("Pattern  0", FactType::Semantic, 0.9)
            .await;
        let report = cycle(&engine).await;
        let groups = groups(&report);
        let [group] = groups.as_slice() else {
            panic!("one promotion: {:?}", report.deltas);
        };
        // The text's place is its first copy's; the memory is the stronger, later copy.
        assert_eq!(group.representative_ids, [strong, one, two]);
        assert!(!group.representative_ids.contains(&weak));
        // And that copy, the most important of the group, is the one promoted.
        assert_eq!(promotions(&report), [(strong, METHOD_VERSION)]);
    }

    /// The rule on a bucket built by hand, whatever order the store reads in: a weaker copy that
    /// comes first gives way to a stronger one, and of two equal copies the smaller ID stays.
    #[tokio::test]
    async fn a_later_stronger_copy_replaces_the_first() {
        let engine = TestEngine::new(DIM).await;
        let weak = engine.add_typed("pattern 0", FactType::Semantic, 0.5).await;
        let strong = engine
            .add_typed("Pattern  0", FactType::Semantic, 0.9)
            .await;
        let twin = engine.add_typed("PATTERN 0", FactType::Semantic, 0.9).await;
        let other = engine.add_typed("pattern 1", FactType::Semantic, 0.8).await;
        let mut facts = Vec::new();
        for id in [weak, twin, other, strong] {
            facts.push(engine.storage.get_fact(id).await.unwrap());
        }
        let bucket: Vec<&Fact> = facts.iter().collect();
        let carriers: Vec<FactId> = one_for_each_text(&bucket).iter().map(|f| f.id).collect();
        // The first text keeps its place; `twin` replaced `weak`, then `strong`, which has the
        // same importance and a smaller ID, replaced `twin`.
        assert_eq!(carriers, [strong, other]);
    }

    /// A group of more than five texts counts them all and names five: the provenance's own cap.
    #[tokio::test]
    async fn a_large_group_counts_every_text_and_names_five() {
        let engine = TestEngine::new(DIM).await;
        let mut ids = Vec::new();
        for n in 0..6 {
            let text = format!("pattern {n}");
            ids.push(engine.add_typed(&text, FactType::Semantic, 0.8).await);
            engine
                .add_typed(&text.to_uppercase(), FactType::Semantic, 0.8)
                .await;
        }
        let report = cycle(&engine).await;
        let groups = groups(&report);
        let [group] = groups.as_slice() else {
            panic!("one promotion: {:?}", report.deltas);
        };
        assert_eq!(group.source_count, 6, "six texts, not twelve memories");
        assert_eq!(group.representative_ids, ids[..5]);
    }

    #[tokio::test]
    async fn run_is_deterministic_on_deltas() {
        let engine = TestEngine::new(DIM).await;
        for i in 0..3 {
            engine
                .add_typed(&format!("p {i}"), FactType::Semantic, 0.8)
                .await;
        }
        let a = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        let b = run_dream_cycle(engine.ctx(), &engine, &DefaultDreamCycle::with_defaults())
            .await
            .unwrap();
        assert_eq!(
            a.deltas, b.deltas,
            "deltas must be deterministic across runs"
        );
    }
}
