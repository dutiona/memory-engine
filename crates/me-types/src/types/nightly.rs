//! The nightly derived job's vocabulary (#1289): what an ended segment asks of the night, and
//! what the night keeps of each unit it ran.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::cycle_report::CycleDelta;
use crate::types::{FactId, Timestamp};

/// What one lifecycle segment asks of the nightly job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentWork {
    /// The segment's row ID.
    pub segment: i64,
    /// The key of its first event, as the store's text whose byte order is the key's order: the
    /// segment's age. Its row ID is no age: an older session that arrives later has the larger.
    pub start: String,
    /// The scopes of its events and the current scopes of the active memories made from them,
    /// sorted, each once.
    pub homes: Vec<i64>,
    /// Whether one of those memories still waits in the embedding queue for its vector.
    pub waiting: bool,
    /// How the segment ended without a summary; `None` when it has one or calls for none.
    pub no_summary: Option<NoSummary>,
}

/// What the order of a nightly run reads of one Home (#1366, ADR-0022 §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeSignal {
    /// The Home's scope ID.
    pub home: i64,
    /// When a session start was last served a memory of the Home; `None` when none ever was.
    pub served_at: Option<Timestamp>,
    /// Whether the Home holds an active how-to note that no unit has read yet.
    pub how_to: bool,
}

/// How a segment ended without a summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoSummary {
    /// The main agent's last prompt, tool call or turn end left no final message.
    WentOn,
    /// The main agent's last turn ended on an API error.
    Error,
}

/// One unit of the nightly job, as its `nightly_units` row keeps it.
///
/// A row is never rewritten and a proposal is addressed as `<unit id>/<position in held>`, so the
/// serialized form is a contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitRecord {
    /// The run the unit belongs to: the run's start, in RFC 3339.
    pub run: String,
    /// The scope ID of the Home the unit ran over.
    pub home: i64,
    /// The deterministic backend that ran.
    pub backend: String,
    pub started_at: Timestamp,
    pub ended_at: Timestamp,
    /// The class of the error that failed the unit, never its message, which may quote a memory.
    pub failed: Option<String>,
    /// The memories the unit read; its commit marks them.
    pub read: Vec<FactId>,
    /// Whether the unit was full, so that memories may remain.
    pub more: bool,
    /// The IDs of the lifecycle segments its commit marks.
    pub segments: Vec<i64>,
    /// Which of `segments` ended without a summary, and how.
    pub no_summary: Vec<(i64, NoSummary)>,
    /// The deltas its commit applies.
    pub applied: Vec<ReportedDelta>,
    /// The proposals that wait for the owner.
    pub held: Vec<ReportedDelta>,
    /// The retirements a unit may not propose.
    pub refused: Vec<ReportedDelta>,
    /// What the unit saw and proposes nothing for.
    pub observed: Vec<Observation>,
    /// How many observations there were, of which `observed` may keep only some.
    pub observed_total: usize,
    /// `false` when near pairs may be missing from `held` and `observed`.
    pub pairs_complete: bool,
}

/// One delta of a unit, with why it is where it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportedDelta {
    pub delta: CycleDelta,
    /// A fixed phrase, never a memory's text.
    pub ground: String,
    /// The base importance an applied rescoring replaced, without which a clamped one could not
    /// be reverted; `None` otherwise.
    pub before: Option<f64>,
}

/// Something a unit saw about some memories and proposes nothing for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    pub facts: Vec<FactId>,
    /// The similarity of a near pair.
    pub similarity: Option<f32>,
    /// A fixed phrase, never a memory's text.
    pub ground: String,
}

/// The job's last run, as the store keeps it under one `config` value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NightlyRun {
    /// When the run started, which names it among the units' rows.
    pub run: Timestamp,
    pub trigger: NightlyTrigger,
    /// `None` while the run is going, and after one that did not finish.
    pub ended_at: Option<Timestamp>,
    /// How many segments it left waiting on the embedding queue.
    pub waiting: usize,
}

/// One kept run as `nightly list` shows it (#1365): its key and what its units hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLine {
    /// The run's key, as every unit of it holds it: its start, to the microsecond.
    pub run: String,
    /// The units kept.
    pub units: u64,
    /// The units that failed.
    pub failed: u64,
    /// The proposals that wait for the owner.
    pub held: u64,
    /// The observations, every one counted, also those a unit's list left out.
    pub observed: u64,
    /// What the owner decided on this run's proposals, by unit and position (#1396). `held`
    /// counts what still waits.
    #[serde(default)]
    pub decided: Vec<Decision>,
}

/// One kept run as `nightly show` reads it (#1365): any run, where a [`RunReport`] is the last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeptRun {
    /// The run's key, as [`RunLine::run`].
    pub run: String,
    /// The run's own record (its trigger, its end, its waiting count), which the store keeps
    /// for the last run only.
    pub last: Option<NightlyRun>,
    /// Its units, in the order they were kept.
    pub units: Vec<RunUnit>,
    /// The names of what the records point at by ID.
    pub names: RunNames,
    /// What the owner decided on this run's proposals, by address (`<unit>/<position>`).
    #[serde(default)]
    pub decided: BTreeMap<String, Decision>,
}

/// One held proposal with the memories it names (#1365), addressed as `<unit>/<position>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    /// The ID of the unit that holds it.
    pub unit: i64,
    /// Its position in the unit's `held`, from 0.
    pub position: usize,
    /// The proposal as the unit keeps it.
    pub held: ReportedDelta,
    /// The memories it names: a promotion's one memory; a retirement's old one, then its new
    /// one; none for any other change.
    pub memories: Vec<ProposalMemory>,
    /// What the owner decided on it; `None` while it is held.
    #[serde(default)]
    pub decision: Option<Decision>,
}

/// What waits for the owner over every kept run (#1429).
///
/// A proposal waits while nothing was decided on it, or on the same change at another address,
/// and what its `apply` needs still holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    /// The promotions to judge next, ten at most: first those whose memory a session start was
    /// served last, then the most important.
    pub next: Vec<NextProposal>,
    /// How many promotions wait, those of `next` included.
    pub promotions: usize,
    /// The `(unit, position)` of each retirement of an identical copy that waits, each copy once.
    /// A copy that a waiting promotion would pin is left out until that is decided.
    pub copies: Vec<(i64, usize)>,
}

/// A promotion of [`Waiting::next`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NextProposal {
    #[serde(flatten)]
    pub proposal: Proposal,
    /// When a session start was last served its memory; `None` when none ever was.
    pub shown_at: Option<Timestamp>,
}

/// A memory that a proposal names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalMemory {
    pub id: FactId,
    /// The memory as the store holds it now; `None` once it was erased.
    pub found: Option<FoundMemory>,
}

/// What the store holds of a memory that a proposal names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundMemory {
    /// Its text.
    pub content: String,
    /// Its kind, as `recall` labels it.
    pub kind: String,
    /// The scope path of its Home.
    pub home: String,
    /// Whether it is still active: not expired.
    pub active: bool,
}

/// What one run of the job answers with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    /// The run as the store keeps it; a dry run's is not kept.
    pub run: NightlyRun,
    /// One unit per Home, in the order they ran.
    pub units: Vec<RunUnit>,
    /// The names of what the records point at by ID.
    pub names: RunNames,
}

/// The names that go with a report and never into a kept row: a record holds no scope path,
/// machine or session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunNames {
    /// The scope path of each unit's Home, while the scope exists.
    pub homes: BTreeMap<i64, String>,
    /// The segments that some unit lists in `no_summary`, by row ID.
    pub segments: BTreeMap<i64, SegmentName>,
}

/// Which session a segment is of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentName {
    pub machine: String,
    pub session_id: String,
    /// The segment's number within its session.
    pub number: i64,
}

/// One unit of a run. Once kept, its ID and a position in `held` address a proposal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunUnit {
    /// The ID of its `nightly_units` row; `None` in a dry run, which keeps no row.
    pub id: Option<i64>,
    pub record: UnitRecord,
}

/// What started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NightlyTrigger {
    Schedule,
    Request,
}

/// What the owner asks of one held proposal (#1396).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalAct {
    /// Make the change the proposal names.
    Apply,
    /// Record that it is refused: the same change is not held again.
    Reject,
    /// Undo an applied proposal.
    Revert,
}

/// The kind of change a held proposal makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalChange {
    /// Pin a copy of a memory, with its lineage.
    Promote,
    /// Expire a copy for the memory that is kept, with the `supersedes` edge.
    Retire,
}

impl ProposalChange {
    /// The change `delta` makes and the memory it acts on: the source of a promotion, the copy
    /// a retirement expires. `None` for a delta that is never held.
    #[must_use]
    pub const fn of(delta: &CycleDelta) -> Option<(Self, FactId)> {
        match delta {
            CycleDelta::Promote { fact_id, .. } => Some((Self::Promote, *fact_id)),
            CycleDelta::Supersede { old_id, .. } => Some((Self::Retire, *old_id)),
            _ => None,
        }
    }

    /// The word the store keeps.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Promote => "promote",
            Self::Retire => "retire",
        }
    }
}

/// What the owner decided. A held proposal has no decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Applied,
    Rejected,
}

impl Verdict {
    /// The word the store keeps.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Rejected => "rejected",
        }
    }
}

/// The owner's decision on the proposal at `unit`/`position`, as kept (#1396). It is written in
/// the transaction of the change it records, and a proposal is decided once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub unit: i64,
    pub position: usize,
    pub change: ProposalChange,
    /// The memory acted on: the source of a promotion, the copy retired.
    pub fact_id: FactId,
    pub decision: Verdict,
    pub decided_at: Timestamp,
    /// What an applied decision made: the pinned copy, or the `supersedes` edge.
    pub made: Option<i64>,
    /// When an applied decision was undone. A reverted proposal is closed.
    pub reverted_at: Option<Timestamp>,
    /// The unit's ground and the checks that passed. It lists what ran and nothing else.
    pub trace: serde_json::Value,
}

impl Decision {
    /// `applied`, `rejected` or `reverted`: how a proposal that is no longer held is shown.
    #[must_use]
    pub const fn state(&self) -> &'static str {
        match (self.decision, &self.reverted_at) {
            (Verdict::Rejected, _) => "rejected",
            (Verdict::Applied, None) => "applied",
            (Verdict::Applied, Some(_)) => "reverted",
        }
    }
}

/// A decision that is kept, with what the vector index said afterwards. The index is told after
/// the commit, and its failure (`MemoryError::IndexInconsistent`) does not undo the decision.
#[derive(Debug)]
pub struct Decided {
    pub decision: Decision,
    pub index: crate::error::Result<()>,
}

/// Why a decision is refused, with nothing written. IDs and fixed words only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProposalRefusal {
    /// The address already has a decision.
    #[error("the proposal is already {0}")]
    Decided(&'static str),
    /// The same change to the same memory was decided at another address.
    #[error("the same change to memory {0} was already decided")]
    SameChange(FactId),
    /// A memory the proposal names is no longer as its ground needs it.
    #[error("memory {0} changed since the report")]
    Changed(FactId),
    /// Only an applied proposal is reverted.
    #[error("the proposal is {0}, not applied")]
    NotApplied(&'static str),
    /// What an applied decision wrote no longer stands as written.
    #[error("what was applied changed since: {0} {1}")]
    AppliedChanged(&'static str, i64),
    /// A kind of proposal that cannot be decided.
    #[error("{0} cannot be decided yet")]
    Unsupported(&'static str),
    /// Today's redaction would change what a promotion copies.
    #[error("memory {0} holds what today's redaction would change")]
    NotClean(FactId),
}

/// A text without its layout and case: what two copies of one memory share (ADR-0022 §5).
///
/// Runs of whitespace become one space and the case is lowered. The nightly job's retirement
/// rule and its group rule both read "the same text" through it.
///
/// ```
/// use me_types::types::nightly::folded;
///
/// assert_eq!(folded("Use  Ninja\n"), folded("use ninja"));
/// assert_ne!(folded("use ninja"), folded("use make"));
/// ```
#[must_use]
pub fn folded(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::Outcome;

    #[test]
    fn a_unit_record_keeps_its_serialized_shape() {
        let at = |text: &str| Timestamp::parse_rfc3339(text).unwrap();
        let reported = |delta, ground: &str, before| ReportedDelta {
            delta,
            ground: ground.into(),
            before,
        };
        let record = UnitRecord {
            run: "2026-01-02T03:00:00Z".into(),
            home: 3,
            backend: "dbscan-v1".into(),
            started_at: at("2026-01-02T03:00:01Z"),
            ended_at: at("2026-01-02T03:00:02Z"),
            failed: None,
            read: vec![7, 8],
            more: true,
            segments: vec![4],
            no_summary: vec![(4, NoSummary::WentOn)],
            applied: vec![
                reported(
                    CycleDelta::AdjustScore {
                        fact_id: 7,
                        adjustment: 1,
                    },
                    "recorded outcomes",
                    Some(0.5),
                ),
                reported(
                    CycleDelta::TagOutcome {
                        fact_id: 8,
                        outcome: Outcome::Positive,
                    },
                    "recorded outcomes",
                    None,
                ),
            ],
            held: vec![reported(
                CycleDelta::Supersede {
                    old_id: 8,
                    new_id: 7,
                },
                "identical text",
                None,
            )],
            refused: Vec::new(),
            observed: vec![Observation {
                facts: vec![7, 8],
                similarity: Some(0.5),
                ground: "similar, not identical".into(),
            }],
            observed_total: 1,
            pairs_complete: true,
        };
        let stored = json!({
            "run": "2026-01-02T03:00:00Z",
            "home": 3,
            "backend": "dbscan-v1",
            "started_at": "2026-01-02T03:00:01Z",
            "ended_at": "2026-01-02T03:00:02Z",
            "failed": null,
            "read": [7, 8],
            "more": true,
            "segments": [4],
            "no_summary": [[4, "went_on"]],
            "applied": [
                {
                    "delta": { "AdjustScore": { "fact_id": 7, "adjustment": 1 } },
                    "ground": "recorded outcomes",
                    "before": 0.5
                },
                {
                    "delta": { "TagOutcome": { "fact_id": 8, "outcome": "Positive" } },
                    "ground": "recorded outcomes",
                    "before": null
                }
            ],
            "held": [{
                "delta": { "Supersede": { "old_id": 8, "new_id": 7 } },
                "ground": "identical text",
                "before": null
            }],
            "refused": [],
            "observed": [{
                "facts": [7, 8],
                "similarity": 0.5,
                "ground": "similar, not identical"
            }],
            "observed_total": 1,
            "pairs_complete": true
        });
        assert_eq!(serde_json::to_value(&record).unwrap(), stored);
        assert_eq!(
            serde_json::from_value::<UnitRecord>(stored).unwrap(),
            record
        );
    }
}
