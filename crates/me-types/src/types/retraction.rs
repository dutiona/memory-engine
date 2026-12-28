//! The forget retraction (#1023, ADR-0020 §8): what a forget and an unforget answer, and the
//! tombstone a forget leaves.

use crate::types::Timestamp;
use serde::{Deserialize, Serialize};

/// What `forget` did to the fact it named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgetOutcome {
    /// The fact, and every active identical copy in the same Homes, is retracted now.
    Forgotten,
    /// A forget already retracted it; nothing changed.
    AlreadyForgotten,
    /// No such fact in the Homes the caller may act on: a missing id and a fact elsewhere
    /// answer the same.
    NotFound,
}

/// What `unforget` did to the fact it named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnforgetOutcome {
    /// The forget that named the fact is reversed: each fact it retracted, with whether
    /// recall shows that fact again (it was neither expired nor invalid before the forget).
    Restored { facts: Vec<(i64, bool)> },
    /// The fact exists and no forget names it.
    NotForgotten,
    /// No fact has this id.
    NotFound,
}

/// The block a forget leaves on one fact's content.
///
/// It keeps the content's hash, never the text, so it outlives an erasure of its fact. The
/// reason and the prior timestamps are cleared when the fact is erased.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    /// The forgotten fact; `None` once it was erased.
    pub fact_id: Option<i64>,
    /// The hash of the forgotten content, as the fact store computes it.
    pub content_hash: String,
    /// Why it was forgotten, capped by the caller; `None` once the fact was erased.
    pub reason: Option<String>,
    /// When it was forgotten.
    pub forgotten_at: Timestamp,
    /// The call record of the forget; `None` once that event was erased.
    pub record_event_id: Option<i64>,
    /// The fact's `t_expired` before the forget, which an unforget writes back.
    pub prior_t_expired: Option<Timestamp>,
    /// The fact's `t_invalid` before the forget, which an unforget writes back.
    pub prior_t_invalid: Option<Timestamp>,
    /// The forgotten prompt, by its event's row (#1339); `None` for a memory's tombstone, and
    /// once the prompt was erased. Absent from a snapshot when `None`, so older snapshots and
    /// older readers keep their shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_event_id: Option<i64>,
}

/// What an erasure deletes: facts by id, everything a machine wrote, or one prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EraseTarget {
    /// One fact, by id.
    Fact(i64),
    /// Several facts, by id, taken in one erasure: one transaction, one purge. An id may repeat.
    Facts(Vec<i64>),
    /// Several imported memories, by id, as [`Facts`](Self::Facts), and with each the receipt its
    /// import left, so the same upload can create it again. The event that recorded the import
    /// goes too, unless a fact that is kept names it. A fact with no such receipt, or whose text
    /// a forget blocks, refuses the whole erasure.
    FactsWithReceipts(Vec<i64>),
    /// A machine, by name: the facts and events it wrote and what sits in its bucket.
    Machine(String),
    /// One prompt, by its event's row (#1339): its row, index entry and vector go and its text
    /// stays blocked for good. The event keeps the text; only [`Machine`](Self::Machine) removes
    /// it from the log.
    Prompt(i64),
}

/// What an erasure did.
///
/// A sibling that erases a new table adds a kind to `deleted`, never a field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraseReport {
    /// What was asked.
    pub target: EraseTarget,
    /// Rows deleted per kind (`activities`, `checkpoints`, `edges`, `events`, `facts`,
    /// `quarantined`, `receipts`, `segments`, `summaries`), every kind present, zero
    /// included. `quarantined`, `receipts` and `segments` are the lifecycle route's rows of a
    /// machine, and zero for a fact but the `receipts` of
    /// [`EraseTarget::FactsWithReceipts`].
    pub deleted: std::collections::BTreeMap<String, usize>,
    /// The facts deleted, in id order.
    pub erased_facts: Vec<i64>,
    /// Expired facts left behind whose successor was deleted (the target of a
    /// `supersedes` or `contradicts` edge from an erased fact): they stay expired.
    pub orphaned: Vec<i64>,
    /// Facts left behind with the same content as an erased one.
    pub copies: Vec<i64>,
    /// Whether the post-commit purge (`VACUUM`, WAL truncation) removed the deleted rows'
    /// old copies from the store's files.
    pub purged: bool,
    /// Why the purge did not complete, when it did not.
    pub purge_error: Option<String>,
}
