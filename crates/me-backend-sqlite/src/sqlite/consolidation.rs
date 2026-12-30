//! `impl ConsolidationStore for SqliteBackend` — delegates to [`SummaryStore`]
//! and [`LineageStore`], the concrete SQL owners of the `summaries` and `lineage`
//! tables.
//!
//! **Conn selection rule:**
//! - `insert_*` / `delete_*` → [`super::SqliteBackend::block_write`].
//! - `get_*` / `list_*` / `has_*` / `for_each_*` →
//!   [`super::SqliteBackend::block_read`] / [`super::SqliteBackend::for_each_streamed`].
//!
//! Summary methods that (de)serialize embeddings capture `self.embed_dim` as a
//! `let` binding outside the closure — the `'static` closures cannot borrow `self`.

use std::collections::HashSet;

use async_trait::async_trait;
use me_types::error::StorageError;

use super::{SqliteBackend, stream_consumer_dropped};
use crate::store::events::EventStore;
use crate::store::facts::FactStore;
use crate::store::lineage::LineageStore;
use crate::store::nightly;
use crate::store::summaries::SummaryStore;
use crate::store::tombstones;
use me_storage::consolidation::ConsolidationStore;
use me_types::error::{CycleError, MemoryError, Result};
use me_types::types::cycle_report::{CycleDelta, IMPORTANCE_STEP, MAX_ADJUSTMENT};
use me_types::types::nightly::{
    Decided, Decision, ProposalAct, ProposalChange, ProposalRefusal, RunNames, RunUnit, UnitRecord,
    Verdict, folded,
};
use me_types::types::{
    ConsolidationLevel, EventType, Fact, LineageRecord, LineageSnapshotEntry, MemoryKind, NewEvent,
    NewLineageRecord, NewSummary, Outcome, PromotionProvenance, Summary, Timestamp,
    VisibilityClass,
};

/// The fact `id` names: it must exist, or the report is refused as `missing`, and with a class it
/// must be filed at the class's Home.
fn named_fact(
    store: &FactStore<'_>,
    class: Option<VisibilityClass>,
    id: i64,
    missing: CycleError,
) -> Result<Fact> {
    match store.get(id) {
        // Every id a report names passes here (#1277).
        Ok(f) if class.is_some_and(|c| c.home() != f.scope_id) => {
            Err(MemoryError::Cycle(CycleError::OutsideClass {
                fact_id: Some(id),
            }))
        }
        Ok(f) => Ok(f),
        Err(MemoryError::NotFound(_)) => Err(MemoryError::Cycle(missing)),
        Err(e) => Err(e),
    }
}

fn ensure_active(f: &Fact, expired_in_report: &HashSet<i64>) -> Result<()> {
    if f.t_expired.is_some() || expired_in_report.contains(&f.id) {
        return Err(MemoryError::Cycle(CycleError::AlreadyExpired(f.id)));
    }
    Ok(())
}

/// What an `AdjustScore` must pass before anything is written.
fn check_score(
    store: &FactStore<'_>,
    class: Option<VisibilityClass>,
    fact_id: i64,
    adjustment: i16,
    expired_in_report: &HashSet<i64>,
) -> Result<()> {
    if adjustment.unsigned_abs() > MAX_ADJUSTMENT.unsigned_abs() {
        return Err(MemoryError::Cycle(CycleError::AdjustmentOutOfRange {
            fact_id,
            adjustment,
        }));
    }
    let f = named_fact(store, class, fact_id, CycleError::UnknownFact(fact_id))?;
    ensure_active(&f, expired_in_report)
}

/// Apply one `AdjustScore` and return the base importance it replaced.
fn adjust_score(store: &FactStore<'_>, fact_id: i64, adjustment: i16) -> Result<f64> {
    let before = store.get(fact_id)?.base_importance;
    let new_importance = f64::from(adjustment)
        .mul_add(IMPORTANCE_STEP, before)
        .clamp(0.0, 1.0);
    store.update_base_importance(fact_id, new_importance)?;
    Ok(before)
}

/// Apply one `TagOutcome`: an `OutcomeSignal` event.
fn tag_outcome(
    events: &EventStore<'_>,
    fact_id: i64,
    outcome: Outcome,
    now: Timestamp,
) -> Result<()> {
    events.insert(&NewEvent {
        timestamp: now,
        event_type: EventType::OutcomeSignal,
        payload: serde_json::json!({
            "fact_id": fact_id,
            "outcome": outcome
        }),
        source: "dream_cycle".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "local".into(),
        sequence_id: 0,
        created_at: None,
    })?;
    Ok(())
}

/// What a unit of the nightly job must pass before its commit writes (ADR-0022 §4).
fn check_unit(store: &FactStore<'_>, class: VisibilityClass, record: &UnitRecord) -> Result<()> {
    if record.failed.is_some() {
        return Err(MemoryError::Internal(
            "a committed unit's record names no failure".into(),
        ));
    }
    if record.home != class.home() {
        return Err(CycleError::OutsideClass { fact_id: None }.into());
    }
    if !record.applied.iter().all(|r| r.delta.applies_unreviewed()) {
        return Err(CycleError::NeedsApproval.into());
    }
    let read: HashSet<i64> = record.read.iter().copied().collect();
    let was_read = |fact_id: i64| {
        if read.contains(&fact_id) {
            Ok(())
        } else {
            Err(CycleError::OutsideClass {
                fact_id: Some(fact_id),
            })
        }
    };
    let nothing_expired = HashSet::new();
    for reported in &record.applied {
        match reported.delta {
            CycleDelta::AdjustScore {
                fact_id,
                adjustment,
            } => {
                was_read(fact_id)?;
                check_score(store, Some(class), fact_id, adjustment, &nothing_expired)?;
            }
            CycleDelta::TagOutcome { fact_id, .. } => {
                was_read(fact_id)?;
                let missing = CycleError::UnknownFact(fact_id);
                let fact = named_fact(store, Some(class), fact_id, missing)?;
                ensure_active(&fact, &nothing_expired)?;
            }
            _ => return Err(CycleError::UnsupportedDelta.into()),
        }
    }
    for &fact_id in &record.read {
        let missing = CycleError::UnknownFact(fact_id);
        named_fact(store, Some(class), fact_id, missing)?;
    }
    Ok(())
}

/// Write what a promotion writes: a pinned copy of `fact_id` in `home`, with the provenance in
/// its metadata, and its lineage record. `None` when a forget blocks the source's text, and
/// nothing is written then. Returns the copy's ID and its vector.
fn promote_copy(
    conn: &rusqlite::Connection,
    embed_dim: usize,
    fact_id: i64,
    provenance: &PromotionProvenance,
    home: i64,
    now: Timestamp,
) -> Result<Option<(i64, Vec<f32>)>> {
    let source = FactStore::new(conn, embed_dim).get(fact_id)?;
    if tombstones::blocks(conn, &source.content)? {
        return Ok(None);
    }
    // Defends against a stored vector of another dimension, as `promote_in_conn` does.
    if source.embedding.len() != embed_dim {
        return Err(MemoryError::EmbeddingDimension {
            expected: embed_dim,
            actual: source.embedding.len(),
        });
    }
    // #613/#615: a promotion needs a stamped store.
    crate::store::embedding_meta::require_present(conn)?;
    let mut metadata = match source.metadata.clone() {
        serde_json::Value::Object(map) => serde_json::Value::Object(map),
        _ => serde_json::json!({}),
    };
    if let serde_json::Value::Object(ref mut map) = metadata {
        map.insert(
            "promotion_provenance".to_owned(),
            serde_json::to_value(provenance)
                .map_err(|e| MemoryError::Internal(format!("serialize provenance: {e}")))?,
        );
    }
    let copy = me_types::types::NewFact {
        content: source.content,
        content_hash: String::new(),
        embedding: source.embedding.clone(),
        fact_type: source.fact_type,
        t_created: now,
        t_expired: None,
        t_valid: None,
        t_invalid: None,
        source_event_id: None,
        base_importance: source.base_importance,
        access_count: 0,
        last_accessed: now,
        metadata,
        scope_id: home,
        is_pinned: true,
    };
    let promoted_id = FactStore::new(conn, embed_dim).insert(&copy)?;
    LineageStore::new(conn).insert(
        &NewLineageRecord {
            wisdom_fact_id: promoted_id,
            source_fact_ids: vec![fact_id],
        },
        provenance,
    )?;
    Ok(Some((promoted_id, source.embedding)))
}

/// Write what a retirement writes: `old_id` expired at `now`, and the `supersedes` edge from
/// `new_id` to it, in the scope of `new_id`. Returns the edge's ID.
fn retire_for(
    conn: &rusqlite::Connection,
    embed_dim: usize,
    old_id: i64,
    new_id: i64,
    now: Timestamp,
) -> Result<i64> {
    use crate::store::edges::EdgeStore;
    use me_types::types::{NewEdge, RelationType};
    let store = FactStore::new(conn, embed_dim);
    let new_fact = store.get(new_id)?;
    store.expire(old_id, now)?;
    EdgeStore::new(conn).insert(&NewEdge {
        source_fact_id: new_id,
        target_fact_id: old_id,
        relation_type: RelationType::Supersedes,
        weight: 1.0,
        t_created: now,
        t_expired: None,
        scope_id: new_fact.scope_id,
    })
}

/// What a kept decision asks of the vector index, after the commit.
#[derive(Default)]
struct IndexNotice {
    insert: Option<(i64, Vec<f32>)>,
    expire: Option<i64>,
}

const fn refused<T>(refusal: ProposalRefusal) -> Result<T> {
    Err(MemoryError::Cycle(CycleError::Proposal(refusal)))
}

/// Memory `id` as a held proposal's ground needs it now: it exists, is not expired, is still
/// valid, and is filed at the unit's Home. Otherwise it "changed since the report".
fn standing(facts: &FactStore<'_>, id: i64, home: i64, now: Timestamp) -> Result<Fact> {
    match facts.get(id) {
        Ok(fact)
            if fact.t_expired.is_none()
                && fact.t_invalid.is_none_or(|end| end > now)
                && fact.scope_id == home =>
        {
            Ok(fact)
        }
        Ok(_) | Err(MemoryError::NotFound(_)) => refused(ProposalRefusal::Changed(id)),
        Err(error) => Err(error),
    }
}

/// What [`standing`] found, `None` when the memory no longer stands; a read that failed is the
/// error it was, never "changed".
fn still(found: Result<Fact>) -> Result<Option<Fact>> {
    match found {
        Ok(fact) => Ok(Some(fact)),
        Err(MemoryError::Cycle(CycleError::Proposal(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Decide the proposal at `unit`/`position` inside the caller's transaction (#1396): check,
/// write the change and keep the decision, or refuse and write nothing.
///
/// A promotion is applied on the owner's word alone (ADR-0022 §7, as amended): the checks that
/// passed are its trace.
#[allow(clippy::too_many_lines)]
fn decide(
    conn: &rusqlite::Connection,
    embed_dim: usize,
    unit: i64,
    position: usize,
    act: ProposalAct,
    now: Timestamp,
) -> Result<(Decision, IndexNotice)> {
    use crate::store::edges::EdgeStore;

    let missing = || MemoryError::NotFound(format!("proposal {unit}/{position}"));
    let kept = nightly::unit(conn, unit)?.ok_or_else(missing)?;
    let held = kept.record.held.get(position).ok_or_else(missing)?;
    let home = kept.record.home;
    let Some((change, fact_id)) = ProposalChange::of(&held.delta) else {
        return refused(ProposalRefusal::Unsupported("this kind of proposal"));
    };
    let facts = FactStore::new(conn, embed_dim);
    let existing = nightly::decision_at(conn, unit, position)?;
    let mut notice = IndexNotice::default();

    if act == ProposalAct::Revert {
        let Some(mut decision) = existing else {
            return refused(ProposalRefusal::NotApplied("held"));
        };
        let Some(made) = decision.made.filter(|_| decision.reverted_at.is_none()) else {
            return refused(ProposalRefusal::NotApplied(decision.state()));
        };
        match held.delta {
            CycleDelta::Promote { fact_id, .. } => {
                // The text must not lose its last memory: the source still stands.
                standing(&facts, fact_id, home, now)?;
                // The pinned copy stands as the decision wrote it, or the revert is refused.
                let Some(copy) = still(standing(&facts, made, home, now))? else {
                    return refused(ProposalRefusal::AppliedChanged("memory", made));
                };
                if !copy.is_pinned {
                    return refused(ProposalRefusal::AppliedChanged("memory", made));
                }
                if tombstones::blocks(conn, &copy.content)? {
                    return refused(ProposalRefusal::AppliedChanged("memory", made));
                }
                facts.expire(made, now)?;
                notice.expire = Some(made);
            }
            CycleDelta::Supersede { old_id, new_id } => {
                let changed = |id| refused(ProposalRefusal::AppliedChanged("memory", id));
                let copy = match facts.get(old_id) {
                    Ok(copy) => copy,
                    Err(MemoryError::NotFound(_)) => return changed(old_id),
                    Err(error) => return Err(error),
                };
                // Only the expiry this decision wrote is undone.
                if copy.scope_id != home || copy.t_expired != Some(decision.decided_at) {
                    return changed(old_id);
                }
                let edge = match EdgeStore::new(conn).get(made) {
                    Ok(edge) => Some(edge),
                    Err(MemoryError::NotFound(_)) => None,
                    Err(error) => return Err(error),
                };
                let written = edge.is_some_and(|edge| {
                    edge.t_expired.is_none()
                        && edge.source_fact_id == new_id
                        && edge.target_fact_id == old_id
                });
                if !written {
                    return refused(ProposalRefusal::AppliedChanged("edge", made));
                }
                let Some(kept_memory) = still(standing(&facts, new_id, home, now))? else {
                    return changed(new_id);
                };
                // A forget of either text since then stays a forget, whatever the case.
                if tombstones::blocks(conn, &copy.content)?
                    || tombstones::blocks(conn, &kept_memory.content)?
                {
                    return changed(old_id);
                }
                let restored = conn
                    .execute(
                        "UPDATE facts SET t_expired = NULL WHERE id = ?1 AND t_expired = ?2",
                        rusqlite::params![old_id, decision.decided_at.to_rfc3339()],
                    )
                    .map_err(StorageError::backend)?;
                if restored != 1 {
                    return changed(old_id);
                }
                // It sits below dedup's watermark (#1080): it is compared again.
                crate::store::facts::rewind_dedup_watermark(conn, old_id)?;
                EdgeStore::new(conn).expire(made, now)?;
                notice.insert = Some((old_id, copy.embedding));
            }
            _ => return refused(ProposalRefusal::Unsupported("this kind of proposal")),
        }
        nightly::mark_reverted(conn, unit, position, now)?;
        decision.reverted_at = Some(now);
        return Ok((decision, notice));
    }

    if let Some(decision) = existing {
        return refused(ProposalRefusal::Decided(decision.state()));
    }
    // A unit prepared before a decision may hold the same change at another address.
    if nightly::decided(conn, &held.delta)? {
        return refused(ProposalRefusal::SameChange(fact_id));
    }
    let mut checks: Vec<&str> = Vec::new();
    let made = match (&held.delta, act) {
        (_, ProposalAct::Reject) => None,
        (CycleDelta::Supersede { old_id, new_id }, _) => {
            let copy = standing(&facts, *old_id, home, now)?;
            let kept_memory = standing(&facts, *new_id, home, now)?;
            checks.push("both memories stand at the unit's Home");
            if copy.is_pinned || !MemoryKind::of(&copy).is_captured() {
                return refused(ProposalRefusal::Changed(*old_id));
            }
            checks.push("the copy is captured and not pinned");
            if folded(&copy.content) != folded(&kept_memory.content) {
                return refused(ProposalRefusal::Changed(*old_id));
            }
            checks.push("the two texts are identical once folded");
            notice.expire = Some(*old_id);
            Some(retire_for(conn, embed_dim, *old_id, *new_id, now)?)
        }
        (
            CycleDelta::Promote {
                fact_id,
                provenance,
            },
            _,
        ) => {
            let source = standing(&facts, *fact_id, home, now)?;
            checks.push("the memory stands at the unit's Home");
            let pinned_twin: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM facts
                      WHERE scope_id = ?1 AND content_hash = ?2 AND is_pinned = 1
                        AND t_expired IS NULL",
                    rusqlite::params![home, source.content_hash],
                    |row| row.get(0),
                )
                .map_err(StorageError::backend)?;
            if source.is_pinned || pinned_twin {
                return refused(ProposalRefusal::Changed(*fact_id));
            }
            checks.push("no pinned memory of the Home has this text");
            // A forgotten text is a refusal here, never a silent skip.
            let Some((copy, embedding)) =
                promote_copy(conn, embed_dim, *fact_id, provenance, home, now)?
            else {
                return refused(ProposalRefusal::Changed(*fact_id));
            };
            checks.push("no forget blocks the text");
            // The copy carries its source's tags: no unit proposes it in its turn.
            facts.mark_dream_cycled(&[copy], 0, now)?;
            notice.insert = Some((copy, embedding));
            Some(copy)
        }
        _ => return refused(ProposalRefusal::Unsupported("this kind of proposal")),
    };
    let decision = Decision {
        unit,
        position,
        change,
        fact_id,
        decision: if made.is_some() {
            Verdict::Applied
        } else {
            Verdict::Rejected
        },
        decided_at: now,
        made,
        reverted_at: None,
        trace: serde_json::json!({ "ground": held.ground, "checks": checks }),
    };
    nightly::insert_decision(conn, &decision)?;
    Ok((decision, notice))
}

#[async_trait]
impl ConsolidationStore for SqliteBackend {
    // -------------------------------------------------------------------------
    // summaries
    // -------------------------------------------------------------------------

    // WRITE
    async fn insert_summary(&self, summary: &NewSummary) -> Result<i64> {
        let summary = summary.clone();
        let dim = self.embed_dim;
        self.block_write(move |c| SummaryStore::new(c, dim).insert(&summary))
            .await
    }

    // READ
    async fn get_summary(&self, id: i64) -> Result<Summary> {
        let dim = self.embed_dim;
        self.block_read(move |c| SummaryStore::new(c, dim).get(id))
            .await
    }

    // READ
    async fn list_summaries_by_level(&self, level: &ConsolidationLevel) -> Result<Vec<Summary>> {
        let level = level.clone();
        let dim = self.embed_dim;
        self.block_read(move |c| SummaryStore::new(c, dim).list_by_level(&level))
            .await
    }

    // READ
    async fn list_all_summaries(&self) -> Result<Vec<Summary>> {
        let dim = self.embed_dim;
        self.block_read(move |c| SummaryStore::new(c, dim).list_all())
            .await
    }

    // READ (streaming)
    async fn for_each_summary(
        &self,
        f: &mut (dyn FnMut(Summary) -> Result<()> + Send),
    ) -> Result<()> {
        let dim = self.embed_dim;
        self.for_each_streamed(
            move |conn, tx| {
                SummaryStore::new(conn, dim).for_each(|summary| {
                    tx.blocking_send(summary)
                        .map_err(|_| stream_consumer_dropped())
                })
            },
            f,
        )
        .await
    }

    // WRITE
    async fn delete_summaries_by_level(&self, level: &ConsolidationLevel) -> Result<usize> {
        let level = level.clone();
        let dim = self.embed_dim;
        self.block_write(move |c| SummaryStore::new(c, dim).delete_by_level(&level))
            .await
    }

    // -------------------------------------------------------------------------
    // lineage
    // -------------------------------------------------------------------------

    // WRITE
    async fn insert_lineage(
        &self,
        record: &NewLineageRecord,
        provenance: &PromotionProvenance,
    ) -> Result<i64> {
        let record = record.clone();
        let provenance = provenance.clone();
        self.block_write(move |c| LineageStore::new(c).insert(&record, &provenance))
            .await
    }

    // WRITE
    async fn insert_lineage_raw(&self, entry: &LineageSnapshotEntry) -> Result<()> {
        let entry = entry.clone();
        self.block_write(move |c| LineageStore::new(c).insert_raw(&entry))
            .await
    }

    // READ
    async fn get_lineage_by_wisdom_fact(
        &self,
        wisdom_fact_id: i64,
    ) -> Result<(LineageRecord, PromotionProvenance)> {
        self.block_read(move |c| LineageStore::new(c).get_by_wisdom_fact(wisdom_fact_id))
            .await
    }

    // READ
    async fn get_lineage_source_fact_ids(&self, wisdom_fact_id: i64) -> Result<Vec<i64>> {
        self.block_read(move |c| LineageStore::new(c).get_source_fact_ids(wisdom_fact_id))
            .await
    }

    // WRITE
    async fn delete_lineage(&self, wisdom_fact_id: i64) -> Result<bool> {
        self.block_write(move |c| LineageStore::new(c).delete(wisdom_fact_id))
            .await
    }

    // READ
    async fn has_lineage(&self, wisdom_fact_id: i64) -> Result<bool> {
        self.block_read(move |c| LineageStore::new(c).has_lineage(wisdom_fact_id))
            .await
    }

    // READ (streaming)
    async fn for_each_lineage(
        &self,
        f: &mut (dyn FnMut(LineageSnapshotEntry) -> Result<()> + Send),
    ) -> Result<()> {
        self.for_each_streamed(
            move |conn, tx| {
                LineageStore::new(conn).for_each(|entry| {
                    tx.blocking_send(entry)
                        .map_err(|_| stream_consumer_dropped())
                })
            },
            f,
        )
        .await
    }

    // -------------------------------------------------------------------------
    // Stage A atomic port method
    // -------------------------------------------------------------------------

    // ATOMIC WRITE — validate + apply a CycleReport in one transaction.
    //
    // validate_report runs on the held write connection (avoiding the in-memory
    // self-deadlock a separate read guard would cause) — verbatim from plan §6.6.
    //
    // Promote blocker: `promote_in_conn` calls `ensure_scope_with_conn` which
    // writes to `self.scope_tree` (engine-owned in-memory). Full push-down is
    // blocked until Stage E. For now: Promote uses scope_id=1 (root) always,
    // matching the current `apply_cycle_report` behavior exactly (req.scope is
    // always None in the cycle path).
    #[allow(clippy::too_many_lines)]
    async fn apply_cycle_deltas_atomic(
        &self,
        report: &me_types::types::cycle_report::CycleReport,
        embed_dim: usize,
        upcaster_registry: &crate::store::upcaster::UpcasterRegistry,
        class: Option<me_types::types::VisibilityClass>,
    ) -> Result<(
        me_types::types::cycle_report::ApplyResult,
        Vec<(i64, i64, i64)>,
        Vec<i64>,
        Vec<(i64, Vec<f32>)>,
    )> {
        use crate::store::edges::EdgeStore;
        use crate::store::lineage::LineageStore;
        use crate::store::schema::{get_config, set_config};
        use me_types::types::cycle_report::ApplyResult;
        use me_types::types::{
            MemoryKind, NewEdge, NewLineageRecord, PromotionProvenance, RelationType,
        };

        // Config keys — local copies of the private consts in engine/cycle/apply.rs.
        const LAST_DREAM_CYCLE_AT: &str = "last_dream_cycle_at";
        const DREAM_CYCLE_HISTORY: &str = "dream_cycle_history";
        const DREAM_CYCLE_HISTORY_MAX: usize = 8;

        let report = report.clone();
        let upcaster_registry = upcaster_registry.clone();

        let result_tuple = self
            .block_write(move |conn| {
                // --- Validation pass (read-only, on the held connection) ---
                // Every delta is validated before any is applied.
                let declared =
                    if report.deltas.iter().any(|d| {
                        matches!(d, CycleDelta::AddFact(_) | CycleDelta::Synthesize { .. })
                    }) {
                        Some(
                            report
                                .embedding_fingerprint
                                .as_deref()
                                .ok_or(MemoryError::Cycle(CycleError::UndeclaredEmbedding))?,
                        )
                    } else {
                        None
                    };
                {
                    let store = FactStore::new(conn, embed_dim);
                    let require_fact =
                        |id: i64, missing: CycleError| named_fact(&store, class, id, missing);

                    let ensure_home = |new_fact: &me_types::types::NewFact| -> Result<()> {
                        if class.is_some_and(|c| c.home() != new_fact.scope_id) {
                            return Err(MemoryError::Cycle(CycleError::OutsideClass {
                                fact_id: None,
                            }));
                        }
                        Ok(())
                    };
                    let ensure_retirable = |f: &me_types::types::Fact| -> Result<()> {
                        if class.is_some() && !MemoryKind::of(f).is_captured() {
                            return Err(MemoryError::Cycle(CycleError::UserWritten(f.id)));
                        }
                        Ok(())
                    };

                    let mut expired_in_report: std::collections::HashSet<i64> =
                        std::collections::HashSet::new();

                    for delta in &report.deltas {
                        match delta {
                            CycleDelta::AddFact(nf) => {
                                ensure_home(nf)?;
                                // validate_new_fact equivalent
                                if nf.embedding.len() != embed_dim {
                                    return Err(MemoryError::EmbeddingDimension {
                                        expected: embed_dim,
                                        actual: nf.embedding.len(),
                                    });
                                }
                                // validate_importance
                                if !nf.base_importance.is_finite()
                                    || !(0.0..=1.0).contains(&nf.base_importance)
                                {
                                    return Err(MemoryError::Conflict(
                                        me_types::error::ConflictError::PolicyParameter(format!(
                                            "base_importance must be in [0, 1], got {}",
                                            nf.base_importance
                                        )),
                                    ));
                                }
                                me_types::limits::check_str_size(&nf.content, "fact content")?;
                                me_types::limits::check_json_size(&nf.metadata, "fact metadata")?;
                            }
                            CycleDelta::AdjustScore {
                                fact_id,
                                adjustment,
                            } => {
                                check_score(
                                    &store,
                                    class,
                                    *fact_id,
                                    *adjustment,
                                    &expired_in_report,
                                )?;
                            }
                            CycleDelta::Quarantine { fact_id, .. } => {
                                let f = require_fact(*fact_id, CycleError::UnknownFact(*fact_id))?;
                                ensure_retirable(&f)?;
                                ensure_active(&f, &expired_in_report)?;
                                expired_in_report.insert(*fact_id);
                            }
                            CycleDelta::Promote { fact_id, .. } => {
                                let f = require_fact(*fact_id, CycleError::UnknownFact(*fact_id))?;
                                ensure_active(&f, &expired_in_report)?;
                            }
                            CycleDelta::TagOutcome { fact_id, .. } => {
                                require_fact(*fact_id, CycleError::UnknownFact(*fact_id))?;
                            }
                            CycleDelta::Supersede { old_id, new_id } => {
                                let old =
                                    require_fact(*old_id, CycleError::SupersedeMissing(*old_id))?;
                                ensure_retirable(&old)?;
                                ensure_active(&old, &expired_in_report)?;
                                let new =
                                    require_fact(*new_id, CycleError::SupersedeMissing(*new_id))?;
                                ensure_active(&new, &expired_in_report)?;
                                expired_in_report.insert(*old_id);
                            }
                            CycleDelta::Synthesize { sources, new_fact } => {
                                ensure_home(new_fact)?;
                                // validate_new_fact equivalent
                                if new_fact.embedding.len() != embed_dim {
                                    return Err(MemoryError::EmbeddingDimension {
                                        expected: embed_dim,
                                        actual: new_fact.embedding.len(),
                                    });
                                }
                                if !new_fact.base_importance.is_finite()
                                    || !(0.0..=1.0).contains(&new_fact.base_importance)
                                {
                                    return Err(MemoryError::Conflict(
                                        me_types::error::ConflictError::PolicyParameter(format!(
                                            "base_importance must be in [0, 1], got {}",
                                            new_fact.base_importance
                                        )),
                                    ));
                                }
                                me_types::limits::check_str_size(
                                    &new_fact.content,
                                    "fact content",
                                )?;
                                me_types::limits::check_json_size(
                                    &new_fact.metadata,
                                    "fact metadata",
                                )?;
                                if sources.is_empty() {
                                    return Err(MemoryError::Cycle(
                                        CycleError::SynthesizeNoSources,
                                    ));
                                }
                                for src in sources {
                                    let f = require_fact(*src, CycleError::UnknownFact(*src))?;
                                    ensure_retirable(&f)?;
                                    ensure_active(&f, &expired_in_report)?;
                                    expired_in_report.insert(*src);
                                }
                            }
                            // `CycleDelta` is `#[non_exhaustive]` (#578): reject an
                            // unknown future variant loudly rather than skip validation.
                            _ => return Err(MemoryError::Cycle(CycleError::UnsupportedDelta)),
                        }
                    }
                    for id in &report.metadata.processed_ids {
                        require_fact(*id, CycleError::UnknownFact(*id))?;
                    }
                }

                // --- Apply pass (one transaction) ---
                let now = Timestamp::now();

                let tx = conn
                    .unchecked_transaction()
                    .map_err(StorageError::backend)?;

                // #613 guard: AddFact / Synthesize carry pre-computed embeddings with no
                // live provider — reject against an un-stamped store (a cycle never stamps),
                // then against a store of another identity (#1062). Called inside the
                // transaction (on `&tx`), so the check and the writes see one state.
                if let Some(declared) = declared {
                    crate::store::embedding_meta::require_present(&tx)?;
                    crate::store::embedding_meta::check_compatible(&tx, declared)?;
                }

                let mut result = ApplyResult::default();
                #[cfg_attr(not(feature = "ann"), allow(unused_mut))]
                let mut to_index: Vec<(i64, Vec<f32>)> = Vec::new();
                let mut expired_ids: Vec<i64> = Vec::new();
                let mut supersede_edges: Vec<(i64, i64, i64)> = Vec::new();
                let mut supersede_new_ids: Vec<i64> = Vec::new();
                let mut synthesize_new_ids: Vec<i64> = Vec::new();

                for delta in &report.deltas {
                    match delta {
                        // A forget's tombstone keeps its content out of every derived write
                        // (#1023): skip and count, so one forgotten item never fails a cycle.
                        CycleDelta::AddFact(nf) if tombstones::blocks(&tx, &nf.content)? => {
                            result.blocked += 1;
                        }
                        CycleDelta::Synthesize { new_fact, .. }
                            if tombstones::blocks(&tx, &new_fact.content)? =>
                        {
                            result.blocked += 1;
                        }
                        CycleDelta::AddFact(nf) => {
                            let id = FactStore::new(&tx, embed_dim).insert(nf)?;
                            result.new_fact_ids.push(id);
                            result.facts_added += 1;
                            #[cfg(feature = "ann")]
                            to_index.push((id, nf.embedding.clone()));
                        }
                        CycleDelta::AdjustScore {
                            fact_id,
                            adjustment,
                        } => {
                            let store = FactStore::new(&tx, embed_dim);
                            adjust_score(&store, *fact_id, *adjustment)?;
                            result.scores_adjusted += 1;
                        }
                        CycleDelta::Quarantine { fact_id, reason } => {
                            let store = FactStore::new(&tx, embed_dim);
                            store.expire(*fact_id, now)?;
                            store.merge_metadata(
                                *fact_id,
                                &serde_json::json!({
                                    "quarantine": { "reason": reason, "at": now.to_rfc3339() }
                                }),
                            )?;
                            expired_ids.push(*fact_id);
                            result.quarantined += 1;
                        }
                        CycleDelta::Promote {
                            fact_id,
                            provenance,
                        } => {
                            // Root without a class: `promote_in_conn` resolves a scope through the
                            // engine-owned scope tree, which the cycle path never had (it always
                            // passed `scope: None`).
                            let home = class.map_or(1, |c| c.home());
                            let Some((promoted_id, embedding)) =
                                promote_copy(&tx, embed_dim, *fact_id, provenance, home, now)?
                            else {
                                result.blocked += 1;
                                continue;
                            };
                            result.promoted += 1;
                            result.promoted_fact_ids.push(promoted_id);
                            #[cfg(feature = "ann")]
                            to_index.push((promoted_id, embedding));
                            #[cfg(not(feature = "ann"))]
                            let _ = embedding;
                        }
                        CycleDelta::TagOutcome { fact_id, outcome } => {
                            let events = EventStore::new(&tx, &upcaster_registry);
                            tag_outcome(&events, *fact_id, *outcome, now)?;
                            result.outcomes_tagged += 1;
                        }
                        CycleDelta::Supersede { old_id, new_id } => {
                            let edge_id = retire_for(&tx, embed_dim, *old_id, *new_id, now)?;
                            expired_ids.push(*old_id);
                            supersede_edges.push((*new_id, *old_id, edge_id));
                            supersede_new_ids.push(*new_id);
                            result.superseded += 1;
                        }
                        CycleDelta::Synthesize { sources, new_fact } => {
                            let store = FactStore::new(&tx, embed_dim);
                            let synth_id = store.insert(new_fact)?;
                            let mut range_start = new_fact.t_created;
                            let mut range_end = new_fact.t_created;
                            for (i, src) in sources.iter().enumerate() {
                                let src_fact = store.get(*src)?;
                                if i == 0 {
                                    range_start = src_fact.t_created;
                                    range_end = src_fact.t_created;
                                } else {
                                    range_start = range_start.min(src_fact.t_created);
                                    range_end = range_end.max(src_fact.t_created);
                                }
                                store.expire(*src, now)?;
                                let edge_id = EdgeStore::new(&tx).insert(&NewEdge {
                                    source_fact_id: synth_id,
                                    target_fact_id: *src,
                                    relation_type: RelationType::Supersedes,
                                    weight: 1.0,
                                    t_created: now,
                                    t_expired: None,
                                    scope_id: new_fact.scope_id,
                                })?;
                                expired_ids.push(*src);
                                supersede_edges.push((synth_id, *src, edge_id));
                            }
                            let provenance = PromotionProvenance {
                                source_count: u32::try_from(sources.len()).unwrap_or(u32::MAX),
                                session_count: 0,
                                date_range_start: range_start,
                                date_range_end: range_end,
                                confidence: 1.0,
                                method_version: "synthesize-v1".to_owned(),
                                representative_ids: sources.iter().take(5).copied().collect(),
                            };
                            LineageStore::new(&tx).insert(
                                &NewLineageRecord {
                                    wisdom_fact_id: synth_id,
                                    source_fact_ids: sources.clone(),
                                },
                                &provenance,
                            )?;
                            synthesize_new_ids.push(synth_id);
                            result.synthesized_fact_ids.push(synth_id);
                            result.synthesized += 1;
                            #[cfg(feature = "ann")]
                            to_index.push((synth_id, new_fact.embedding.clone()));
                        }
                        // `CycleDelta` is `#[non_exhaustive]` (#578): reject an unknown
                        // future variant loudly rather than silently skip applying it.
                        _ => return Err(MemoryError::Cycle(CycleError::UnsupportedDelta)),
                    }
                }

                // Invariant M (#209): dream-mark every fact the cycle creates or leaves active.
                let mut to_mark: Vec<i64> = report.metadata.processed_ids.clone();
                to_mark.extend(&result.new_fact_ids);
                to_mark.extend(&result.promoted_fact_ids);
                to_mark.extend(&supersede_new_ids);
                to_mark.extend(&synthesize_new_ids);
                to_mark.sort_unstable();
                to_mark.dedup();
                if !to_mark.is_empty() {
                    FactStore::new(&tx, embed_dim).mark_dream_cycled(
                        &to_mark,
                        report.metadata.cycle_id,
                        now,
                    )?;
                }

                // The window start and the history are the whole store's: a class leaves them alone.
                if class.is_none() {
                    set_config(
                        &tx,
                        LAST_DREAM_CYCLE_AT,
                        &report.metadata.time_window.end.to_rfc3339(),
                    )?;

                    // Append the cycle history in the same transaction.
                    let mut history: Vec<me_types::types::cycle_report::CycleMetadata> =
                        match get_config(&tx, DREAM_CYCLE_HISTORY)? {
                            Some(s) => serde_json::from_str(&s)?,
                            None => Vec::new(),
                        };
                    history.push(report.metadata);
                    let len = history.len();
                    if len > DREAM_CYCLE_HISTORY_MAX {
                        history.drain(0..len - DREAM_CYCLE_HISTORY_MAX);
                    }
                    set_config(&tx, DREAM_CYCLE_HISTORY, &serde_json::to_string(&history)?)?;
                }

                tx.commit().map_err(StorageError::backend)?;
                Ok((result, supersede_edges, expired_ids, to_index))
            })
            .await?;

        // Post-commit HNSW maintenance now lives below the seam (Stage B): notify the
        // index of inserted cycle outputs and tombstone the expired (quarantined /
        // superseded) facts. The engine consumes only `supersede_edges` (in-memory
        // graph mirror) + `expired_ids` from the returned tuple.
        #[cfg(feature = "ann")]
        {
            // The expire/cleanup loop MUST always run, even if an insert trips the
            // post-commit `IndexInconsistent` invariant — an early `?` would leak
            // the expired (quarantined / superseded) facts' tombstones, leaving
            // their stale vectors searchable. Collect the first index error, run
            // the full cleanup, then surface it. `notify_expire` is infallible.
            // The returned error is the SOLE carve-out to this method's
            // `Err ⟹ byte-identical` contract: the cycle deltas SUCCEEDED durably,
            // only the in-memory index is stale (rebuild it, do NOT retry the write).
            let mut index_err = None;
            for (id, emb) in &result_tuple.3 {
                if let Err(e) = self.hnsw_notify_insert(*id, emb) {
                    index_err.get_or_insert(e);
                }
            }
            for &id in &result_tuple.2 {
                self.hnsw_notify_expire(id);
            }
            if let Some(e) = index_err {
                return Err(e);
            }
        }
        Ok(result_tuple)
    }

    // READ — Phase 1 consolidation snapshot (wraps `consolidation::load_snapshot`).
    async fn load_consolidation_snapshot(
        &self,
        config: me_traits::ConsolidationConfig,
    ) -> Result<crate::consolidation::Snapshot> {
        let dim = self.embed_dim;
        self.block_read(move |c| crate::consolidation::load_snapshot(c, dim, &config))
            .await
    }

    // WRITE — Phase 3 atomic plan apply (wraps `consolidation::apply_plan`) + the
    // post-commit HNSW notify for the ids actually expired (Stage B).
    async fn apply_plan(
        &self,
        plan: crate::consolidation::ConsolidationPlan,
    ) -> Result<(me_traits::ConsolidationStats, Vec<i64>)> {
        let dim = self.embed_dim;
        let (stats, expired) = self
            .block_write(move |c| crate::consolidation::apply_plan(c, &plan, dim))
            .await?;

        // Post-commit: tombstone the expired facts in the HNSW index.
        #[cfg(feature = "ann")]
        for &id in &expired {
            self.hnsw_notify_expire(id);
        }

        Ok((stats, expired))
    }

    // WRITE — standalone promote (fact + lineage in one tx) + post-commit HNSW notify.
    async fn promote_atomic(
        &self,
        fact: &me_types::types::NewFact,
        scope_path: Option<&str>,
        source_fact_ids: &[i64],
        provenance: &me_types::types::PromotionProvenance,
        declared: &me_types::types::EmbeddingFingerprint,
    ) -> Result<(me_types::types::PromotionResult, Vec<i64>)> {
        use crate::store::lineage::LineageStore;
        use crate::store::scopes::ScopeStore;

        let dim = self.embed_dim;
        let mut fact = fact.clone();
        // Cloned before `fact` is moved into `block_write`; only the `ann` post-commit
        // HNSW notify (below) consumes it, so gate the clone out of non-`ann` builds.
        #[cfg(feature = "ann")]
        let embedding = fact.embedding.clone();
        let scope_path = scope_path.map(str::to_owned);
        let source_fact_ids = source_fact_ids.to_vec();
        let provenance = provenance.clone();
        let declared = declared.clone();

        let (result, scope_ids_to_cache) = self
            .block_write(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(StorageError::backend)?;

                // #613/#615 promotion identity guard (pre-computed vector, no live
                // embedder to stamp the store).
                crate::store::embedding_meta::require_present(&tx)?;
                crate::store::embedding_meta::check_compatible(&tx, &declared)?;

                // Resolve scope inside the tx so a new path + the fact commit atomically.
                let scope_ids_to_cache = if let Some(path) = &scope_path {
                    let id = ScopeStore::new(&tx).ensure_path(path)?;
                    fact.scope_id = id;
                    vec![id]
                } else {
                    fact.scope_id = 1; // root
                    Vec::new()
                };

                let fact_id = FactStore::new(&tx, dim).insert(&fact)?;
                let lineage_id = LineageStore::new(&tx).insert(
                    &me_types::types::NewLineageRecord {
                        wisdom_fact_id: fact_id,
                        source_fact_ids,
                    },
                    &provenance,
                )?;

                tx.commit().map_err(StorageError::backend)?;
                Ok((
                    me_types::types::PromotionResult {
                        fact_id,
                        lineage_id,
                    },
                    scope_ids_to_cache,
                ))
            })
            .await?;

        // Post-commit HNSW notify. The fact + lineage are already durably committed,
        // so this `?` is the SOLE carve-out to this method's `Err ⟹ byte-identical`
        // contract: it can only surface `IndexInconsistent` (the write SUCCEEDED, only
        // the in-memory index is stale — rebuild it, do NOT retry the write, which would
        // duplicate the promotion).
        #[cfg(feature = "ann")]
        self.hnsw_notify_insert(result.fact_id, &embedding)?;

        Ok((result, scope_ids_to_cache))
    }

    // -------------------------------------------------------------------------
    // the nightly job (#1289)
    // -------------------------------------------------------------------------

    // ATOMIC WRITE — one unit: checked, then applied, marked and kept in one transaction.
    async fn commit_nightly_unit(
        &self,
        class: VisibilityClass,
        record: &UnitRecord,
        embed_dim: usize,
        upcaster_registry: &crate::store::upcaster::UpcasterRegistry,
    ) -> Result<RunUnit> {
        let mut record = record.clone();
        let upcaster_registry = upcaster_registry.clone();
        self.block_write(move |conn| {
            check_unit(&FactStore::new(conn, embed_dim), class, &record)?;

            let now = Timestamp::now();
            let tx = conn
                .unchecked_transaction()
                .map_err(StorageError::backend)?;
            let facts = FactStore::new(&tx, embed_dim);
            let events = EventStore::new(&tx, &upcaster_registry);
            for reported in &mut record.applied {
                match reported.delta {
                    CycleDelta::AdjustScore {
                        fact_id,
                        adjustment,
                    } => reported.before = Some(adjust_score(&facts, fact_id, adjustment)?),
                    CycleDelta::TagOutcome { fact_id, outcome } => {
                        tag_outcome(&events, fact_id, outcome, now)?;
                    }
                    _ => return Err(CycleError::UnsupportedDelta.into()),
                }
            }
            // A unit's cycle is given no prior report, so it numbers itself 0.
            facts.mark_dream_cycled(&record.read, 0, now)?;
            for &segment in &record.segments {
                nightly::mark_segment(&tx, segment, record.ended_at)?;
            }
            let id = nightly::insert_unit(&tx, &record)?;
            tx.commit().map_err(StorageError::backend)?;
            Ok(RunUnit {
                id: Some(id),
                record,
            })
        })
        .await
    }

    // WRITE
    async fn keep_failed_unit(&self, record: &UnitRecord) -> Result<i64> {
        if record.failed.is_none() || !record.applied.is_empty() {
            return Err(MemoryError::Internal(
                "a failed unit's record names its failure and applies nothing".into(),
            ));
        }
        let record = record.clone();
        self.block_write(move |c| nightly::insert_unit(c, &record))
            .await
    }

    // ATOMIC WRITE — one decision: checked, then its change and its record in one transaction.
    async fn decide_nightly_proposal(
        &self,
        unit: i64,
        position: usize,
        act: ProposalAct,
        embed_dim: usize,
    ) -> Result<Decided> {
        let (decision, notice) = self
            .block_write(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(StorageError::backend)?;
                let decided = decide(&tx, embed_dim, unit, position, act, Timestamp::now())?;
                tx.commit().map_err(StorageError::backend)?;
                Ok(decided)
            })
            .await?;
        // The decision is kept: what the index says now cannot undo it.
        #[cfg(feature = "ann")]
        let index = {
            if let Some(id) = notice.expire {
                self.hnsw_notify_expire(id);
            }
            notice.insert.map_or(Ok(()), |(id, embedding)| {
                self.hnsw_notify_insert(id, &embedding)
            })
        };
        #[cfg(not(feature = "ann"))]
        let index = {
            let _ = notice;
            Ok(())
        };
        Ok(Decided { decision, index })
    }

    // READ
    async fn nightly_held(
        &self,
        unit: i64,
        position: usize,
    ) -> Result<Option<me_types::types::nightly::ReportedDelta>> {
        self.block_read(move |conn| {
            Ok(nightly::unit(conn, unit)?
                .and_then(|kept| kept.record.held.into_iter().nth(position)))
        })
        .await
    }

    // READ
    async fn nightly_decided(&self, deltas: &[CycleDelta]) -> Result<Vec<bool>> {
        let deltas = deltas.to_vec();
        self.block_read(move |conn| {
            deltas
                .iter()
                .map(|delta| nightly::decided(conn, delta))
                .collect()
        })
        .await
    }

    // READ
    async fn nightly_backlog(&self) -> Result<Vec<i64>> {
        self.block_read(nightly::backlog).await
    }

    // READ
    async fn nightly_names(&self, units: &[RunUnit]) -> Result<RunNames> {
        let units = units.to_vec();
        self.block_read(move |c| nightly::names(c, &units)).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use me_types::types::Timestamp;

    use super::super::SqliteBackend;
    use crate::pool::ConnectionPool;
    use crate::store::facts::FactStore;
    use crate::store::upcaster::UpcasterRegistry;
    use me_storage::consolidation::ConsolidationStore;
    use me_types::error::MemoryError;
    use me_types::types::{
        ConsolidationLevel, FactType, LineageSnapshotEntry, NewFact, NewLineageRecord, NewSummary,
        PromotionProvenance,
    };

    const DIM: usize = 4;

    fn backend() -> SqliteBackend {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        SqliteBackend::from_pool(pool, Arc::new(UpcasterRegistry::new()))
    }

    fn make_summary(level: ConsolidationLevel) -> NewSummary {
        NewSummary {
            content: "test summary".into(),
            embedding: vec![0.1, 0.2, 0.3, 0.4],
            level,
            source_fact_ids: vec![1, 2],
            created_at: Timestamp::now(),
            scope_id: 1,
        }
    }

    fn test_provenance() -> PromotionProvenance {
        PromotionProvenance {
            source_count: 2,
            session_count: 1,
            date_range_start: me_types::types::Timestamp::parse_rfc3339("2026-01-01T00:00:00Z")
                .unwrap(),
            date_range_end: me_types::types::Timestamp::parse_rfc3339("2026-06-01T00:00:00Z")
                .unwrap(),
            confidence: 0.9,
            method_version: "dreamcycle-v1".into(),
            representative_ids: vec![1, 2],
        }
    }

    /// Seed two facts so FK constraints on lineage are satisfied.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard held across seed loop"
    )]
    fn seeded_with_facts() -> SqliteBackend {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            for i in 0..2 {
                store
                    .insert(&NewFact {
                        content: format!("source fact {i}"),
                        content_hash: format!("h{i}"),
                        embedding: vec![0.1, 0.2, 0.3, 0.4],
                        fact_type: FactType::Semantic,
                        t_created: Timestamp::now(),
                        t_expired: None,
                        t_valid: None,
                        t_invalid: None,
                        source_event_id: None,
                        scope_id: 1,
                        base_importance: 0.5,
                        access_count: 0,
                        last_accessed: Timestamp::now(),
                        metadata: serde_json::json!({}),
                        is_pinned: false,
                    })
                    .unwrap();
            }
        }
        SqliteBackend::from_pool(pool, Arc::new(UpcasterRegistry::new()))
    }

    // -------------------------------------------------------------------------
    // summaries
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn summary_insert_then_list_by_level() {
        let be = backend();
        let id = be
            .insert_summary(&make_summary(ConsolidationLevel::Cluster))
            .await
            .unwrap();
        assert!(id > 0);

        let list = be
            .list_summaries_by_level(&ConsolidationLevel::Cluster)
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
        assert_eq!(list[0].level, ConsolidationLevel::Cluster);

        // Other level returns empty.
        let empty = be
            .list_summaries_by_level(&ConsolidationLevel::Global)
            .await
            .unwrap();
        assert_eq!(empty, []);
    }

    #[tokio::test]
    async fn summary_get_round_trip() {
        let be = backend();
        let s = make_summary(ConsolidationLevel::Local);
        let id = be.insert_summary(&s).await.unwrap();
        let got = be.get_summary(id).await.unwrap();
        assert_eq!(got.content, s.content);
        assert_eq!(got.embedding, s.embedding);
        assert_eq!(got.level, ConsolidationLevel::Local);
    }

    #[tokio::test]
    async fn summary_list_all_and_delete_by_level() {
        let be = backend();
        be.insert_summary(&make_summary(ConsolidationLevel::Local))
            .await
            .unwrap();
        be.insert_summary(&make_summary(ConsolidationLevel::Cluster))
            .await
            .unwrap();

        let all = be.list_all_summaries().await.unwrap();
        assert_eq!(all.len(), 2);

        let deleted = be
            .delete_summaries_by_level(&ConsolidationLevel::Local)
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        let remaining = be.list_all_summaries().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].level, ConsolidationLevel::Cluster);
    }

    #[tokio::test]
    async fn for_each_summary_parity() {
        let be = backend();
        be.insert_summary(&make_summary(ConsolidationLevel::Local))
            .await
            .unwrap();
        be.insert_summary(&make_summary(ConsolidationLevel::Cluster))
            .await
            .unwrap();

        let expected = be.list_all_summaries().await.unwrap();
        let mut streamed: Vec<i64> = Vec::new();
        be.for_each_summary(&mut |s| {
            streamed.push(s.id);
            Ok(())
        })
        .await
        .unwrap();

        let expected_ids: Vec<i64> = expected.iter().map(|s| s.id).collect();
        assert_eq!(streamed, expected_ids);
    }

    #[tokio::test]
    async fn for_each_summary_early_exit() {
        let be = backend();
        for _ in 0..5 {
            be.insert_summary(&make_summary(ConsolidationLevel::Local))
                .await
                .unwrap();
        }
        let mut count = 0usize;
        let err = be
            .for_each_summary(&mut |_| {
                count += 1;
                if count == 2 {
                    return Err(MemoryError::Internal("stop at 2".into()));
                }
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::Internal(_)));
        assert_eq!(count, 2);
    }

    // -------------------------------------------------------------------------
    // lineage
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn lineage_insert_then_get() {
        let be = seeded_with_facts();
        // Get fact ids from the seeded backend
        let facts = {
            use me_storage::graph::FactGraph as _;
            be.list_all_facts().await.unwrap()
        };
        let (wf_id, sf_id) = (facts[0].id, facts[1].id);

        let record = NewLineageRecord {
            wisdom_fact_id: wf_id,
            source_fact_ids: vec![sf_id],
        };
        let lineage_id = be
            .insert_lineage(&record, &test_provenance())
            .await
            .unwrap();
        assert!(lineage_id > 0);

        let (lr, prov) = be.get_lineage_by_wisdom_fact(wf_id).await.unwrap();
        assert_eq!(lr.wisdom_fact_id, wf_id);
        assert_eq!(lr.source_fact_ids, vec![sf_id]);
        assert!((prov.confidence - 0.9).abs() < f64::EPSILON);

        let ids = be.get_lineage_source_fact_ids(wf_id).await.unwrap();
        assert_eq!(ids, vec![sf_id]);
    }

    #[tokio::test]
    async fn lineage_missing_yields_lineage_error() {
        let be = backend();
        let err = be.get_lineage_by_wisdom_fact(9999).await.unwrap_err();
        assert!(
            matches!(err, MemoryError::Lineage(_)),
            "expected Lineage error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn lineage_has_and_delete() {
        let be = seeded_with_facts();
        let facts = {
            use me_storage::graph::FactGraph as _;
            be.list_all_facts().await.unwrap()
        };
        let (wf_id, sf_id) = (facts[0].id, facts[1].id);

        assert!(!be.has_lineage(wf_id).await.unwrap());
        be.insert_lineage(
            &NewLineageRecord {
                wisdom_fact_id: wf_id,
                source_fact_ids: vec![sf_id],
            },
            &test_provenance(),
        )
        .await
        .unwrap();
        assert!(be.has_lineage(wf_id).await.unwrap());

        let deleted = be.delete_lineage(wf_id).await.unwrap();
        assert!(deleted);
        assert!(!be.has_lineage(wf_id).await.unwrap());

        let not_deleted = be.delete_lineage(wf_id).await.unwrap();
        assert!(!not_deleted);
    }

    #[tokio::test]
    async fn lineage_insert_raw_and_for_each() {
        let be = seeded_with_facts();
        let facts = {
            use me_storage::graph::FactGraph as _;
            be.list_all_facts().await.unwrap()
        };
        let (wf_id, sf_id) = (facts[0].id, facts[1].id);

        let prov = test_provenance();
        let entry = LineageSnapshotEntry {
            lineage_id: 42,
            wisdom_fact_id: wf_id,
            source_fact_ids: vec![sf_id],
            provenance: prov,
        };
        be.insert_lineage_raw(&entry).await.unwrap();

        let mut collected: Vec<i64> = Vec::new();
        be.for_each_lineage(&mut |e| {
            collected.push(e.wisdom_fact_id);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(collected, vec![wf_id]);
    }

    // -------------------------------------------------------------------------
    // apply_cycle_deltas_atomic — crash-injection / rollback test (F6)
    // -------------------------------------------------------------------------

    /// Crash-injection: dropping the `config` table makes the final
    /// `set_config(LAST_DREAM_CYCLE_AT, …)` fail at the end of the apply pass.
    /// All earlier delta ops (here: Quarantine, which expires a fact) must be
    /// rolled back — the store is byte-identical to before.
    ///
    /// Proof of atomicity: if the tx did NOT roll back, the quarantined fact
    /// would have `t_expired != None`. We assert it is still `None`.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn apply_cycle_deltas_atomic_rollback_on_mid_tx_error() {
        use crate::store::embedding_meta;
        use me_storage::graph::FactGraph as _;
        use me_types::types::EmbeddingFingerprint;
        use me_types::types::cycle_report::{
            CycleDelta, CycleMetadata, CycleReport, IdentityOutput, TimeWindow,
        };

        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let fp = EmbeddingFingerprint::new("test-model", "tei", DIM);

        // Seed one active fact and stamp the store identity.
        let fact_id: i64 = {
            let conn = pool.write();
            {
                let tx = conn.unchecked_transaction().unwrap();
                embedding_meta::record_if_absent(&tx, &fp, DIM).unwrap();
                tx.commit().unwrap();
            }
            FactStore::new(&conn, DIM)
                .insert(&NewFact {
                    content: "victim".into(),
                    content_hash: String::new(),
                    embedding: vec![0.1, 0.2, 0.3, 0.4],
                    fact_type: FactType::Semantic,
                    t_created: Timestamp::now(),
                    t_expired: None,
                    t_valid: None,
                    t_invalid: None,
                    source_event_id: None,
                    scope_id: 1,
                    base_importance: 0.5,
                    access_count: 0,
                    last_accessed: Timestamp::now(),
                    metadata: serde_json::json!({}),
                    is_pinned: false,
                })
                .unwrap()
        };

        let be = SqliteBackend::from_pool(Arc::clone(&pool), Arc::new(UpcasterRegistry::new()));

        // Drop the `config` table so the final `set_config(LAST_DREAM_CYCLE_AT)`
        // inside the transaction fails. The Quarantine delta (expire +
        // merge_metadata on `facts`) will have run first inside the tx — rollback
        // must undo it.
        {
            let conn = pool.write();
            conn.execute_batch("DROP TABLE config").unwrap();
        }

        let start: me_types::types::Timestamp = "2026-06-16T00:00:00Z".parse().unwrap();
        let report = CycleReport {
            deltas: vec![CycleDelta::Quarantine {
                fact_id,
                reason: "test quarantine".into(),
            }],
            identity: IdentityOutput::empty(),
            metadata: CycleMetadata {
                cycle_id: 1,
                ran_at: start,
                time_window: TimeWindow {
                    start,
                    end: "2026-06-16T01:00:00Z".parse().unwrap(),
                },
                facts_selected: 1,
                method_version: "rollback-test".into(),
                processed_ids: vec![fact_id],
            },
            embedding_fingerprint: None,
        };

        let registry = crate::store::upcaster::UpcasterRegistry::new();
        let err = be
            .apply_cycle_deltas_atomic(&report, DIM, &registry, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Storage(_)),
            "expected Database or Storage error, got {err:?}"
        );

        // Restore the `config` table so we can query facts via the backend.
        // (The pool's write connection is the same SQLite connection — DDL
        // re-creates the table in the same in-memory database.)
        {
            let conn = pool.write();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS config \
                 (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            )
            .unwrap();
        }

        // Store must be byte-identical: the Quarantine was rolled back — fact still active.
        let facts = be.list_all_facts().await.unwrap();
        assert_eq!(facts.len(), 1, "only the seeded fact should exist");
        assert!(
            facts[0].t_expired.is_none(),
            "rollback must leave t_expired = None; Quarantine must not have committed"
        );
    }

    // -------------------------------------------------------------------------
    // #1023 — a forget's tombstone keeps its content out of promotion
    // -------------------------------------------------------------------------

    fn semantic(content: &str) -> NewFact {
        NewFact {
            content: content.into(),
            content_hash: String::new(),
            embedding: vec![0.1, 0.2, 0.3, 0.4],
            fact_type: FactType::Semantic,
            t_created: Timestamp::now(),
            t_expired: None,
            t_valid: None,
            t_invalid: None,
            source_event_id: None,
            scope_id: 1,
            base_importance: 0.5,
            access_count: 0,
            last_accessed: Timestamp::now(),
            metadata: serde_json::json!({}),
            is_pinned: false,
        }
    }

    /// The identity [`forgotten_twin_store`] stamps.
    fn stamped() -> me_types::types::EmbeddingFingerprint {
        me_types::types::EmbeddingFingerprint::new("test-model", "tei", DIM)
    }

    /// A stamped store holding active `twin` and `other`, with `twin`'s content blocked by
    /// a tombstone; returns the backend, the pool and both ids.
    #[allow(clippy::significant_drop_tightening)]
    fn forgotten_twin_store() -> (SqliteBackend, Arc<ConnectionPool>, i64, i64) {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let (twin, other) = {
            let conn = pool.write();
            let tx = conn.unchecked_transaction().unwrap();
            crate::store::embedding_meta::record_if_absent(&tx, &stamped(), DIM).unwrap();
            let store = FactStore::new(&tx, DIM);
            let ids = (
                store.insert(&semantic("twin")).unwrap(),
                store.insert(&semantic("other")).unwrap(),
            );
            tx.execute(
                "INSERT INTO fact_tombstones (content_hash, forgotten_at) VALUES (?1, 't')",
                [crate::store::facts::content_hash("twin")],
            )
            .unwrap();
            tx.commit().unwrap();
            ids
        };
        let be = SqliteBackend::from_pool(Arc::clone(&pool), Arc::new(UpcasterRegistry::new()));
        (be, pool, twin, other)
    }

    fn report(
        deltas: Vec<me_types::types::cycle_report::CycleDelta>,
    ) -> me_types::types::cycle_report::CycleReport {
        use me_types::types::cycle_report::{
            CycleMetadata, CycleReport, IdentityOutput, TimeWindow,
        };
        let start: me_types::types::Timestamp = "2026-06-16T00:00:00Z".parse().unwrap();
        CycleReport {
            deltas,
            identity: IdentityOutput::empty(),
            metadata: CycleMetadata {
                cycle_id: 1,
                ran_at: start,
                time_window: TimeWindow {
                    start,
                    end: "2026-06-16T01:00:00Z".parse().unwrap(),
                },
                facts_selected: 1,
                method_version: "forgotten-test".into(),
                processed_ids: Vec::new(),
            },
            embedding_fingerprint: Some(Box::new(stamped())),
        }
    }

    #[tokio::test]
    async fn apply_cycle_deltas_skip_forgotten_content() {
        use me_storage::graph::FactGraph as _;
        use me_types::types::cycle_report::CycleDelta;
        let (be, _pool, twin, other) = forgotten_twin_store();
        let (result, ..) = be
            .apply_cycle_deltas_atomic(
                &report(vec![
                    CycleDelta::Promote {
                        fact_id: twin,
                        provenance: test_provenance(),
                    },
                    CycleDelta::AddFact(semantic("twin")),
                    CycleDelta::Synthesize {
                        sources: vec![other],
                        new_fact: semantic("twin"),
                    },
                    CycleDelta::AddFact(semantic("fresh")),
                ]),
                DIM,
                &UpcasterRegistry::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.blocked, 3);
        assert_eq!(result.facts_added, 1, "the other delta applied");
        let facts = be.list_all_facts().await.unwrap();
        assert_eq!(
            facts.iter().filter(|f| f.content == "twin").count(),
            1,
            "no new fact holds the forgotten content"
        );
        assert!(
            facts.iter().all(|f| f.t_expired.is_none()),
            "the synthesize's source stays active"
        );
    }

    #[tokio::test]
    async fn apply_cycle_deltas_refuses_the_lowest_adjustment() {
        use me_storage::graph::FactGraph as _;
        use me_types::error::CycleError;
        use me_types::types::cycle_report::CycleDelta;
        let (be, _pool, _, fact_id) = forgotten_twin_store();
        let before = be.get_fact(fact_id).await.unwrap();
        // `i16::MIN` has no positive counterpart: a bound on its `abs()` overflows.
        let err = be
            .apply_cycle_deltas_atomic(
                &report(vec![CycleDelta::AdjustScore {
                    fact_id,
                    adjustment: i16::MIN,
                }]),
                DIM,
                &UpcasterRegistry::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                MemoryError::Cycle(CycleError::AdjustmentOutOfRange { .. })
            ),
            "{err:?}"
        );
        assert_eq!(
            be.get_fact(fact_id).await.unwrap(),
            before,
            "nothing written"
        );
    }

    #[tokio::test]
    async fn promote_atomic_refuses_forgotten_content() {
        use me_storage::graph::FactGraph as _;
        let (be, _pool, twin, _) = forgotten_twin_store();
        let err = be
            .promote_atomic(
                &semantic("twin"),
                None,
                &[twin],
                &test_provenance(),
                &stamped(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                MemoryError::Conflict(me_types::error::ConflictError::Forgotten)
            ),
            "{err:?}"
        );
        assert_eq!(
            be.list_all_facts().await.unwrap().len(),
            2,
            "nothing written"
        );
    }

    #[tokio::test]
    async fn promote_atomic_refuses_another_identity() {
        use me_storage::graph::FactGraph as _;
        let (be, _pool, _, other) = forgotten_twin_store();
        let foreign = me_types::types::EmbeddingFingerprint::new("other-model", "tei", DIM);
        let err = be
            .promote_atomic(
                &semantic("fresh"),
                None,
                &[other],
                &test_provenance(),
                &foreign,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::EmbeddingModelMismatch { .. }),
            "{err:?}"
        );
        assert_eq!(
            be.list_all_facts().await.unwrap().len(),
            2,
            "nothing written"
        );
    }

    #[tokio::test]
    async fn promote_atomic_accepts_the_stores_identity() {
        use me_storage::graph::FactGraph as _;
        let (be, _pool, _, other) = forgotten_twin_store();
        let (result, _) = be
            .promote_atomic(
                &semantic("fresh"),
                None,
                &[other],
                &test_provenance(),
                &stamped(),
            )
            .await
            .unwrap();
        assert_eq!(be.get_fact(result.fact_id).await.unwrap().content, "fresh");
    }

    // -------------------------------------------------------------------------
    // #1289 — one unit of the nightly job
    // -------------------------------------------------------------------------

    mod nightly {
        use std::sync::Arc;

        use me_storage::consolidation::ConsolidationStore;
        use me_storage::graph::FactGraph as _;
        use me_storage::{EventLog as _, SchemaManager as _};
        use me_types::error::{CycleError, MemoryError, Result};
        use me_types::types::cycle_report::CycleDelta;
        use me_types::types::nightly::{ReportedDelta, UnitRecord};
        use me_types::types::{Outcome, Timestamp, VisibilityClass};
        use rusqlite::params;

        use super::{DIM, semantic};
        use crate::SqliteBackend;
        use crate::pool::ConnectionPool;
        use crate::store::facts::FactStore;
        use crate::store::scopes::ScopeStore;
        use crate::store::upcaster::UpcasterRegistry;
        use crate::test_util::tables;

        const AT: &str = "2026-01-02T03:00:00Z";

        /// Project P with two memories and an ended segment, beside a project Q with one.
        struct Night {
            be: SqliteBackend,
            pool: Arc<ConnectionPool>,
            class: VisibilityClass,
            other_home: i64,
            own: [i64; 2],
            foreign: i64,
            segment: i64,
        }

        impl Night {
            #[allow(clippy::significant_drop_tightening)]
            fn new() -> Self {
                let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
                let (class, other_home, own, foreign) = {
                    let conn = pool.write();
                    let scopes = ScopeStore::new(&conn);
                    let path = |path: &str| scopes.ensure_path(path).unwrap();
                    let user = path("user:alice");
                    let (p, q) = (path("user:alice/project:p"), path("user:alice/project:q"));
                    let class =
                        VisibilityClass::of(&scopes.get(p).unwrap(), &scopes.get(user).unwrap())
                            .unwrap();
                    let file = |content: &str, scope_id: i64| {
                        let mut fact = semantic(content);
                        fact.scope_id = scope_id;
                        FactStore::new(&conn, DIM).insert(&fact).unwrap()
                    };
                    let own = [file("own a", p), file("own b", p)];
                    (class, q, own, file("of q", q))
                };
                let be =
                    SqliteBackend::from_pool(Arc::clone(&pool), Arc::new(UpcasterRegistry::new()));
                let mut night = Self {
                    be,
                    pool,
                    class,
                    other_home,
                    own,
                    foreign,
                    segment: 0,
                };
                night.segment = night.add_segment("ended", true, false);
                night
            }

            fn add_segment(&self, session: &str, ended: bool, marked: bool) -> i64 {
                let conn = self.pool.write();
                conn.execute(
                    "INSERT INTO lifecycle_segments (machine, session_id, number, start_key,
                            last_key, received_at, ended_by, ended_at, dreamt_at)
                     VALUES ('laptop', ?1, 1, '', '', ?2, ?3, ?4, ?5)",
                    params![
                        session,
                        AT,
                        ended.then_some("idle"),
                        ended.then_some(AT),
                        marked.then_some(AT)
                    ],
                )
                .unwrap();
                conn.last_insert_rowid()
            }

            /// The record of a unit that read both memories of P and decided nothing.
            fn record(&self) -> UnitRecord {
                let at: Timestamp = AT.parse().unwrap();
                UnitRecord {
                    run: AT.into(),
                    home: self.class.home(),
                    backend: "test".into(),
                    started_at: at,
                    ended_at: at,
                    failed: None,
                    read: self.own.to_vec(),
                    more: false,
                    segments: vec![self.segment],
                    no_summary: Vec::new(),
                    applied: Vec::new(),
                    held: Vec::new(),
                    refused: Vec::new(),
                    observed: Vec::new(),
                    observed_total: 0,
                    pairs_complete: true,
                }
            }

            async fn commit(&self, record: &UnitRecord) -> Result<i64> {
                let registry = UpcasterRegistry::new();
                self.be
                    .commit_nightly_unit(self.class, record, DIM, &registry)
                    .await
                    .map(|unit| unit.id.unwrap())
            }

            /// Every row of every table.
            fn dump(&self) -> Vec<(String, Vec<String>)> {
                tables(&self.pool.write())
            }

            /// Commit a record that must be refused, and check that no table changed.
            async fn refused(&self, record: &UnitRecord) -> MemoryError {
                let before = self.dump();
                let err = self.commit(record).await.unwrap_err();
                assert_eq!(self.dump(), before, "nothing is written: {err:?}");
                err
            }

            /// The record kept as unit `id`, whose columns must say what it says.
            fn kept(&self, id: i64) -> UnitRecord {
                let (run, home, report): (String, i64, String) = self
                    .pool
                    .write()
                    .query_row(
                        "SELECT run, home, report FROM nightly_units WHERE id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .unwrap();
                let record: UnitRecord = serde_json::from_str(&report).unwrap();
                assert_eq!((run, home), (record.run.clone(), record.home));
                record
            }

            fn dreamt_at(&self, segment: i64) -> Option<String> {
                self.pool
                    .write()
                    .query_row(
                        "SELECT dreamt_at FROM lifecycle_segments WHERE id = ?1",
                        [segment],
                        |r| r.get(0),
                    )
                    .unwrap()
            }

            /// The `dream_cycle` marker of a memory, when it has one.
            async fn mark(&self, fact_id: i64) -> Option<serde_json::Value> {
                let fact = self.be.get_fact(fact_id).await.unwrap();
                fact.metadata.get("dream_cycle").cloned()
            }
        }

        fn reported(delta: CycleDelta) -> ReportedDelta {
            ReportedDelta {
                delta,
                ground: "recorded outcomes".into(),
                before: None,
            }
        }

        fn rescore(fact_id: i64, adjustment: i16) -> ReportedDelta {
            reported(CycleDelta::AdjustScore {
                fact_id,
                adjustment,
            })
        }

        fn tag(fact_id: i64) -> ReportedDelta {
            reported(CycleDelta::TagOutcome {
                fact_id,
                outcome: Outcome::Positive,
            })
        }

        #[tokio::test]
        async fn a_night_refuses_what_needs_approval() {
            let night = Night::new();
            let mut record = night.record();
            record.applied = vec![
                rescore(night.own[0], 1),
                reported(CycleDelta::Quarantine {
                    fact_id: night.own[1],
                    reason: "test".into(),
                }),
            ];
            let err = night.refused(&record).await;
            assert!(
                matches!(err, MemoryError::Cycle(CycleError::NeedsApproval)),
                "{err:?}"
            );
        }

        #[tokio::test]
        async fn a_record_that_says_it_failed_is_not_committed() {
            let night = Night::new();
            let mut record = night.record();
            record.failed = Some("storage".into());
            record.applied = vec![rescore(night.own[0], 1)];
            let err = night.refused(&record).await;
            assert!(matches!(err, MemoryError::Internal(_)), "{err:?}");
        }

        #[tokio::test]
        async fn a_delta_on_a_memory_the_unit_did_not_read_is_refused() {
            let night = Night::new();
            let [read, unread] = night.own;
            for delta in [rescore(unread, 1), tag(unread)] {
                let mut record = night.record();
                record.read = vec![read];
                record.applied = vec![delta];
                let err = night.refused(&record).await;
                assert!(
                    matches!(
                        err,
                        MemoryError::Cycle(CycleError::OutsideClass { fact_id: Some(id) })
                            if id == unread
                    ),
                    "{err:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_unit_that_names_another_home_is_refused_whole() {
            let night = Night::new();
            let mut record = night.record();
            record.home = night.other_home;
            record.applied = vec![rescore(night.own[0], 1)];
            let err = night.refused(&record).await;
            assert!(
                matches!(
                    err,
                    MemoryError::Cycle(CycleError::OutsideClass { fact_id: None })
                ),
                "{err:?}"
            );
        }

        #[tokio::test]
        async fn a_memory_that_is_unknown_or_filed_elsewhere_fails_the_unit() {
            let night = Night::new();
            let mut record = night.record();
            record.read.push(999);
            let err = night.refused(&record).await;
            assert!(
                matches!(err, MemoryError::Cycle(CycleError::UnknownFact(999))),
                "{err:?}"
            );
            let mut record = night.record();
            record.read.push(night.foreign);
            let err = night.refused(&record).await;
            assert!(
                matches!(
                    err,
                    MemoryError::Cycle(CycleError::OutsideClass { fact_id: Some(id) })
                        if id == night.foreign
                ),
                "{err:?}"
            );
        }

        #[tokio::test]
        async fn a_delta_on_a_retired_memory_fails_the_unit() {
            let night = Night::new();
            let retired = night.own[1];
            FactStore::new(&night.pool.write(), DIM)
                .expire(retired, Timestamp::now())
                .unwrap();
            for delta in [rescore(retired, 1), tag(retired)] {
                let mut record = night.record();
                record.applied = vec![delta];
                let err = night.refused(&record).await;
                assert!(
                    matches!(
                        err,
                        MemoryError::Cycle(CycleError::AlreadyExpired(id)) if id == retired
                    ),
                    "{err:?}"
                );
            }
        }

        #[tokio::test]
        async fn an_adjustment_beyond_the_maximum_fails_the_unit() {
            let night = Night::new();
            let mut record = night.record();
            record.applied = vec![rescore(night.own[0], 3)];
            let err = night.refused(&record).await;
            assert!(
                matches!(
                    err,
                    MemoryError::Cycle(CycleError::AdjustmentOutOfRange { .. })
                ),
                "{err:?}"
            );
        }

        #[tokio::test]
        async fn a_segment_that_is_not_pending_fails_the_unit_whole() {
            let night = Night::new();
            let open = night.add_segment("open", false, false);
            let marked = night.add_segment("marked", true, true);
            for segment in [open, marked, 999] {
                let mut record = night.record();
                record.applied = vec![rescore(night.own[0], 1)];
                // A pending one first: its mark must be rolled back with the rest.
                record.segments = vec![night.segment, segment];
                let err = night.refused(&record).await;
                assert!(
                    matches!(err, MemoryError::NotFound(_)),
                    "{segment}: {err:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_unit_whose_report_cannot_be_kept_applies_nothing() {
            let night = Night::new();
            night
                .pool
                .write()
                .execute_batch(
                    "CREATE TRIGGER refuse_units BEFORE INSERT ON nightly_units
                     BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                )
                .unwrap();
            let mut record = night.record();
            record.applied = vec![rescore(night.own[0], 1), tag(night.own[1])];
            let err = night.refused(&record).await;
            assert!(matches!(err, MemoryError::Storage(_)), "{err:?}");
        }

        #[tokio::test]
        async fn an_applied_score_keeps_its_value_before() {
            let night = Night::new();
            let fact_id = night.own[0];
            FactStore::new(&night.pool.write(), DIM)
                .update_base_importance(fact_id, 0.98)
                .unwrap();
            let mut record = night.record();
            record.applied = vec![rescore(fact_id, 2)];
            let id = night.commit(&record).await.unwrap();
            let after = night.be.get_fact(fact_id).await.unwrap().base_importance;
            assert!((after - 1.0).abs() < f64::EPSILON, "{after}");
            let before = night.kept(id).applied[0].before.unwrap();
            assert!((before - 0.98).abs() < 1e-9, "{before}");
            assert_eq!(record.applied[0].before, None, "the caller's is untouched");
        }

        #[tokio::test]
        async fn a_unit_marks_what_it_read_and_leaves_the_stores_window() {
            let night = Night::new();
            let [kept, retired] = night.own;
            // Retired since the unit read it, and no delta names it: it is marked all the same.
            FactStore::new(&night.pool.write(), DIM)
                .expire(retired, Timestamp::now())
                .unwrap();
            let mut record = night.record();
            record.applied = vec![tag(kept)];
            let id = night.commit(&record).await.unwrap();
            let outcomes = night.be.count_outcome_signals(kept).await.unwrap();
            assert_eq!(outcomes.positive, 1);
            for fact_id in night.own {
                assert_eq!(night.mark(fact_id).await.unwrap()["cycle_id"], 0);
            }
            assert_eq!(night.mark(night.foreign).await, None);
            assert_eq!(night.kept(id), record);
            for key in ["last_dream_cycle_at", "dream_cycle_history"] {
                assert_eq!(night.be.get_config(key).await.unwrap(), None, "{key}");
            }
        }

        #[tokio::test]
        async fn a_unit_that_read_nothing_still_marks_its_segments() {
            let night = Night::new();
            let mut record = night.record();
            record.read = Vec::new();
            let id = night.commit(&record).await.unwrap();
            assert_eq!(
                night.dreamt_at(night.segment),
                Some(record.ended_at.to_utc_micros())
            );
            assert_eq!(night.kept(id), record);
            assert_eq!(night.mark(night.own[0]).await, None);
        }

        #[tokio::test]
        async fn keep_failed_unit_keeps_only_a_failure() {
            let night = Night::new();
            let unfailed = night.record();
            let mut applying = night.record();
            applying.failed = Some("storage".into());
            applying.applied = vec![rescore(night.own[0], 1)];
            let before = night.dump();
            for record in [&unfailed, &applying] {
                let err = night.be.keep_failed_unit(record).await.unwrap_err();
                assert!(matches!(err, MemoryError::Internal(_)), "{err:?}");
            }
            assert_eq!(night.dump(), before);

            let mut failed = night.record();
            failed.failed = Some("storage".into());
            let id = night.be.keep_failed_unit(&failed).await.unwrap();
            assert_eq!(night.kept(id), failed);
            assert_eq!(night.dreamt_at(night.segment), None, "the row alone");
            assert_eq!(night.mark(night.own[0]).await, None, "the row alone");
        }

        #[tokio::test]
        async fn the_backlog_is_each_homes_latest_full_or_failed_unit() {
            let night = Night::new();
            let keep = |home: i64, more: bool, failed: Option<&str>| {
                let mut record = night.record();
                record.home = home;
                record.more = more;
                record.failed = failed.map(str::to_owned);
                crate::store::nightly::insert_unit(&night.pool.write(), &record).unwrap();
            };
            keep(11, false, None);
            keep(12, true, None);
            keep(13, false, None);
            keep(10, false, Some("storage"));
            keep(10, false, None);
            // Home 13's latest comes before home 11's: the answer is in Home order, not row order.
            keep(13, false, Some("storage"));
            keep(12, false, None);
            keep(11, true, None);
            assert_eq!(night.be.nightly_backlog().await.unwrap(), [11, 13]);
        }
    }
}
