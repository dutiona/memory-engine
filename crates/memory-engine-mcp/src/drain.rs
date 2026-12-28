//! The embedding drain (#1021): it gives each fact `remember` stored its vector, one input
//! at a time.
//!
//! One embed call in flight is the drain's whole rate rule (ADR-0020 §6): the embedder is
//! shared with recall's query embeds and with knowledge-base, and more in flight drained no
//! faster while slowing every query. The queue's rules (what an answer does to an item, the
//! per-item backoff) are the engine's; this loop only paces itself by their outcome.

use std::sync::Arc;
use std::time::Duration;

use memory_engine::error::EmbedderError;
use memory_engine::traits::EmbeddingProvider;
use memory_engine::{
    Backoff, MemoryEngine, NextEmbedding, NextPrompt, PendingEmbedding, PendingPrompt, Settled,
};
use tokio::sync::RwLock;

/// What the drain embeds: a memory, or a prompt once no memory is due.
enum Item {
    Memory(PendingEmbedding),
    Prompt(PendingPrompt),
}

/// Drain `engine`'s embedding queue with `provider`, until the task is aborted.
///
/// Each settle holds `fence` for reading, so a stop that takes it for writing waits for a
/// settle in progress and lets none start. After an outcome that embedded nothing, the drain
/// sleeps by its streak of such outcomes on `backoff`; a wake never shortens that sleep.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
/// use memory_engine::{Backoff, MemoryEngine};
/// use memory_engine_mcp::embedding::HttpEmbeddingProvider;
///
/// let provider = HttpEmbeddingProvider::new(
///     "http://localhost:8080/v1/embeddings".to_string(),
///     "Qwen/Qwen3-Embedding-0.6B".to_string(),
///     "llama.cpp".to_string(),
///     None,
///     1024,
///     30,
/// )?;
/// let runtime = tokio::runtime::Runtime::new()?;
/// runtime.block_on(async {
///     let engine = Arc::new(MemoryEngine::builder(1024).build()?);
///     let fence = Arc::new(tokio::sync::RwLock::new(()));
///     let drain = tokio::spawn(memory_engine_mcp::drain::run(
///         engine,
///         Arc::new(provider),
///         fence,
///         Backoff::DEFAULT,
///     ));
///     drain.abort();
///     Ok::<(), memory_engine::MemoryError>(())
/// })?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub async fn run(
    engine: Arc<MemoryEngine>,
    provider: Arc<dyn EmbeddingProvider>,
    fence: Arc<RwLock<()>>,
    backoff: Backoff,
) {
    let fingerprint = provider.fingerprint();
    // Consecutive outcomes that embedded nothing.
    let mut streak = 0_u32;
    loop {
        let item = match engine.next_embedding().await {
            Ok(NextEmbedding::Due(item)) => Item::Memory(item),
            // No memory is due: a prompt may go (#1339). A new memory never waits behind them.
            Ok(memories) => match engine.next_prompt_embedding(&fingerprint).await {
                Ok(NextPrompt::Due(item)) => Item::Prompt(item),
                Ok(prompts) => {
                    let earliest = match (memories, prompts) {
                        (NextEmbedding::NotBefore(a), NextPrompt::NotBefore(b)) => Some(a.min(b)),
                        (NextEmbedding::NotBefore(at), _) | (_, NextPrompt::NotBefore(at)) => {
                            Some(at)
                        }
                        _ => None,
                    };
                    let Some(at) = earliest else {
                        engine.embed_work_arrived().await;
                        continue;
                    };
                    let wait =
                        std::time::Duration::try_from(at - memory_engine::types::Timestamp::now())
                            .unwrap_or_default();
                    tokio::select! {
                        () = engine.embed_work_arrived() => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                    continue;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the prompts cannot be read");
                    tokio::time::sleep(backoff.cap).await;
                    continue;
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "the embedding queue cannot be read");
                tokio::time::sleep(backoff.cap).await;
                continue;
            }
        };
        let embedder = Arc::clone(&provider);
        let content = match &item {
            Item::Memory(item) => item.content.clone(),
            Item::Prompt(item) => item.content.clone(),
        };
        // Dropping the blocking client's internal runtime on an executor thread panics. A
        // call that panicked got no answer, so it keeps a pause.
        let result = tokio::task::spawn_blocking(move || embedder.embed(&content))
            .await
            .unwrap_or_else(|e| {
                Err(EmbedderError::NoAnswer(format!("the embed call failed: {e}")).into())
            });
        let settled = {
            let _fence = fence.read().await;
            match &item {
                Item::Memory(item) => {
                    engine
                        .settle_embedding(item, result, &fingerprint, backoff)
                        .await
                }
                Item::Prompt(item) => {
                    engine
                        .settle_prompt_embedding(item, result, &fingerprint, backoff)
                        .await
                }
            }
        };
        let pause = match settled {
            Ok(Settled::Embedded | Settled::Rejected) => {
                streak = 0;
                Duration::ZERO
            }
            // The item stays due: only the sleep keeps the drain from probing at once.
            Ok(Settled::Unreachable | Settled::KeyRejected) => {
                streak = streak.saturating_add(1);
                backoff.delay(streak)
            }
            // Only this item backs off, so the others go on at once; an embedder failing
            // every item is still probed at most once per delay.
            Ok(Settled::Retrying) => {
                streak = streak.saturating_add(1);
                backoff.delay(streak - 1)
            }
            Err(e) => {
                let (fact_id, prompt) = match &item {
                    Item::Memory(item) => (Some(item.fact_id), None),
                    Item::Prompt(item) => (None, Some(item.event_id)),
                };
                tracing::warn!(fact_id, prompt, error = %e, "an embedding could not be settled");
                backoff.cap
            }
        };
        tokio::time::sleep(pause).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use memory_engine::types::{AddFactRequest, FactType};
    use memory_engine::{EmbeddingFingerprint, Result};

    use super::*;

    /// A provider that counts the embed calls running at once.
    #[derive(Default)]
    struct Counting {
        running: AtomicUsize,
        most: AtomicUsize,
    }

    impl EmbeddingProvider for Counting {
        fn embed(&self, _text: &str) -> Result<Vec<f32>> {
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(running, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok(vec![1.0, 0.0, 0.0, 0.0])
        }
        fn fingerprint(&self) -> EmbeddingFingerprint {
            EmbeddingFingerprint::new("counting", "test", 4)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn never_two_inputs_in_flight() {
        let engine = Arc::new(MemoryEngine::builder(4).build().unwrap());
        let provider = Arc::new(Counting::default());
        let drain = tokio::spawn(run(
            Arc::clone(&engine),
            Arc::clone(&provider) as Arc<dyn EmbeddingProvider>,
            Arc::new(RwLock::new(())),
            Backoff::DEFAULT,
        ));
        for i in 0..8 {
            let request = AddFactRequest {
                content: format!("fact {i}"),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: None,
            };
            engine.add_fact_deferred(&request).await.unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.next_embedding().await.unwrap() != NextEmbedding::Idle {
            assert!(Instant::now() < deadline, "the queue did not drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drain.abort();
        assert_eq!(provider.most.load(Ordering::SeqCst), 1);
    }

    /// A provider that records what it embeds, in order.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Vec<String>>);

    impl EmbeddingProvider for Recording {
        fn embed(&self, text: &str) -> Result<Vec<f32>> {
            self.0.lock().unwrap().push(text.to_owned());
            Ok(vec![1.0, 0.0, 0.0, 0.0])
        }
        fn fingerprint(&self) -> EmbeddingFingerprint {
            EmbeddingFingerprint::new("recording", "test", 4)
        }
    }

    /// #1339, decision 11: a prompt is embedded only once no memory is due, whichever came first.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_memory_is_embedded_before_any_prompt() {
        use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
        let engine = Arc::new(MemoryEngine::builder(4).build().unwrap());
        let now = memory_engine::types::Timestamp::now();
        for (id, text) in [
            ("e1", "why does the heron wade in the shallows"),
            ("e2", "where does the kestrel build its nest"),
        ] {
            let delivery = Delivery {
                machine: "laptop".into(),
                event_id: id.into(),
                time: now,
                seq: 1,
                harness: "claude-code".into(),
                client_version: "1.0.0".into(),
                body_sha256: [0; 32],
                body_size: 42,
                received_at: now,
                home: "user:alice/project:demo".into(),
                provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
            };
            let record = NeutralRecord {
                session_id: "s".into(),
                actor: Actor::Main,
                cwd: None,
                harness_version: None,
                content: Content::Prompt {
                    text: Some(text.into()),
                },
            };
            engine
                .record_lifecycle_event(&delivery, Ok(record), &[])
                .await
                .unwrap();
        }
        // The memories arrive after the prompts and still go first.
        for content in ["a first memory", "a second memory"] {
            let request = AddFactRequest {
                content: content.into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: None,
            };
            engine.add_fact_deferred(&request).await.unwrap();
        }
        let status = engine.prompt_queue_status().await.unwrap();
        assert_eq!((status.kept, status.waiting), (2, 2));
        assert_eq!(engine.embed_queue_status().await.unwrap().waiting, 2);

        let provider = Arc::new(Recording::default());
        let fingerprint = provider.fingerprint();
        let drain = tokio::spawn(run(
            Arc::clone(&engine),
            Arc::clone(&provider) as Arc<dyn EmbeddingProvider>,
            Arc::new(RwLock::new(())),
            Backoff::DEFAULT,
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.next_prompt_embedding(&fingerprint).await.unwrap() != NextPrompt::Idle {
            assert!(Instant::now() < deadline, "the prompts were not embedded");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drain.abort();
        assert_eq!(
            *provider.0.lock().unwrap(),
            [
                "a first memory",
                "a second memory",
                "why does the heron wade in the shallows",
                "where does the kestrel build its nest",
            ]
        );
        assert_eq!(engine.prompt_queue_status().await.unwrap().waiting, 0);
    }
}
