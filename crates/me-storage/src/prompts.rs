//! The prompts kept for `recall` (#1339): their vectors, made by the embedding drain once no
//! memory is due. The rows themselves commit with their events, through
//! [`Lifecycle`](crate::Lifecycle).

use async_trait::async_trait;
use me_types::error::Result;
use me_types::types::{
    AddedPrompts, EmbeddingFailure, NewPrompt, NextPrompt, PromptHit, PromptQueueStatus,
    PromptSearch, StoredPrompt, Timestamp,
};

/// The prompts' vectors.
///
/// `identity` is everywhere the digest of the embedding identity the caller runs with
/// ([`EmbeddingFingerprint::digest`](me_types::types::EmbeddingFingerprint::digest)): a row is
/// stamped with it, so the store needs no recorded identity to tell whose vector it holds.
///
/// # Errors
/// Every method returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
/// backend failure; a write on a read-only backend returns
/// [`MemoryError::ReadOnly`](me_types::error::MemoryError::ReadOnly).
#[async_trait]
pub trait PromptStore: Send + Sync {
    /// The prompt to embed next under `identity`: the smallest `(next_attempt_at, event_id)`
    /// among the prompts this identity has neither embedded nor refused. A vector or a refusal
    /// of another identity counts for nothing, so a change of model takes every prompt again.
    async fn next_prompt(&self, now: Timestamp, identity: &str) -> Result<NextPrompt>;

    /// Write the vector `identity` made for prompt `event_id`, over any other. A prompt erased
    /// meanwhile writes nothing.
    ///
    /// # Errors
    ///
    /// [`EmbeddingDimension`](me_types::error::MemoryError::EmbeddingDimension) for a vector not
    /// `expected_dim` wide; nothing is written on any error.
    async fn complete_prompt(
        &self,
        event_id: i64,
        embedding: &[f32],
        identity: &str,
        expected_dim: usize,
    ) -> Result<()>;

    /// Record a failed attempt of `identity` on prompt `event_id`: `Retry` reschedules it,
    /// `Fail` refuses it under this identity, `Hold` changes nothing. `error` is kept on the
    /// row.
    async fn record_prompt_failure(
        &self,
        event_id: i64,
        error: &str,
        failure: EmbeddingFailure,
        identity: &str,
        now: Timestamp,
    ) -> Result<()>;

    /// The prompts kept, those with no vector yet and those the embedder refused.
    async fn prompt_queue_status(&self) -> Result<PromptQueueStatus>;

    /// The prompts of `search.homes` nearest to the query, at most `limit`, best first (#1351).
    ///
    /// Never a prompt whose text a tombstone blocks, nor one of a session that has an open
    /// segment on `search.machine`. A text comes once, at its newest date. Only the vectors
    /// that the query's own embedding identity made are compared with it.
    async fn search_prompts(&self, search: &PromptSearch, limit: usize) -> Result<Vec<PromptHit>>;

    /// The prompt `event_id`, when [`search_prompts`](Self::search_prompts) over `homes` from
    /// `machine` could return it.
    async fn get_prompt(
        &self,
        event_id: i64,
        homes: &[i64],
        machine: &str,
    ) -> Result<Option<PromptHit>>;

    /// The stored events after row `after` that may be a main agent's prompt and have no row
    /// among the kept prompts, in row order, at most `limit` (#1352): a main agent's prompt
    /// event, and an interaction event whose payload is no JSON.
    async fn stored_prompts(&self, after: i64, limit: usize) -> Result<Vec<StoredPrompt>>;

    /// Keep `prompts`, of distinct events, due for their vectors at `now`, in one transaction
    /// (#1352). A prompt whose text, or whose earlier text, a forget or an erasure blocks is
    /// left out and counted, and an event that already has its row adds nothing. A `dry_run`
    /// decides the same and writes nothing.
    async fn add_prompts(
        &self,
        prompts: &[NewPrompt],
        now: Timestamp,
        dry_run: bool,
    ) -> Result<AddedPrompts>;

    /// The blocks that name no memory (#1352): how many there are, and how many of them match
    /// neither a kept prompt nor one of `texts`. A forget or an erasure of a prompt leaves such
    /// a block, and so does a forgotten memory once it is erased. One that matches nothing may
    /// be a prompt's block made under older redaction rules, which then no longer hides it.
    async fn unmatched_prompt_blocks(&self, texts: &[String]) -> Result<(usize, usize)>;
}
