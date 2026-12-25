//! The HTTP embedding provider the server embeds `remember` content and `recall` queries with,
//! and the bounded query embed a read falls back from (ADR-0020 §10).

use std::sync::Arc;
use std::time::{Duration, Instant};

use memory_engine::error::{EmbedderError, MemoryError};
pub use memory_engine_embed::HttpEmbeddingProvider;

/// ADR-0020 §10: past this, `recall` answers from full-text search, flagged. The context build
/// has its own, longer limit.
pub const RECALL_EMBED_LIMIT: Duration = Duration::from_millis(500);

/// How often the server's embedder connections are warmed (#1180), so a recall rarely pays for
/// DNS, TCP and TLS: inside a proxy's idle limit (nginx's default is 75 s) for one `HEAD` per URL.
pub const WARM_INTERVAL: Duration = Duration::from_secs(5);

/// Why a read fell back to full-text search; [`as_str`](Self::as_str) is ADR-0020 §10's cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Degraded {
    /// The query embed failed: no connection, no answer (a reset, a broken body), an error
    /// answer, or anything else.
    EmbedderDown,
    /// No answer by the call's deadline.
    EmbedderSlow,
    /// The embedder answered 401 or 403.
    EmbedderKeyRejected,
}

impl Degraded {
    /// ADR-0020 §10's cause, as a read's answer carries it.
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine_mcp::embedding::Degraded;
    ///
    /// assert_eq!(Degraded::EmbedderSlow.as_str(), "embedder slow");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EmbedderDown => "embedder down",
            Self::EmbedderSlow => "embedder slow",
            Self::EmbedderKeyRejected => "embedder key rejected",
        }
    }
}

/// What one query embed call gave, and how.
#[derive(Debug)]
pub struct Embedded {
    /// The vector, or why the read falls back to full-text search.
    pub vector: Result<Vec<f32>, Degraded>,
    /// Whether a request was sent, or the slot was taken.
    pub source: Source,
}

/// How a query embed call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A request was sent.
    Sent,
    /// Another query embed was outstanding: nothing was sent.
    Busy,
    /// The caller reused a vector it kept for the same text and space: nothing was sent.
    Cached,
}

impl Source {
    /// The recall log's word for it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Busy => "busy",
            Self::Cached => "cached",
        }
    }
}

type EmbedFn = dyn Fn(&str, Instant) -> Result<Vec<f32>, MemoryError> + Send + Sync;

/// The server's interactive query embeds (`recall`, the session-start read): one call outstanding
/// at a time, held until its HTTP call returns.
///
/// One, because ADR-0020 §6 measured the embedder serving one input at a time (three in flight
/// drained no faster and tripled a query's p95), and #1228 measured a query embed at about
/// 350 ms: a second call queued behind the first cannot answer within 500 ms. The bound is on the
/// client's calls: an embedder may still finish a request the client cut at its deadline, and
/// the next call then meets its own deadline.
pub struct QueryEmbedder {
    provider: Arc<HttpEmbeddingProvider>,
    embed: Arc<EmbedFn>,
    slot: Arc<tokio::sync::Semaphore>,
}

impl QueryEmbedder {
    /// # Examples
    ///
    /// ```no_run
    /// use std::sync::Arc;
    /// use memory_engine_mcp::embedding::{HttpEmbeddingProvider, QueryEmbedder};
    ///
    /// let provider = Arc::new(HttpEmbeddingProvider::new(
    ///     "http://localhost:8080/v1/embeddings".to_string(),
    ///     "Qwen/Qwen3-Embedding-0.6B".to_string(),
    ///     "llama.cpp".to_string(),
    ///     None,
    ///     1024,
    ///     30,
    /// )?);
    /// let embedder = QueryEmbedder::new(provider);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn new(provider: Arc<HttpEmbeddingProvider>) -> Self {
        let embed = {
            let p = Arc::clone(&provider);
            move |text: &str, deadline| p.embed_query_until(text, deadline)
        };
        Self {
            provider,
            embed: Arc::new(embed),
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_embed(
        provider: Arc<HttpEmbeddingProvider>,
        embed: impl Fn(&str, Instant) -> Result<Vec<f32>, MemoryError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            provider,
            embed: Arc::new(embed),
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    /// The provider the query embeds go to.
    #[must_use]
    pub const fn provider(&self) -> &Arc<HttpEmbeddingProvider> {
        &self.provider
    }

    /// Embed `text`, holding the one slot until the HTTP call returns. A call that finds the
    /// slot taken answers [`Source::Busy`] at once, with no wait and no request.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::sync::Arc;
    /// use std::time::{Duration, Instant};
    /// use memory_engine_mcp::embedding::{
    ///     HttpEmbeddingProvider, QueryEmbedder, Source,
    /// };
    ///
    /// let provider = Arc::new(HttpEmbeddingProvider::new(
    ///     "http://localhost:8080/v1/embeddings".to_string(),
    ///     "Qwen/Qwen3-Embedding-0.6B".to_string(),
    ///     "llama.cpp".to_string(),
    ///     None,
    ///     1024,
    ///     30,
    /// )?);
    /// let embedder = QueryEmbedder::new(provider);
    /// let runtime = tokio::runtime::Runtime::new()?;
    /// let embedded = runtime.block_on(embedder.embed(
    ///     "the lock file".to_owned(),
    ///     Instant::now() + Duration::from_millis(500),
    /// ));
    /// assert_eq!(embedded.source, Source::Sent);
    /// match embedded.vector {
    ///     Ok(vector) => assert_eq!(vector.len(), 1024),
    ///     Err(cause) => println!("full-text only: {}", cause.as_str()),
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub async fn embed(&self, text: String, deadline: Instant) -> Embedded {
        let Ok(permit) = self.slot.clone().try_acquire_owned() else {
            tracing::warn!("another query embed is outstanding; answering from full-text search");
            return Embedded {
                vector: Err(Degraded::EmbedderSlow),
                source: Source::Busy,
            };
        };
        let embed = Arc::clone(&self.embed);
        // Dropping the blocking client's internal runtime on an executor thread panics.
        let call = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            embed(&text, deadline)
        });
        let (cause, error) = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(Ok(vector))) => {
                return Embedded {
                    vector: Ok(vector),
                    source: Source::Sent,
                };
            }
            Ok(Ok(Err(e @ MemoryError::Embedder(EmbedderError::KeyRejected(_))))) => {
                (Degraded::EmbedderKeyRejected, e.to_string())
            }
            Ok(Ok(Err(e))) => {
                if Instant::now() >= deadline {
                    // The provider's own attempts ended at the deadline: no answer in time.
                    (Degraded::EmbedderSlow, e.to_string())
                } else {
                    (Degraded::EmbedderDown, e.to_string())
                }
            }
            Ok(Err(e)) => (Degraded::EmbedderDown, e.to_string()),
            Err(_) => (Degraded::EmbedderSlow, format!("no answer by {deadline:?}")),
        };
        tracing::warn!(
            cause = cause.as_str(),
            %error,
            "the query embed failed; answering from full-text search"
        );
        Embedded {
            vector: Err(cause),
            source: Source::Sent,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// The provider, built off the executor: the blocking reqwest client inside it creates a
    /// runtime of its own, which must not be created nor dropped inside an async context.
    async fn provider() -> Arc<HttpEmbeddingProvider> {
        // The client's internal runtime is created and dropped on the blocking pool.
        tokio::task::spawn_blocking(|| {
            Arc::new(
                HttpEmbeddingProvider::new(
                    "http://127.0.0.1:9/v1/embeddings".into(),
                    "m".into(),
                    "llama.cpp".into(),
                    None,
                    4,
                    30,
                )
                .unwrap(),
            )
        })
        .await
        .unwrap()
    }

    /// A fake embed: it counts every call, then blocks on one message of the returned
    /// `Sender`'s channel (one per call) before answering `vec![0.0; 4]`.
    #[allow(clippy::type_complexity)]
    fn blocking_embed() -> (
        impl Fn(&str, Instant) -> Result<Vec<f32>, MemoryError> + Send + Sync + 'static,
        mpsc::Sender<()>,
        Arc<AtomicUsize>,
    ) {
        let (tx, rx) = mpsc::channel::<()>();
        let rx = Mutex::new(rx);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let embed = move |_: &str, _: Instant| {
            counter.fetch_add(1, Ordering::SeqCst);
            rx.lock().unwrap().recv().expect("the test ends the fake");
            Ok(vec![0.0; 4])
        };
        (embed, tx, calls)
    }

    /// A deadline no test reaches.
    fn far() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_embed_while_one_is_outstanding_is_busy_at_once() {
        let (embed, tx, calls) = blocking_embed();
        let embedder = Arc::new(QueryEmbedder::with_embed(provider().await, embed));
        let first = {
            let embedder = Arc::clone(&embedder);
            tokio::spawn(async move { embedder.embed("the lock file".to_owned(), far()).await })
        };
        // Wait until the first call has reached the fake: the fake counts it, then blocks.
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let start = Instant::now();
        let second = embedder
            .embed("the falcon".to_owned(), Instant::now())
            .await;
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(second.source, Source::Busy);
        assert_eq!(second.vector, Err(Degraded::EmbedderSlow));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tx.send(()).unwrap();
        let first = first.await.unwrap();
        assert_eq!(first.source, Source::Sent);
        assert_eq!(first.vector.unwrap(), vec![0.0; 4]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_slot_frees_only_when_the_client_call_returns() {
        let (embed, tx, calls) = blocking_embed();
        let embedder = Arc::new(QueryEmbedder::with_embed(provider().await, embed));
        let first = {
            let embedder = Arc::clone(&embedder);
            tokio::spawn(async move {
                embedder
                    .embed(
                        "the lock file".to_owned(),
                        Instant::now() + Duration::from_millis(20),
                    )
                    .await
            })
        };
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The client's deadline passes while the fake still blocks: the future has returned
        // EmbedderSlow, but the blocking call holds the slot, so a new call is still Busy.
        let returned = first.await.unwrap();
        assert_eq!(returned.vector, Err(Degraded::EmbedderSlow));
        let second = embedder
            .embed("the falcon".to_owned(), Instant::now())
            .await;
        assert_eq!(second.source, Source::Busy);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Release the fake and wait for its blocking call to give the slot back; the fake then
        // answers the next call at once.
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while embedder.slot.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the blocking call returns");
        tx.send(()).unwrap();
        let third = embedder.embed("the merlin".to_owned(), far()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(third.source, Source::Sent);
        assert_eq!(third.vector.unwrap(), vec![0.0; 4]);
    }
}
