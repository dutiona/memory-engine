//! The deferred-embedding queue's vocabulary (#1021): what the drain takes, how a failed
//! attempt changes the queue, and what `status` reports.

use crate::types::Timestamp;

/// A fact waiting for its vector, as the drain takes it from the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEmbedding {
    /// The fact to embed.
    pub fact_id: i64,
    /// Its content, the embedder's input.
    pub content: String,
    /// How many attempts already ended in a retry or a failure.
    pub attempts: u32,
}

/// What the queue holds next for the drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextEmbedding {
    /// This item is due now.
    Due(PendingEmbedding),
    /// Items wait, and the earliest is due at this time.
    NotBefore(Timestamp),
    /// No item waits (failed items never come back on their own).
    Idle,
}

/// A prompt waiting for its vector (#1339), as the drain takes it once no memory is due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPrompt {
    /// The prompt, by its event's row.
    pub event_id: i64,
    /// Its searchable text, the embedder's input.
    pub content: String,
    /// How many attempts already ended in a retry.
    pub attempts: u32,
}

/// What the prompts hold next for the drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextPrompt {
    /// This prompt is due now.
    Due(PendingPrompt),
    /// Prompts wait, and the earliest is due at this time.
    NotBefore(Timestamp),
    /// No prompt waits under this identity.
    Idle,
}

/// The prompts' vectors as `status` reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct PromptQueueStatus {
    /// Prompts kept.
    pub kept: u64,
    /// Prompts with no vector yet.
    pub waiting: u64,
    /// Prompts the embedder refused.
    pub failed: u64,
}

/// How a failed embedding attempt changes the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingFailure {
    /// Back off only this item: it is due again at `at`.
    Retry {
        /// When the item is due again.
        at: Timestamp,
        /// Whether the embedder answered, which proves the key works and clears a pause.
        answered: bool,
    },
    /// This input will never embed as sent: the item stops being taken.
    Fail,
    /// No item was at fault: no queue row changes. `paused` marks the whole queue paused
    /// (a rejected key) until the next answered request.
    Hold {
        /// Whether the attempt pauses the queue.
        paused: bool,
    },
}

/// The deferred-embedding queue as `status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedQueueStatus {
    /// Items waiting for their vector (failed ones excluded).
    pub waiting: u64,
    /// When the oldest waiting item was queued.
    pub oldest_enqueued_at: Option<Timestamp>,
    /// Items whose input the embedder refused.
    pub failed: u64,
    /// When a rejected key first paused the queue; `None` when not paused.
    pub paused_since: Option<Timestamp>,
    /// The latest rejected-key error while paused.
    pub pause_error: Option<String>,
    /// When an embed last succeeded.
    pub last_success_at: Option<Timestamp>,
    /// When an embed last failed.
    pub last_error_at: Option<Timestamp>,
    /// The last embed failure's error.
    pub last_error: Option<String>,
}
