//! The nightly derived job's vocabulary (#1289): what an ended segment asks of the night.

use serde::{Deserialize, Serialize};

/// What one lifecycle segment asks of the nightly job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentWork {
    /// The segment's row ID.
    pub segment: i64,
    /// The scopes of its events and the current scopes of the active memories made from them,
    /// sorted, each once.
    pub homes: Vec<i64>,
    /// Whether one of those memories still waits in the embedding queue for its vector.
    pub waiting: bool,
    /// How the segment ended without a summary; `None` when it has one or calls for none.
    pub no_summary: Option<NoSummary>,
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
