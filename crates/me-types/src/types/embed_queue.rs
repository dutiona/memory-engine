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

/// What a search of the prompts reads (#1339): the Homes, the query's two forms, and whose own
/// prompts to leave out.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptSearch {
    /// The scope IDs of the Homes read; a prompt sits in exactly one.
    pub homes: Vec<i64>,
    /// The query as full-text terms, or none.
    pub terms: Option<String>,
    /// The query's vector with the digest of the identity that embedded it, or none: only the
    /// prompts' vectors of that same identity are compared with it.
    pub vector: Option<(Vec<f32>, String)>,
    /// The calling machine: the prompts of a session with an open segment on it are left out,
    /// which is as close as the server gets to "not the calling session's own".
    pub machine: String,
}

/// One prompt a search found, or that an ID names.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptHit {
    /// The prompt, by its event's row. Its ID in `recall` is this number, negated.
    pub event_id: i64,
    /// The scope it is filed under.
    pub scope_id: i64,
    /// The machine the session ran on.
    pub machine: String,
    /// The session's identifier.
    pub session_id: String,
    /// When it was sent.
    pub at: Timestamp,
    /// Its searchable text.
    pub content: String,
    /// Its 1-based rank in the full-text channel and its `bm25`, when that channel found it.
    pub text: Option<(usize, f64)>,
    /// Its 1-based rank in the vector channel and its cosine, when that channel found it.
    pub vector: Option<(usize, f32)>,
    /// Its fused score; 0 for a prompt read by ID.
    pub score: f64,
}

/// A stored event that may be a main agent's prompt and has no row among the kept prompts
/// (#1352): what `index-prompts` walks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPrompt {
    /// The event's row.
    pub event_id: i64,
    /// The scope the event is filed under; 1 is the root.
    pub scope_id: i64,
    /// The machine its payload names, when it names one.
    pub machine: Option<String>,
    /// The session the event belongs to, when it has one.
    pub session_id: Option<String>,
    /// The event's own time.
    pub at: Timestamp,
    /// Where the event came from: the live capture, an import, ...
    pub source: String,
    /// The prompt's text as stored, redacted when it was stored; `None` when the payload
    /// holds no text.
    pub text: Option<String>,
    /// Whether the payload is no JSON: such an event cannot be told from a prompt.
    pub malformed: bool,
}

/// A prompt to keep for an event already stored (#1352).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPrompt {
    /// The event's row.
    pub event_id: i64,
    /// The scope it is filed under.
    pub scope_id: i64,
    /// The machine the session ran on.
    pub machine: String,
    /// The session's identifier.
    pub session_id: String,
    /// When it was sent.
    pub at: Timestamp,
    /// Its searchable text.
    pub text: String,
    /// The searchable text the event gave when it was stored, when today's redaction changes
    /// it: a forget or an erasure made then blocks that text, and so blocks this prompt.
    pub earlier_text: Option<String>,
}

/// What became of a batch of [`NewPrompt`]s.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AddedPrompts {
    /// Kept, or in a dry run those that would be.
    pub added: usize,
    /// Left out because a forget or an erasure blocks their text.
    pub blocked: usize,
    /// The bytes of the texts kept.
    pub bytes: usize,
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
