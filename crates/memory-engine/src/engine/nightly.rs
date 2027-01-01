//! One unit of the nightly job (#1289, ADR-0022): [`MemoryEngine::prepare_unit`] reads and
//! decides, [`MemoryEngine::commit_unit`] writes once. The run over the units is the server's.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use crate::cognitive::{CycleDelta, DefaultDreamCycle};
use crate::error::{CycleError, MemoryError, Result, StorageError};
use crate::graph::EdgeData;
use crate::storage::{FactFilter, TemporalFilter};
use crate::traits::ConsolidationConfig;
use crate::types::consolidation::NearPair;
use crate::types::nightly::{
    Decided, Decision, HomeSignal, KeptRun, NightlyRun, NoSummary, Observation, Proposal,
    ProposalAct, ProposalChange, ProposalRefusal, ReportedDelta, RunLine, RunNames, RunReport,
    RunUnit, SegmentWork, UnitRecord, Waiting, folded,
};
use crate::types::{Fact, FactId, MemoryKind, Timestamp, VisibilityClass, is_import};

use super::MemoryEngine;
use super::embed_queue::open_status_connection;

/// The config key of the job's last run.
pub const LAST_RUN_KEY: &str = "nightly_last_run";
/// How many near pairs one record keeps as observations.
const MAX_OBSERVED_PAIRS: usize = 200;

// The grounds a record gives. Each is a fixed phrase: a record holds no memory's text.
const USER_WROTE_IT: &str = "it names a memory the user wrote";
const RECORDED_OUTCOMES: &str = "recorded outcomes";
const NO_GROUND_TO_RETIRE: &str =
    "3 or more negative outcomes, no positive one; no accepted ground to retire";
const IDENTICAL: &str = "identical text";
const SIMILAR: &str = "similar, not identical";
const ALREADY_DECIDED: &str = "the owner has already decided this change";

/// One unit read and decided, and not yet written: [`MemoryEngine::prepare_unit`] makes it and
/// [`MemoryEngine::commit_unit`] writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedUnit {
    class: VisibilityClass,
    record: UnitRecord,
}

impl PreparedUnit {
    /// What the unit read and decided: what the commit will keep, less what it adds (the
    /// segments, the end time and the importance each rescoring replaces).
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    /// let alice = engine.ensure_scope_path("user:alice").await.unwrap();
    /// let class = engine.visibility_class(p, alice).await.unwrap();
    ///
    /// let unit = engine.prepare_unit(class, Timestamp::now()).await.unwrap();
    /// assert_eq!(unit.record().home, p);
    /// assert!(unit.record().read.is_empty()); // the project holds nothing yet
    /// # });
    /// ```
    #[must_use]
    pub const fn record(&self) -> &UnitRecord {
        &self.record
    }

    /// The record as a commit that finishes the segments `finished` would keep it, less the
    /// importance each rescoring replaces: what a dry run reports. `finished` names each segment
    /// with how it ended without a summary.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    /// use memory_engine::types::nightly::NoSummary;
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    /// let alice = engine.ensure_scope_path("user:alice").await.unwrap();
    /// let class = engine.visibility_class(p, alice).await.unwrap();
    ///
    /// let unit = engine.prepare_unit(class, Timestamp::now()).await.unwrap();
    /// let record = unit.finishing(&[(7, Some(NoSummary::WentOn)), (8, None)]);
    /// assert_eq!(record.segments, [7, 8]);
    /// assert_eq!(record.no_summary, [(7, NoSummary::WentOn)]);
    /// # });
    /// ```
    #[must_use]
    pub fn finishing(&self, finished: &[(i64, Option<NoSummary>)]) -> UnitRecord {
        let mut record = self.record.clone();
        record.segments = finished.iter().map(|&(segment, _)| segment).collect();
        record.no_summary = finished
            .iter()
            .filter_map(|&(segment, how)| Some((segment, how?)))
            .collect();
        record.ended_at = Timestamp::now();
        record
    }
}

impl MemoryEngine {
    /// Read one unit of the nightly job over `class` and decide what its record says; nothing is
    /// written. `run` is when the run began, which names it.
    ///
    /// The unit reads what [`run_unit_cycle`](Self::run_unit_cycle) reads with a
    /// [`DefaultDreamCycle`], then lists the [near pairs](Self::near_pairs_of) of those
    /// memories. A rescoring and an outcome tag are to be applied; a promotion, and the
    /// retirement of a captured copy whose text is identical up to whitespace and case, are held;
    /// the rest is observed or refused. No text of a memory enters the record.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine, `CycleError::UnsupportedDelta` for a delta
    /// that no rule places, or a store or cycle error.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    /// let alice = engine.ensure_scope_path("user:alice").await.unwrap();
    /// let class = engine.visibility_class(p, alice).await.unwrap();
    ///
    /// let unit = engine.prepare_unit(class, Timestamp::now()).await.unwrap();
    /// assert!(unit.record().held.is_empty());
    /// # });
    /// ```
    pub async fn prepare_unit(
        &self,
        class: VisibilityClass,
        run: Timestamp,
    ) -> Result<PreparedUnit> {
        let mut record = blank_record(run, class.home());
        let unit = self
            .run_unit_cycle(class, &DefaultDreamCycle::with_defaults())
            .await?;
        let report = unit.report();
        record.read.clone_from(&report.metadata.processed_ids);
        record.more = unit.more();
        record.refused = unit
            .refused()
            .iter()
            .map(|delta| reported(delta.clone(), USER_WROTE_IT))
            .collect();
        for delta in &report.deltas {
            match delta {
                delta if delta.applies_unreviewed() => record
                    .applied
                    .push(reported(delta.clone(), RECORDED_OUTCOMES)),
                CycleDelta::Promote { provenance, .. } => {
                    let ground = format!(
                        "the most important of {} similar memories",
                        provenance.source_count
                    );
                    record.held.push(reported(delta.clone(), ground));
                }
                CycleDelta::Quarantine { fact_id, .. } => record.observed.push(Observation {
                    facts: vec![*fact_id],
                    similarity: None,
                    ground: NO_GROUND_TO_RETIRE.into(),
                }),
                _ => return Err(CycleError::UnsupportedDelta.into()),
            }
        }
        if !record.read.is_empty() {
            self.add_near_pairs(class, &mut record).await?;
        }
        self.refuse_the_decided(&mut record).await?;
        Ok(PreparedUnit { class, record })
    }

    /// Move from `held` to `refused` each proposal whose change the owner already decided
    /// (#1396): a decided change is not held again, in a dry run either.
    async fn refuse_the_decided(&self, record: &mut UnitRecord) -> Result<()> {
        if record.held.is_empty() {
            return Ok(());
        }
        let deltas: Vec<CycleDelta> = record.held.iter().map(|held| held.delta.clone()).collect();
        let decided = self.storage.nightly_decided(&deltas).await?;
        let mut decided = decided.into_iter();
        let (again, held): (Vec<_>, Vec<_>) = std::mem::take(&mut record.held)
            .into_iter()
            .partition(|_| decided.next().unwrap_or(false));
        record.held = held;
        record.refused.extend(
            again
                .into_iter()
                .map(|held| reported(held.delta, ALREADY_DECIDED)),
        );
        Ok(())
    }

    /// Decide the held proposal at `unit`/`position`, for the owner (#1396, ADR-0022 §9):
    /// apply it, reject it, or revert it once applied. The change and its record are one
    /// transaction ([`decide_nightly_proposal`](crate::storage::ConsolidationStore::decide_nightly_proposal)
    /// says what is checked), and the in-memory graph follows.
    ///
    /// A promotion is applied on the owner's word alone (ADR-0022 §7, as amended on
    /// 2026-12-30): no policy of ADR-0010 is evaluated and the check of #161 does not run.
    ///
    /// # Errors
    ///
    /// Nothing is written on an error but one: `MemoryError::IndexInconsistent` comes after
    /// the decision was kept, when the vector index or the in-memory graph could not follow.
    /// Reopening the engine loads both again from the store; asking again is refused by the
    /// kept decision. A caller that drops the call once the write has begun leaves the same
    /// state behind, as for every write that tells the index after its commit: drive it to
    /// its end, as the server's route does in a task of its own. Otherwise: `MemoryError::NotFound`
    /// when the unit holds no proposal there; [`CycleError::Proposal`] with the refusal;
    /// `MemoryError::ReadOnly` on a read-only engine; `MemoryError::Storage`.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::MemoryError;
    /// use memory_engine::types::nightly::ProposalAct;
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let none = engine.decide_proposal(1, 0, ProposalAct::Reject).await;
    /// assert!(matches!(none, Err(MemoryError::NotFound(_))));
    /// # });
    /// ```
    pub async fn decide_proposal(
        &self,
        unit: i64,
        position: usize,
        act: ProposalAct,
    ) -> Result<Decision> {
        self.ensure_open()?;
        self.ensure_writable()?;
        // An apply and its revert told the index and the graph in the other order would leave
        // a restored memory out of both.
        let _one_at_a_time = self.deciding.lock().await;
        if act == ProposalAct::Apply {
            self.require_a_clean_promotion(unit, position).await?;
        }
        let decided = self
            .storage
            .decide_nightly_proposal(unit, position, act, self.embed_dim)
            .await?;
        self.settle_decision(decided).await
    }

    /// A promotion copies its source's text and metadata and writes its provenance: what
    /// today's redaction would change is refused, as [`promote`](Self::promote) refuses or
    /// scrubs it. Nothing is rewritten on the way.
    async fn require_a_clean_promotion(&self, unit: i64, position: usize) -> Result<()> {
        let Some(held) = self.storage.nightly_held(unit, position).await? else {
            return Ok(());
        };
        let CycleDelta::Promote {
            fact_id,
            provenance,
        } = held.delta
        else {
            return Ok(());
        };
        // A memory that is gone is the store's refusal to give, with its own words; a read that
        // failed decides nothing.
        let source = match self.storage.get_fact(fact_id).await {
            Ok(source) => source,
            Err(MemoryError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let denylist = &self.literals(&[]);
        let mut metadata = source.metadata.clone();
        let clean = crate::redact::require_clean(&source.content, denylist).is_ok()
            && crate::redact::scrub_json(&mut metadata, denylist)? == 0
            && crate::redact::scrub_with(&provenance.method_version, denylist)?.1 == 0;
        if clean {
            Ok(())
        } else {
            Err(CycleError::Proposal(ProposalRefusal::NotClean(fact_id)).into())
        }
    }

    /// What follows a kept decision: the graph, then the index's word. For a retirement,
    /// applied or reverted, the retired memory's edges in the graph become what a reopen would
    /// load: dropped, then its active ones added back from the store. The decision is kept
    /// whatever happens here: a graph that could not be read again is said as the index's
    /// failure is, never as a refusal.
    async fn settle_decision(&self, decided: Decided) -> Result<Decision> {
        let Decided { decision, index } = decided;
        if decision.change == ProposalChange::Retire && decision.made.is_some() {
            self.reread_edges(decision.fact_id).await.map_err(|_| {
                MemoryError::IndexInconsistent {
                    fact_id: decision.fact_id,
                    detail: "the decision is kept; the graph was not read again".into(),
                }
            })?;
        }
        index.map(|()| decision)
    }

    /// Make the edges of memory `id` in the graph what a reopen would load from the store.
    pub(super) async fn reread_edges(&self, id: FactId) -> Result<()> {
        let mut edges = self.storage.list_active_edges_by_source(id).await?;
        edges.extend(self.storage.list_active_edges_by_target(id).await?);
        let mut graph = self.graph.write();
        let mut touched = graph.neighbors_undirected(id);
        touched.push(id);
        graph.remove_edges_by_fact(id);
        for edge in edges {
            graph.add_edge(
                edge.source_fact_id,
                edge.target_fact_id,
                EdgeData {
                    edge_id: edge.id,
                    relation_type: edge.relation_type,
                    weight: edge.weight,
                },
            );
        }
        // A reopen loads edges only: a memory left with none is no node of the graph.
        for node in touched {
            if graph.degree(node) == 0 {
                graph.remove_node(node);
            }
        }
        drop(graph);
        Ok(())
    }

    /// Add to `record` what the near pairs of the memories it read say.
    async fn add_near_pairs(&self, class: VisibilityClass, record: &mut UnitRecord) -> Result<()> {
        let config = ConsolidationConfig::default();
        let listed = self.near_pairs_of(class, &config, &record.read).await?;
        record.pairs_complete = listed.complete;
        let named: BTreeSet<FactId> = listed
            .pairs
            .iter()
            .flat_map(|pair| [pair.older, pair.newer])
            .collect();
        // Read after the listing: a memory moved or retired since then is not found.
        let filter = FactFilter::new()
            .scope_ids([class.home()])
            .temporal(TemporalFilter::AsOf(Timestamp::now()));
        let members = self
            .storage
            .get_facts(&named.into_iter().collect::<Vec<_>>(), &filter)
            .await?;
        sort_pairs(record, &listed.pairs, &members);
        Ok(())
    }

    /// Write a prepared unit in one transaction and return it as kept, with its ID: the rescorings and
    /// outcome tags, the marks of the memories it read, the marks of the segments in `finished`
    /// and the record itself. `finished` names each segment with how it ended without a summary.
    ///
    /// The held proposals are kept, not acted on.
    ///
    /// # Errors
    ///
    /// Nothing is written on any error. `MemoryError::EmbeddingReopenRequired` on a handle that
    /// a reconstruction fenced; `MemoryError::ReadOnly` on a read-only engine;
    /// [`CycleError::OutsideClass`] when a memory the unit read is no longer filed at its Home;
    /// `CycleError::UnknownFact` or `AlreadyExpired` when a memory it rescores is gone;
    /// `MemoryError::NotFound` when a segment is not one that ended and has no mark;
    /// `MemoryError::Storage` on a backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    /// let alice = engine.ensure_scope_path("user:alice").await.unwrap();
    /// let class = engine.visibility_class(p, alice).await.unwrap();
    ///
    /// let unit = engine.prepare_unit(class, Timestamp::now()).await.unwrap();
    /// let kept = engine.commit_unit(&unit, &[]).await.unwrap();
    /// assert!(kept.id.is_some() && kept.record.segments.is_empty());
    /// # });
    /// ```
    pub async fn commit_unit(
        &self,
        unit: &PreparedUnit,
        finished: &[(i64, Option<NoSummary>)],
    ) -> Result<RunUnit> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let record = unit.finishing(finished);
        self.storage
            .commit_nightly_unit(unit.class, &record, self.embed_dim, &self.upcaster_registry)
            .await
    }

    /// The record of a unit of `run` over the scope `home` that failed, unwritten: what
    /// [`fail_unit`](Self::fail_unit) keeps, and what a dry run reports in its place.
    /// `class_of_error` names the kind of error: its message may quote a memory, so no record
    /// holds it.
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine::MemoryEngine;
    /// use memory_engine::types::Timestamp;
    ///
    /// let record = MemoryEngine::failed_unit(3, Timestamp::now(), "storage");
    /// assert_eq!((record.home, record.failed.as_deref()), (3, Some("storage")));
    /// ```
    #[must_use]
    pub fn failed_unit(home: i64, run: Timestamp, class_of_error: &'static str) -> UnitRecord {
        let mut record = blank_record(run, home);
        record.failed = Some(class_of_error.to_owned());
        record
    }

    /// Keep the [record of a failed unit](Self::failed_unit), so that the next run takes that
    /// Home again; returns it as kept, with its ID.
    ///
    /// # Errors
    ///
    /// `MemoryError::EmbeddingReopenRequired` on a handle that a reconstruction fenced,
    /// `MemoryError::ReadOnly` on a read-only engine, `MemoryError::Storage` on a backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    ///
    /// engine.fail_unit(p, Timestamp::now(), "storage").await.unwrap();
    /// assert_eq!(engine.nightly_backlog().await.unwrap(), [p]);
    /// # });
    /// ```
    pub async fn fail_unit(
        &self,
        home: i64,
        run: Timestamp,
        class_of_error: &'static str,
    ) -> Result<RunUnit> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let record = Self::failed_unit(home, run, class_of_error);
        let id = self.storage.keep_failed_unit(&record).await?;
        Ok(RunUnit {
            id: Some(id),
            record,
        })
    }

    /// The IDs of the ended lifecycle segments the nightly job has not marked, in ID order.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// assert!(engine.pending_segments().await.unwrap().is_empty());
    /// # });
    /// ```
    pub async fn pending_segments(&self) -> Result<Vec<i64>> {
        self.storage.pending_segments().await
    }

    /// What the segments of `listed` that belong to the session of segment `id` ask of the
    /// nightly job, in ID order: the Homes each touched, whether one of its memories still waits
    /// for a vector, and whether it ended without a summary. The session's events are read
    /// once for all of them (#1397); `listed` is the caller's reading of
    /// [`pending_segments`](Self::pending_segments).
    ///
    /// # Errors
    ///
    /// `MemoryError::NotFound` when no segment has the ID `id`, `MemoryError::Storage` on a
    /// backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let err = engine.session_work(7, &[7]).await.unwrap_err();
    /// assert!(matches!(err, memory_engine::MemoryError::NotFound(_)));
    /// # });
    /// ```
    pub async fn session_work(&self, id: i64, listed: &[i64]) -> Result<Vec<SegmentWork>> {
        self.storage.session_work(id, listed).await
    }

    /// What the nightly job orders `homes` by (#1366), one entry per Home in the order given:
    /// when a session start was last served one of its memories, and whether it holds a how-to
    /// note that no unit has read yet.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let signals = engine.nightly_signals(&[1]).await.unwrap();
    /// assert_eq!((signals[0].home, signals[0].served_at, signals[0].how_to), (1, None, false));
    /// # });
    /// ```
    pub async fn nightly_signals(&self, homes: &[i64]) -> Result<Vec<HomeSignal>> {
        self.storage.nightly_signals(homes).await
    }

    /// The scope IDs of the Homes whose latest kept unit was full or failed, in ID order.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// assert!(engine.nightly_backlog().await.unwrap().is_empty());
    /// # });
    /// ```
    pub async fn nightly_backlog(&self) -> Result<Vec<i64>> {
        self.storage.nightly_backlog().await
    }

    /// The names a report gives what `units` point at: each Home's scope path, and the session
    /// of each segment one of them lists without a summary. An ID whose row is gone has no entry.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    ///
    /// let unit = engine.fail_unit(p, Timestamp::now(), "storage").await.unwrap();
    /// let names = engine.nightly_names(&[unit]).await.unwrap();
    /// assert_eq!(names.homes[&p], "user:alice/project:p");
    /// # });
    /// ```
    pub async fn nightly_names(&self, units: &[RunUnit]) -> Result<RunNames> {
        self.storage.nightly_names(units).await
    }

    /// Keep `run` as the job's last run, in place of the one before.
    ///
    /// # Errors
    ///
    /// `MemoryError::EmbeddingReopenRequired` on a handle that a reconstruction fenced,
    /// `MemoryError::ReadOnly` on a read-only engine, `MemoryError::Storage` on a backend failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    /// use memory_engine::types::nightly::{NightlyRun, NightlyTrigger};
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let run = NightlyRun {
    ///     run: Timestamp::now(),
    ///     trigger: NightlyTrigger::Request,
    ///     ended_at: None,
    ///     waiting: 0,
    /// };
    /// engine.keep_nightly_run(&run).await.unwrap();
    /// # });
    /// ```
    pub async fn keep_nightly_run(&self, run: &NightlyRun) -> Result<()> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let value = serde_json::to_string(run)?;
        self.storage.set_config(LAST_RUN_KEY, &value).await
    }
}

/// The job's last run as the store holds it; `None` before the first run.
///
/// The units are those it kept, in the order it kept them, with the names of their Homes and
/// segments as the store has them now. Read through one read-only connection, like
/// [`read_quarantined`](crate::read_quarantined): no engine, no store lock, no migration.
///
/// # Errors
///
/// Returns `MemoryError::Storage` if the file cannot be opened read-only,
/// `MemoryError::Migration` if its schema version is not this binary's, and
/// `MemoryError::Serialization` if a kept value is not one this binary reads.
///
/// # Examples
///
/// ```
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// use memory_engine::types::Timestamp;
/// use memory_engine::types::nightly::{NightlyRun, NightlyTrigger};
///
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("memory.db");
/// let mut engine = memory_engine::MemoryEngine::builder(4).path(&db).build()?;
/// assert_eq!(memory_engine::read_last_nightly(&db)?, None);
///
/// let home = engine.ensure_scope_path("user:alice").await?;
/// let run = NightlyRun {
///     run: Timestamp::now(),
///     trigger: NightlyTrigger::Request,
///     ended_at: None,
///     waiting: 0,
/// };
/// engine.keep_nightly_run(&run).await?;
/// engine.fail_unit(home, run.run, "storage").await?;
///
/// let last = memory_engine::read_last_nightly(&db)?.unwrap();
/// assert_eq!((last.run, last.units.len()), (run, 1));
/// assert_eq!(last.names.homes[&home], "user:alice");
/// engine.close().await?;
/// # Ok::<(), memory_engine::MemoryError>(())
/// # }).unwrap();
/// ```
pub fn read_last_nightly(db: &Path) -> Result<Option<RunReport>> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    let Some(run) = last_run(&tx)? else {
        return Ok(None);
    };
    let units = crate::store::nightly::latest_units(&tx, &run_name(run.run))?;
    let names = crate::store::nightly::names(&tx, &units)?;
    Ok(Some(RunReport { run, units, names }))
}

/// The job's last run as the store keeps it, read inside `tx`.
fn last_run(tx: &rusqlite::Transaction<'_>) -> Result<Option<NightlyRun>> {
    crate::store::schema::get_config(tx, LAST_RUN_KEY)?
        .map(|value| Ok(serde_json::from_str(&value)?))
        .transpose()
}

/// Every kept run of the store at `db`, newest first (#1365), read as [`read_last_nightly`]
/// reads the last one: read-only, never migrating, beside a running server.
///
/// A run is kept through its units. The last run is listed also while it holds none, because
/// it found nothing to do or has not committed its first unit; an older run with no unit left
/// no trace.
///
/// # Errors
///
/// As [`read_last_nightly`].
pub fn read_nightly_runs(db: &Path) -> Result<Vec<RunLine>> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    let mut lines = crate::store::nightly::runs(&tx)?;
    if let Some(last) = last_run(&tx)? {
        let run = run_name(last.run);
        if !lines.iter().any(|line| line.run == run) {
            lines.push(RunLine {
                run,
                units: 0,
                failed: 0,
                held: 0,
                observed: 0,
                decided: Vec::new(),
            });
            lines.sort_by(|a, b| b.run.cmp(&a.run));
        }
    }
    Ok(lines)
}

/// The kept run named `run`, as [`read_nightly_runs`] lists it, with its units and their names,
/// all from one read transaction; `None` when no such run is kept.
///
/// # Errors
///
/// As [`read_last_nightly`].
pub fn read_nightly_run(db: &Path, run: &str) -> Result<Option<KeptRun>> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    let units = crate::store::nightly::units_of(&tx, run)?;
    let last = last_run(&tx)?.filter(|last| run_name(last.run) == run);
    if units.is_empty() && last.is_none() {
        return Ok(None);
    }
    let names = crate::store::nightly::names(&tx, &units)?;
    let decided = crate::store::nightly::decisions_of(&tx, run)?
        .into_iter()
        .map(|decision| (format!("{}/{}", decision.unit, decision.position), decision))
        .collect();
    Ok(Some(KeptRun {
        run: run.to_owned(),
        last,
        units,
        names,
        decided,
    }))
}

/// The proposal at `position` (from 0) in the `held` of the kept unit `unit`, with the memories
/// it names as the store holds them now.
///
/// All from one read transaction; `None` when the unit is not kept or holds nothing there.
///
/// # Errors
///
/// As [`read_last_nightly`].
pub fn read_nightly_proposal(db: &Path, unit: i64, position: usize) -> Result<Option<Proposal>> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    let Some(held) = crate::store::nightly::unit(&tx, unit)?
        .and_then(|kept| kept.record.held.into_iter().nth(position))
    else {
        return Ok(None);
    };
    crate::store::nightly::proposal(&tx, unit, position, held).map(Some)
}

/// What waits for the owner over every kept run (#1429): the next ten promotions to judge, how
/// many wait in all, and the identical copies one command retires.
///
/// A proposal waits while it is undecided and `apply` would still find what it needs. All from
/// one read transaction, beside a running server.
///
/// # Errors
///
/// As [`read_last_nightly`].
///
/// # Examples
///
/// ```
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("memory.db");
/// let mut engine = memory_engine::MemoryEngine::builder(4).path(&db).build()?;
/// let waiting = memory_engine::read_nightly_next(&db)?;
/// assert_eq!((waiting.promotions, waiting.copies.len()), (0, 0));
/// engine.close().await?;
/// # Ok::<(), memory_engine::MemoryError>(())
/// # }).unwrap();
/// ```
pub fn read_nightly_next(db: &Path) -> Result<Waiting> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    crate::store::nightly::waiting(&tx, Timestamp::now())
}

/// How a run is named in its units' rows.
fn run_name(run: Timestamp) -> String {
    run.to_utc_micros()
}

/// The record of a unit of `run` over `home` that has read and decided nothing.
fn blank_record(run: Timestamp, home: i64) -> UnitRecord {
    let now = Timestamp::now();
    UnitRecord {
        run: run_name(run),
        home,
        backend: DefaultDreamCycle::METHOD_VERSION.to_owned(),
        started_at: now,
        ended_at: now,
        failed: None,
        read: Vec::new(),
        more: false,
        segments: Vec::new(),
        no_summary: Vec::new(),
        applied: Vec::new(),
        held: Vec::new(),
        refused: Vec::new(),
        observed: Vec::new(),
        observed_total: 0,
        pairs_complete: true,
    }
}

fn reported(delta: CycleDelta, ground: impl Into<String>) -> ReportedDelta {
    ReportedDelta {
        delta,
        ground: ground.into(),
        before: None,
    }
}

/// Hold the retirement of each identical copy and observe the other pairs (ADR-0022 §5).
/// `members` holds the pairs' memories as read after the listing: a pair without one is dropped.
fn sort_pairs(record: &mut UnitRecord, pairs: &[NearPair], members: &HashMap<FactId, Fact>) {
    // The copy to keep ranks first: the user's, then the one valid first. An import comes last: no
    // session start offers it, so it stands for no other copy (#1431).
    let rank = |fact: &Fact| {
        let captured = MemoryKind::of(fact).is_captured();
        let valid = fact.t_valid.unwrap_or(fact.t_created);
        (is_import(&fact.metadata), captured, valid, fact.id)
    };
    let texts: HashMap<FactId, String> = members
        .iter()
        .map(|(&id, fact)| (id, folded(&fact.content)))
        .collect();
    let mut kept: HashMap<&str, &Fact> = HashMap::new();
    let mut retired: BTreeMap<FactId, &str> = BTreeMap::new();
    let mut observed: Vec<(&NearPair, &str)> = Vec::new();
    for pair in pairs {
        let (Some(older), Some(newer)) = (members.get(&pair.older), members.get(&pair.newer))
        else {
            continue;
        };
        let text = texts[&older.id].as_str();
        if text != texts[&newer.id] {
            observed.push((pair, SIMILAR));
            continue;
        }
        let (keep, copy) = if rank(older) < rank(newer) {
            (older, newer)
        } else {
            (newer, older)
        };
        let best = kept.entry(text).or_insert(keep);
        if rank(keep) < rank(best) {
            *best = keep;
        }
        // A copy the user wrote is never retired, nor an import: the pair is only observed.
        if MemoryKind::of(copy).is_captured() {
            retired.insert(copy.id, text);
        } else {
            observed.push((pair, IDENTICAL));
        }
    }
    record
        .held
        .extend(retired.into_iter().map(|(old_id, text)| {
            let new_id = kept[text].id;
            reported(CycleDelta::Supersede { old_id, new_id }, IDENTICAL)
        }));
    record.observed_total = record.observed.len() + observed.len();
    observed.sort_by(|(a, _), (b, _)| b.similarity.total_cmp(&a.similarity));
    record.observed.extend(
        observed
            .into_iter()
            .take(MAX_OBSERVED_PAIRS)
            .map(|(pair, ground)| Observation {
                facts: vec![pair.older, pair.newer],
                similarity: Some(pair.similarity),
                ground: ground.into(),
            }),
    );
}

#[cfg(test)]
mod tests {
    use me_types::types::nightly::Verdict;

    use super::*;

    /// A kept decision whose index notice failed still reaches the graph, and the failure is
    /// what the caller gets (#1396).
    #[tokio::test]
    async fn a_kept_decision_whose_index_notice_failed_still_reaches_the_graph() {
        let engine = MemoryEngine::builder(4).build().unwrap();
        // The graph still has the edge of a memory the store holds no active edge for.
        let stale = EdgeData {
            edge_id: 1,
            relation_type: crate::types::RelationType::Supersedes,
            weight: 1.0,
        };
        engine.graph.write().add_edge(8, 7, stale);
        assert_eq!(engine.graph_degree(7), 1);
        let decided = Decided {
            decision: Decision {
                unit: 1,
                position: 0,
                change: ProposalChange::Retire,
                fact_id: 7,
                decision: Verdict::Applied,
                decided_at: Timestamp::now(),
                made: Some(1),
                reverted_at: Some(Timestamp::now()),
                trace: serde_json::Value::Null,
            },
            index: Err(MemoryError::IndexInconsistent {
                fact_id: 7,
                detail: "told by hand".into(),
            }),
        };

        let settled = engine.settle_decision(decided).await;

        assert!(
            matches!(
                settled,
                Err(MemoryError::IndexInconsistent { fact_id: 7, .. })
            ),
            "{settled:?}"
        );
        assert_eq!(engine.graph_degree(7), 0, "as a reopen loads it");
        assert!(!engine.graph_has_node(7) && !engine.graph_has_node(8));
    }
}
