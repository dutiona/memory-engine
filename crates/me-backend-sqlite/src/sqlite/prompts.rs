//! `impl PromptStore for SqliteBackend` (#1339), over [`store::prompts`](crate::store::prompts).

use async_trait::async_trait;
use me_storage::prompts::PromptStore;
use me_types::error::Result;
use me_types::types::{
    AddedPrompts, EmbeddingFailure, NewPrompt, NextPrompt, PromptHit, PromptQueueStatus,
    PromptSearch, StoredPrompt, Timestamp,
};

use super::SqliteBackend;
use crate::store::prompts;

#[async_trait]
impl PromptStore for SqliteBackend {
    // READ
    async fn next_prompt(&self, now: Timestamp, identity: &str) -> Result<NextPrompt> {
        let identity = identity.to_owned();
        self.block_read(move |c| prompts::next(c, now, &identity))
            .await
    }

    // WRITE
    async fn complete_prompt(
        &self,
        event_id: i64,
        embedding: &[f32],
        identity: &str,
        expected_dim: usize,
    ) -> Result<()> {
        let embedding = embedding.to_vec();
        let identity = identity.to_owned();
        self.block_write(move |c| {
            prompts::complete(c, event_id, &embedding, &identity, expected_dim).map(|_| ())
        })
        .await
    }

    // WRITE
    async fn record_prompt_failure(
        &self,
        event_id: i64,
        error: &str,
        failure: EmbeddingFailure,
        identity: &str,
        now: Timestamp,
    ) -> Result<()> {
        let error = error.to_owned();
        let identity = identity.to_owned();
        self.block_write(move |c| {
            prompts::record_failure(c, event_id, &error, failure, &identity, now)
        })
        .await
    }

    // READ
    async fn prompt_queue_status(&self) -> Result<PromptQueueStatus> {
        self.block_read(prompts::status).await
    }

    // READ
    async fn search_prompts(&self, search: &PromptSearch, limit: usize) -> Result<Vec<PromptHit>> {
        let search = search.clone();
        self.block_read(move |c| prompts::search(c, &search, limit))
            .await
    }

    // READ
    async fn get_prompt(
        &self,
        event_id: i64,
        homes: &[i64],
        machine: &str,
    ) -> Result<Option<PromptHit>> {
        let homes = homes.to_vec();
        let machine = machine.to_owned();
        self.block_read(move |c| prompts::get(c, event_id, &homes, &machine))
            .await
    }

    // READ
    async fn stored_prompts(&self, after: i64, limit: usize) -> Result<Vec<StoredPrompt>> {
        self.block_read(move |c| prompts::stored(c, after, limit))
            .await
    }

    // WRITE
    async fn add_prompts(
        &self,
        new: &[NewPrompt],
        now: Timestamp,
        dry_run: bool,
    ) -> Result<AddedPrompts> {
        let new = new.to_vec();
        self.block_write(move |c| prompts::add(c, &new, now, dry_run))
            .await
    }

    // READ
    async fn unmatched_prompt_blocks(&self, texts: &[String]) -> Result<(usize, usize)> {
        let texts = texts.to_vec();
        self.block_read(move |c| prompts::unmatched_blocks(c, &texts))
            .await
    }
}
