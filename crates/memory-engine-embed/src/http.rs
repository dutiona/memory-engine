use std::io::Read;
use std::time::Instant;

use memory_engine::error::{EmbedderError, MemoryError};
use memory_engine::traits::EmbeddingProvider;
use memory_engine::{EmbeddingFingerprint, ServedArtifact};

use crate::chunk;
use crate::failover::Failover;

/// Maximum embedding-response body the provider will buffer, in bytes (32 MiB).
///
/// `reqwest`'s `.json()` / `.text()` buffer the entire body with no length
/// limit, so a compromised, misconfigured, or adversarial endpoint (e.g. a URL
/// accidentally pointed at a large page, or a server trickling gigabytes under
/// the request timeout) could exhaust host memory (CWE-400 / CWE-770). A real
/// embedding response is at most a few MiB even for large batches of 4096-dim
/// vectors, so 32 MiB is a generous ceiling. The cap is enforced on the bytes
/// *actually read* via a bounded reader, not on the (absent or spoofable)
/// `Content-Length` header.
const MAX_BODY: u64 = 32 * 1024 * 1024;

/// The three response shapes an OpenAI-compatible embedding endpoint may return,
/// discriminated by their top-level key.
///
/// `#[serde(untagged)]` tries the variants in declaration order and picks the
/// first whose required field is present; the keys are disjoint, so a well-formed
/// response matches exactly one. Declaration order preserves the historical
/// dispatch precedence (`data` > `embeddings` > `embedding`) for the degenerate
/// case where a server returns more than one key.
///
/// The leaf payloads are kept as [`serde_json::Value`] rather than `Vec<f32>` /
/// `Vec<OpenAiItem>` on purpose: the per-element validation (missing/duplicate
/// `index`, gaps, unparseable `embedding`) lives in
/// [`HttpEmbeddingProvider::parse_openai_batch`] /
/// [`HttpEmbeddingProvider::parse_ollama_batch`], which emit precise per-index
/// diagnostics. Fully typing the leaves would make `untagged` fall through to the
/// next variant on a malformed element and surface a generic "did not match any
/// variant" error instead — a regression in error fidelity. This enum's job is to
/// centralise *format dispatch*, replacing the duplicated `.get("…")` chains.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum EmbeddingResponse {
    /// `OpenAI`: `{ "data": [{ "index": 0, "embedding": [...] }, ...] }`.
    OpenAi { data: Vec<serde_json::Value> },
    /// Ollama: `{ "embeddings": [[...], ...] }`.
    Ollama { embeddings: Vec<serde_json::Value> },
    /// Direct / legacy single: `{ "embedding": [...] }`.
    Direct { embedding: serde_json::Value },
}

/// A request that brought back no usable answer: the error to report and, when the server
/// answered a non-2xx, that status with its body parsed as JSON (`None` when it is not JSON).
struct SendError {
    error: MemoryError,
    refusal: Option<(reqwest::StatusCode, Option<serde_json::Value>)>,
}

impl SendError {
    /// The most tokens the server takes, when this is llama-server's over-length answer
    /// (dutiona/infra#77), recognised by its shape whatever the provider: a 400 whose
    /// `error.type` is `exceed_context_size_error`, with integers `n_prompt_tokens` and
    /// `n_ctx`. No other answer is read as a length signal.
    fn recorded_limit(&self) -> Option<usize> {
        let (status, Some(body)) = self.refusal.as_ref()? else {
            return None;
        };
        let error = body.get("error")?;
        if *status != reqwest::StatusCode::BAD_REQUEST
            || error.get("type")? != "exceed_context_size_error"
            || !error.get("n_prompt_tokens")?.is_u64()
        {
            return None;
        }
        usize::try_from(error.get("n_ctx")?.as_u64()?)
            .ok()?
            .checked_sub(1)
            .filter(|&limit| limit > 0)
    }

    /// What a server without llama-server's `/tokenize` answers there, or one whose body
    /// limit refuses to count this text (413).
    const fn no_tokenizer(&self) -> bool {
        matches!(&self.refusal, Some((status, _)) if matches!(status.as_u16(), 400 | 404 | 405 | 413 | 422))
    }
}

impl From<MemoryError> for SendError {
    fn from(error: MemoryError) -> Self {
        Self {
            error,
            refusal: None,
        }
    }
}

/// A conservative count of `text`'s tokens: a token covers at least one byte, and 2 for the
/// special tokens a BERT-style model adds.
const fn byte_bound(text: &str) -> usize {
    text.len() + 2
}

/// HTTP-based embedding provider calling an OpenAI-compatible `/v1/embeddings` endpoint.
///
/// Auto-detects response format: `OpenAI` (`data[].embedding`), Ollama (`embeddings[]`),
/// or direct (`embedding`). Supports both single and batch embedding calls.
///
/// Uses `reqwest::blocking::Client` because the engine's `EmbeddingProvider` trait is sync.
///
/// # Asymmetric embedding (TEI / Qwen)
///
/// Models like `Qwen3-Embedding` are **asymmetric**: queries take an instruction
/// prefix, documents do not. Every provider prefixes queries with ME's pinned instruction
/// ([`DEFAULT_QUERY_INSTRUCTION`](Self::DEFAULT_QUERY_INSTRUCTION), ADR 0015 §6) unless
/// told otherwise; the chainable builders adjust it:
///
/// - [`with_query_instruction`](Self::with_query_instruction): replaces the instruction
///   `embed_query*` prepends (`""` for a symmetric model: no prefix). The document `embed*`
///   path never carries one.
/// - [`with_mrl_dim`](Self::with_mrl_dim): Matryoshka truncation — every returned vector is
///   sliced to `mrl_dim` and L2-renormalized, so `expected_dim` stays the *native* model
///   dimension while the engine stores (and [`fingerprint`](EmbeddingProvider::fingerprint)
///   reports) the truncated `mrl_dim`.
///
/// # Failover
///
/// [`with_fallbacks`](Self::with_fallbacks) makes the endpoint an ordered list. Each
/// [`embed`](EmbeddingProvider::embed) or [`embed_batch`](EmbeddingProvider::embed_batch) call (and
/// so `embed_query*`) runs whole on one URL, its `/tokenize` counts, chunks and pooling included, and
/// a failure part-way restarts the whole call on the next URL: a vector never mixes URLs. A
/// success, or a 400, 413 or 422 (the input is at fault), ends the call and counts as an answer;
/// every other failure is the URL's: no connection, no answer, 401 or 403, any other non-2xx and
/// any 2xx with no usable vector. A failed URL is ordered after the others until its cooldown ends
/// (1 s doubling to 60 s, the embedding queue's schedule) and is retried by a real call; it leads
/// again when it answers. When every URL fails the error that asks the most of a retry is returned
/// unchanged: a rejected key, then an answer with no vector, then no answer, then no connection.
/// Only state changes are logged, naming a URL by its position and `host:port`. With two or more
/// URLs the client also gives up connecting (DNS, TCP and TLS) after 250 ms, so a black-holed
/// URL fails over inside the 500 ms of a `recall`. One URL has no state, no logs and no bound.
///
/// # Examples
///
/// ```no_run
/// use memory_engine_embed::HttpEmbeddingProvider;
///
/// // Symmetric: opt out of the default query instruction, so document == query semantics.
/// let provider = HttpEmbeddingProvider::new(
///     "http://localhost:11434/v1/embeddings".to_string(),
///     "nomic-embed-text".to_string(),
///     "ollama".to_string(),
///     None,
///     768,
///     30,
/// )
/// .expect("failed to build HTTP client")
/// .with_query_instruction("");
///
/// // Asymmetric Qwen via TEI: native 1024-dim, MRL-truncated to 256; queries carry the
/// // pinned instruction by default.
/// let qwen = HttpEmbeddingProvider::new(
///     "http://localhost:8080/v1/embeddings".to_string(),
///     "Qwen/Qwen3-Embedding-0.6B".to_string(),
///     "tei".to_string(),
///     None,
///     1024,
///     30,
/// )
/// .expect("failed to build HTTP client")
/// .with_mrl_dim(256)
/// .expect("mrl_dim must be within the native dimension");
/// ```
pub struct HttpEmbeddingProvider {
    client: reqwest::blocking::Client,
    /// The per-request timeout the client was built with, kept to rebuild it for a list.
    timeout: std::time::Duration,
    failover: Failover,
    model: String,
    provider: String,
    api_key: Option<String>,
    /// Native model dimension — the length validated against the raw HTTP response.
    /// When `mrl_dim` is set, the stored/reported dimension is `mrl_dim`, not this.
    expected_dim: usize,
    /// Query-only instruction prefix; empty = symmetric (no prefix).
    query_instruction: String,
    /// Matryoshka truncation target. `None` = no truncation (store the native vector).
    mrl_dim: Option<usize>,
    /// The declared served artifact (ADR 0015 §1), reported in the fingerprint.
    served: Option<ServedArtifact>,
    /// Dropping these stops the warm-up threads ([`with_warm_connections`](Self::with_warm_connections)).
    warm_stop: Vec<std::sync::mpsc::Sender<()>>,
}

impl HttpEmbeddingProvider {
    /// Build an HTTP embedding provider. In async code, build it and call it on a thread that may
    /// block: see [the crate's page](crate#in-async-code).
    ///
    /// `provider` is the operator-declared serving backend (e.g. `"ollama"`, `"tei"`,
    /// `"openai"`). It **cannot** be sniffed from the endpoint — Ollama and TEI both
    /// speak `/v1/embeddings` — so it is an explicit argument: it feeds
    /// [`EmbeddingProvider::fingerprint`] and must reflect the real backend.
    ///
    /// # Parameters
    ///
    /// - `endpoint`: Full URL of the `/v1/embeddings`-compatible endpoint.
    /// - `model`: Model identifier forwarded verbatim in the JSON `"model"` field.
    /// - `provider`: Operator-declared serving backend (see above); recorded in the
    ///   [`fingerprint`](EmbeddingProvider::fingerprint), not sent on the wire.
    /// - `api_key`: If `Some`, sent as a `Bearer` token in the `Authorization` header.
    /// - `expected_dim`: The **native** dimensionality every raw response vector must
    ///   have. It is validated on every [`embed`](EmbeddingProvider::embed) /
    ///   [`embed_batch`](EmbeddingProvider::embed_batch) call, which return
    ///   [`MemoryError::EmbeddingDimension`] on a mismatch. With
    ///   [`with_mrl_dim`](Self::with_mrl_dim) set, the *stored* dimension is the
    ///   truncated `mrl_dim`, but the raw response is still validated against this.
    /// - `timeout_secs`: Per-request timeout in seconds applied to the blocking HTTP
    ///   client. (Note: a body trickled under this timeout is still bounded by the
    ///   32 MiB response size cap.)
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::Internal`] if the underlying `reqwest` blocking client
    /// cannot be constructed (e.g., TLS init failure).
    pub fn new(
        endpoint: String,
        model: String,
        provider: String,
        api_key: Option<String>,
        expected_dim: usize,
        timeout_secs: u64,
    ) -> Result<Self, MemoryError> {
        let timeout = std::time::Duration::from_secs(timeout_secs);
        let client = reqwest::blocking::ClientBuilder::new()
            .timeout(timeout)
            .build()
            .map_err(|e| MemoryError::Internal(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            client,
            timeout,
            failover: Failover::single(endpoint),
            model,
            provider,
            api_key,
            expected_dim,
            query_instruction: Self::DEFAULT_QUERY_INSTRUCTION.to_owned(),
            mrl_dim: None,
            served: None,
            warm_stop: Vec::new(),
        })
    }

    /// The serving backend assumed when an operator declares none, by both binaries (#1064).
    ///
    /// It feeds the [`EmbeddingFingerprint`](memory_engine::EmbeddingFingerprint) a store
    /// records, so changing it changes the identity every store configured without a
    /// provider expects: keep it `"ollama"`, the historical hardcoded backend.
    pub const DEFAULT_PROVIDER: &'static str = "ollama";

    /// ME's pinned query instruction (ADR 0015 §6), the default of every provider.
    ///
    /// It is prepended to **queries only**; documents are embedded prefix-free, so document
    /// vectors stay comparable across stores. The Knowledge layer pins its own instruction.
    pub const DEFAULT_QUERY_INSTRUCTION: &'static str =
        "Instruct: Given a search query, retrieve relevant memory facts.\nQuery: ";

    /// Replace the query-only instruction prefix (default:
    /// [`DEFAULT_QUERY_INSTRUCTION`](Self::DEFAULT_QUERY_INSTRUCTION)).
    ///
    /// `embed_query` / `embed_query_batch` prepend it; the document `embed` /
    /// `embed_batch` path is unaffected. `""` means no prefix (a symmetric model). Chainable.
    #[must_use]
    pub fn with_query_instruction(mut self, instruction: impl Into<String>) -> Self {
        self.query_instruction = instruction.into();
        self
    }

    /// Declare the served artifact (ADR 0015 §1) this provider's server runs; it is
    /// reported in [`fingerprint`](EmbeddingProvider::fingerprint), so the store records and
    /// compares it. Pass a value obtained from [`ServedArtifact::from_parts`], the validating
    /// boundary: the fields are public, so this method does not validate them again.
    /// Chainable; defaults to `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine::ServedArtifact;
    /// use memory_engine::traits::EmbeddingProvider;
    /// use memory_engine_embed::HttpEmbeddingProvider;
    ///
    /// let served = ServedArtifact::from_parts(
    ///     Some("06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439".into()),
    ///     Some("last".into()),
    ///     Some("l2".into()),
    ///     Some(2048),
    /// )
    /// .unwrap()
    /// .unwrap();
    /// let provider = HttpEmbeddingProvider::new(
    ///     "http://localhost:8080/v1/embeddings".to_string(),
    ///     "Qwen/Qwen3-Embedding-0.6B".to_string(),
    ///     "llama.cpp".to_string(),
    ///     None,
    ///     1024,
    ///     30,
    /// )
    /// .expect("failed to build HTTP client")
    /// .with_served_artifact(served.clone());
    /// assert_eq!(provider.fingerprint().served, Some(served));
    /// ```
    #[must_use]
    pub fn with_served_artifact(mut self, served: ServedArtifact) -> Self {
        self.served = Some(served);
        self
    }

    /// Enable Matryoshka (MRL) truncation: each returned vector is sliced to `mrl_dim`
    /// and L2-renormalized to unit length.
    ///
    /// `expected_dim` (the constructor argument) remains the **native** dimension the
    /// server returns and is validated against the raw response; `mrl_dim` is the
    /// stored/reported dimension after truncation. Chainable; defaults to `None`.
    ///
    /// # Errors
    ///
    /// Returns an error if `mrl_dim` is `0` or greater than `expected_dim`. Because the
    /// raw response is validated to be exactly `expected_dim` long *before* truncation,
    /// `mrl_dim > expected_dim` is a deterministic configuration contradiction that
    /// could never truncate successfully — so it is rejected here at build time rather
    /// than failing every `embed` call at runtime. The non-degenerate-norm check still
    /// happens at embed time (it depends on the live response values, not the config).
    pub fn with_mrl_dim(mut self, mrl_dim: usize) -> Result<Self, MemoryError> {
        if mrl_dim == 0 || mrl_dim > self.expected_dim {
            return Err(MemoryError::Internal(format!(
                "invalid mrl_dim {mrl_dim}: must be in 1..={} (the native expected_dim)",
                self.expected_dim
            )));
        }
        self.mrl_dim = Some(mrl_dim);
        Ok(self)
    }

    /// Set the fallback URLs, tried in order after the endpoint given to [`new`](Self::new). The list is that
    /// endpoint followed by `fallbacks`: a second call replaces the fallbacks of the first, it never adds to them.
    ///
    /// See the `# Failover` section of the type for the rule. Every URL of the list (the first
    /// included) must be an absolute `http` or `https` URL with a host, and no two may be the
    /// same URL; this holds even for an empty `fallbacks`, so a list spelling is always
    /// validated. One valid URL is the plain single-URL provider. The model, key, dimensions,
    /// query instruction, served artifact and timeout are shared by the whole list: parity
    /// between the URLs is the operator's declaration, and the
    /// [`fingerprint`](EmbeddingProvider::fingerprint) never reads a URL. Chainable.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Internal`] when a URL is not an `http` or `https` URL with a host, or two
    /// are the same, naming the position and never the URL (it may carry a credential).
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine::traits::EmbeddingProvider;
    /// use memory_engine_embed::HttpEmbeddingProvider;
    ///
    /// let one = HttpEmbeddingProvider::new(
    ///     "http://gateway-1.example:8020/v1/embeddings".to_string(),
    ///     "Qwen/Qwen3-Embedding-0.6B".to_string(),
    ///     "llama.cpp".to_string(),
    ///     None,
    ///     1024,
    ///     30,
    /// )
    /// .expect("failed to build HTTP client");
    /// let fingerprint = one.fingerprint();
    /// let list = one
    ///     .with_fallbacks(vec!["http://gateway-2.example:8020/v1/embeddings".to_string()])
    ///     .expect("two distinct http URLs");
    /// assert_eq!(list.fingerprint(), fingerprint);
    /// ```
    pub fn with_fallbacks(mut self, fallbacks: Vec<String>) -> Result<Self, MemoryError> {
        let mut urls = vec![self.failover.primary().to_owned()];
        urls.extend(fallbacks);
        self.failover = Failover::new(urls)?;
        // Two or more URLs: a black-holed one would otherwise hold a call for the whole request timeout. One URL
        // is today's plain request, with no connect bound, however it got there (a second call may shrink the list).
        let builder = reqwest::blocking::ClientBuilder::new().timeout(self.timeout);
        let builder = if self.failover.len() > 1 {
            builder.connect_timeout(crate::failover::CONNECT_TIMEOUT)
        } else {
            builder
        };
        self.client = builder
            .build()
            .map_err(|e| MemoryError::Internal(format!("failed to build HTTP client: {e}")))?;
        Ok(self)
    }

    /// Keep a connection to every URL open, so a call rarely pays for DNS, TCP and TLS (#1180).
    ///
    /// One thread per URL sends it a `HEAD` when this is called and then every `interval`, through
    /// the client the calls use, so the pool holds a live connection: the first one opens off the
    /// call path, it stays open under any server idle limit longer than `interval`, and one the
    /// server closed is reopened at the next tick. A silent URL holds up its own thread only.
    /// Any answer proves the connection, whatever its status. The request carries neither the
    /// key nor the URL's query, fragment and credentials, and embeds nothing, so ADR-0020 §6's one
    /// embed in flight holds. A failed request is retried at the next tick and changes no URL's
    /// health. A request gets `interval` to answer, so a connection that went silent is dropped
    /// within a tick. Each thread stops when the provider is dropped, after the request it is
    /// waiting on.
    ///
    /// This is not a guarantee: a call that finds the connection busy with a tick opens one of its
    /// own, and one that reuses a socket that died silently since the last tick waits for it.
    ///
    /// Call this last: it warms the client and the URLs the provider has now, and
    /// [`with_fallbacks`](Self::with_fallbacks) replaces both. A second call stops the warm-up the
    /// first started and starts its own.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Internal`] if `interval` is zero or a thread cannot be started.
    pub fn with_warm_connections(
        mut self,
        interval: std::time::Duration,
    ) -> Result<Self, MemoryError> {
        if interval.is_zero() {
            return Err(MemoryError::Internal(
                "the connection warm-up interval must not be zero".to_owned(),
            ));
        }
        // A second call replaces the first: its threads hold the client and URLs it replaced.
        self.warm_stop.clear();
        for url in self.failover.urls() {
            // The connection pool is keyed by scheme, host and port: the path is free, the query
            // and credentials may hold a secret, and none of them is the warm-up's to send.
            let Ok(mut url) = reqwest::Url::parse(url) else {
                continue;
            };
            url.set_query(None);
            url.set_fragment(None);
            let _ = url.set_username("");
            let _ = url.set_password(None);
            let client = self.client.clone();
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            std::thread::Builder::new()
                .name("embedder-warm".into())
                .spawn(move || {
                    loop {
                        let _ = client.head(url.clone()).timeout(interval).send();
                        // A tick of silence is the schedule; a closed channel is the provider's drop.
                        if stopped.recv_timeout(interval)
                            != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        {
                            return;
                        }
                    }
                })
                .map_err(|e| {
                    MemoryError::Internal(format!("failed to start the connection warm-up: {e}"))
                })?;
            self.warm_stop.push(stop);
        }
        Ok(self)
    }

    /// Truncate `emb` in place to its first `target` components and renormalize to unit
    /// L2 length (Matryoshka representation learning), reusing the input buffer.
    ///
    /// The L2 norm is accumulated in `f64` to avoid `f32` overflow-to-`inf` or
    /// underflow-to-`0` false positives on extreme-magnitude prefixes before the
    /// non-finite/zero guard runs.
    ///
    /// # Errors
    ///
    /// - `target > emb.len()` — the truncation target exceeds the vector the server returned.
    /// - the truncated prefix has a zero or non-finite L2 norm — renormalization would
    ///   produce NaN/Inf, so the vector is rejected rather than silently corrupted.
    #[allow(clippy::cast_possible_truncation)] // deliberate f64-norm → f32-storage narrowing
    fn mrl_truncate(mut emb: Vec<f32>, target: usize) -> Result<Vec<f32>, MemoryError> {
        if target > emb.len() {
            return Err(MemoryError::Internal(format!(
                "mrl_dim {target} exceeds embedding dimension {}",
                emb.len()
            )));
        }
        emb.truncate(target);
        let norm = emb
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            .sqrt();
        if !norm.is_finite() || norm == 0.0 {
            return Err(MemoryError::Internal(
                "mrl truncation: prefix has zero or non-finite L2 norm; cannot renormalize".into(),
            ));
        }
        for x in &mut emb {
            *x = (f64::from(*x) / norm) as f32;
        }
        Ok(emb)
    }

    /// Apply MRL truncation if configured; otherwise pass the vector through unchanged.
    fn maybe_truncate(&self, emb: Vec<f32>) -> Result<Vec<f32>, MemoryError> {
        match self.mrl_dim {
            Some(target) => Self::mrl_truncate(emb, target),
            None => Ok(emb),
        }
    }

    /// Parse `OpenAI` batch response: `data` array with `index` + `embedding` fields.
    /// Sorts by `index` to handle out-of-order responses.
    fn parse_openai_batch(
        data: &[serde_json::Value],
        expected_count: usize,
    ) -> Result<Vec<Vec<f32>>, MemoryError> {
        if data.len() != expected_count {
            return Err(MemoryError::Internal(format!(
                "batch embedding: expected {expected_count} results, got {}",
                data.len()
            )));
        }

        // Extract (index, embedding) pairs
        let mut pairs: Vec<(usize, Vec<f32>)> = Vec::with_capacity(expected_count);
        for item in data {
            let idx = item
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| {
                    MemoryError::Internal("batch embedding: missing 'index' in data item".into())
                })
                .and_then(|n| {
                    usize::try_from(n).map_err(|_| {
                        MemoryError::Internal(format!("batch embedding: index {n} overflows usize"))
                    })
                })?;

            let embedding = item
                .get("embedding")
                .and_then(|e| serde_json::from_value::<Vec<f32>>(e.clone()).ok())
                .ok_or_else(|| {
                    MemoryError::Internal(format!(
                        "batch embedding: cannot parse embedding at index {idx}"
                    ))
                })?;

            pairs.push((idx, embedding));
        }

        // Sort by index and validate continuity (0..N-1, no duplicates/gaps)
        pairs.sort_by_key(|(idx, _)| *idx);
        for (i, (idx, _)) in pairs.iter().enumerate() {
            if *idx != i {
                return Err(MemoryError::Internal(format!(
                    "batch embedding: expected index {i}, got {idx} (gap or duplicate)"
                )));
            }
        }

        Ok(pairs.into_iter().map(|(_, emb)| emb).collect())
    }

    /// Parse Ollama batch response: `embeddings` is an array of arrays.
    fn parse_ollama_batch(
        embeddings: &[serde_json::Value],
        expected_count: usize,
    ) -> Result<Vec<Vec<f32>>, MemoryError> {
        if embeddings.len() != expected_count {
            return Err(MemoryError::Internal(format!(
                "batch embedding: expected {expected_count} results, got {}",
                embeddings.len()
            )));
        }

        embeddings
            .iter()
            .enumerate()
            .map(|(i, v)| {
                serde_json::from_value::<Vec<f32>>(v.clone()).map_err(|_| {
                    MemoryError::Internal(format!(
                        "batch embedding: cannot parse embedding at index {i}"
                    ))
                })
            })
            .collect()
    }

    /// Validate that an embedding has the expected dimension and contains no NaN/Inf values.
    ///
    /// `idx` is included in the error message when validating a batch element; pass `None`
    /// for single-embedding validation.
    fn validate_embedding(&self, emb: &[f32], idx: Option<usize>) -> Result<(), MemoryError> {
        if emb.len() != self.expected_dim {
            return Err(MemoryError::EmbeddingDimension {
                expected: self.expected_dim,
                actual: emb.len(),
            });
        }
        if emb.iter().any(|v| v.is_nan() || v.is_infinite()) {
            return Err(MemoryError::Internal(idx.map_or_else(
                || "embedding contains NaN or Inf".into(),
                |i| format!("embedding at index {i} contains NaN or Inf"),
            )));
        }
        Ok(())
    }

    /// POST `payload` to `url` and return the 2xx body's bytes.
    ///
    /// Centralises the transport layer shared by every request — auth header,
    /// send, status check, the [`MAX_BODY`] response cap — so a change to any of
    /// them (a new error class, a retry, a header) lives in one place. Callers
    /// parse the body for their response format.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Embedder`], by what a retry can do:
    /// [`Unreachable`](EmbedderError::Unreachable) when the request never reached the
    /// server, [`KeyRejected`](EmbedderError::KeyRejected) on 401 or 403,
    /// [`InputRejected`](EmbedderError::InputRejected) on 400, 413 or 422,
    /// [`NoAnswer`](EmbedderError::NoAnswer) on a timeout, a reset or a broken body, and
    /// [`Failed`](EmbedderError::Failed) on any other non-2xx (status and capped body
    /// included); a non-2xx also carries its status and its body parsed as JSON.
    /// [`MemoryError::Internal`] when a 2xx body exceeds the size cap.
    fn send_request(
        &self,
        url: &str,
        payload: &serde_json::Value,
        deadline: Option<Instant>,
    ) -> Result<Vec<u8>, SendError> {
        let mut req = self.client.post(url).json(payload);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        // An absolute deadline ends every attempt: one already passed is not sent at all.
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(MemoryError::from(EmbedderError::NoAnswer(
                    "no answer by the deadline".into(),
                ))
                .into());
            }
            req = req.timeout(left.min(self.timeout));
        }

        let resp = req.send().map_err(|e| {
            // Classify on `e` first: `is_connect` and `is_timeout` do not read the URL.
            let unreachable = e.is_connect() && !e.is_timeout();
            let message = format!("embedding HTTP request failed: {}", transport_error(e));
            // Only a request that never left can be no input's fault.
            MemoryError::from(if unreachable {
                EmbedderError::Unreachable(message)
            } else {
                EmbedderError::NoAnswer(message)
            })
        })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let bytes = read_body_capped(resp, "embedding response").unwrap_or_default();
            let body = body_diagnostic(&String::from_utf8_lossy(&bytes));
            let message = format!("embedding endpoint returned {status}: {body}");
            let error = match status.as_u16() {
                401 | 403 => EmbedderError::KeyRejected(message),
                400 | 413 | 422 => EmbedderError::InputRejected(message),
                _ => EmbedderError::Failed(message),
            };
            return Err(SendError {
                error: error.into(),
                refusal: Some((status, serde_json::from_slice(&bytes).ok())),
            });
        }

        Ok(read_body_capped(resp, "embedding response")?)
    }

    /// POST one embed request for `input` (a string or an array of them) and parse its body.
    fn post_embed(
        &self,
        endpoint: &str,
        input: &(impl serde::Serialize + ?Sized),
        deadline: Option<Instant>,
    ) -> Result<serde_json::Value, SendError> {
        let payload = serde_json::json!({ "model": &self.model, "input": input });
        let bytes = self.send_request(endpoint, &payload, deadline)?;
        serde_json::from_slice(&bytes).map_err(|e| {
            MemoryError::Internal(format!("embedding response parse error: {e}")).into()
        })
    }

    /// The served `max_input_tokens` (ADR-0015 §1), when declared.
    fn declared_limit(&self) -> Option<usize> {
        self.served.as_ref().map(|s| s.max_input_tokens)
    }

    /// Embed `text` within `limit` tokens: in one request when it fits, else piece by piece,
    /// pooled. `tokenize` counts at llama-server's `/tokenize`.
    fn embed_within(
        &self,
        endpoint: &str,
        text: &str,
        limit: usize,
        tokenize: bool,
        deadline: Option<Instant>,
    ) -> Result<Vec<f32>, SendError> {
        match self
            .split(endpoint, text, limit, tokenize, deadline)?
            .as_slice()
        {
            [(whole, _)] => self.embed_one(endpoint, whole, deadline),
            pieces => self.pool(endpoint, pieces, deadline),
        }
    }

    /// After `refused` for `text` counted within the declared `limit`: when it is llama-server's
    /// over-length answer with a smaller context, embed `text` again, once, within the
    /// server's own limit; any other refusal is the error.
    fn within_served(
        &self,
        endpoint: &str,
        text: &str,
        limit: usize,
        refused: SendError,
        deadline: Option<Instant>,
    ) -> Result<Vec<f32>, MemoryError> {
        match refused.recorded_limit() {
            Some(served) if served < limit => self
                .embed_within(endpoint, text, served, true, deadline)
                .map_err(|e| e.error),
            _ => Err(refused.error),
        }
    }

    /// `text` split within `limit` tokens. Nothing is counted when its byte bound fits, so a
    /// short text costs no extra request.
    fn split<'t>(
        &self,
        endpoint: &str,
        text: &'t str,
        limit: usize,
        mut tokenize: bool,
        deadline: Option<Instant>,
    ) -> Result<Vec<(&'t str, usize)>, MemoryError> {
        if byte_bound(text) <= limit {
            return Ok(vec![(text, byte_bound(text))]);
        }
        let url = tokenize_url(endpoint);
        chunk::split_to_limit(text, limit, &mut |piece| {
            if tokenize {
                if let Some(n) = self.count_tokens(&url, piece, deadline)? {
                    return Ok(n);
                }
                tracing::warn!(
                    "the embedder has no llama-server /tokenize; counting this input by its \
                     UTF-8 bytes instead, in finer pieces"
                );
                tokenize = false;
            }
            Ok(byte_bound(piece))
        })
    }

    /// `text`'s tokens as llama-server counts an embedding input, its end-of-sequence token
    /// included; `None` when the server has no `/tokenize` (a 400, 404, 405 or 422 there, or a
    /// body without a `tokens` list) or will not count this text there (413).
    ///
    /// # Errors
    ///
    /// Any other failure, classified as an embed request's.
    fn count_tokens(
        &self,
        url: &str,
        text: &str,
        deadline: Option<Instant>,
    ) -> Result<Option<usize>, MemoryError> {
        let payload =
            serde_json::json!({ "content": text, "add_special": true, "parse_special": true });
        match self.send_request(url, &payload, deadline) {
            Ok(bytes) => Ok(serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|body| body.get("tokens")?.as_array().map(Vec::len))),
            Err(refused) if refused.no_tokenizer() => Ok(None),
            Err(refused) => Err(refused.error),
        }
    }

    /// Embed each piece in order, one request at a time, and pool them into the fact's one
    /// vector (decision D1, option B; per-chunk vectors: #1084): their mean weighted by each
    /// piece's count, L2-normalised.
    ///
    /// # Errors
    ///
    /// Any piece's embed error; [`MemoryError::Internal`] when the pooled vector has a zero or
    /// non-finite L2 norm.
    // A count is far below 2^52; the sum accumulates in f64 and is stored as f32.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    fn pool(
        &self,
        endpoint: &str,
        pieces: &[(&str, usize)],
        deadline: Option<Instant>,
    ) -> Result<Vec<f32>, SendError> {
        let mut sum: Vec<f64> = Vec::new();
        for &(piece, weight) in pieces {
            let vector = self.embed_one(endpoint, piece, deadline)?;
            sum.resize(vector.len(), 0.0);
            for (s, x) in sum.iter_mut().zip(&vector) {
                *s = (weight as f64).mul_add(f64::from(*x), *s);
            }
        }
        let norm = sum.iter().map(|x| x * x).sum::<f64>().sqrt();
        if !norm.is_finite() || norm == 0.0 {
            return Err(MemoryError::Internal(
                "pooled embedding has a zero or non-finite L2 norm; cannot normalise".into(),
            )
            .into());
        }
        Ok(sum.iter().map(|x| (x / norm) as f32).collect())
    }

    /// Classify a parsed response body into one of the known [`EmbeddingResponse`]
    /// shapes, or `None` if it matches none.
    ///
    /// Deserializes by borrowing `body` so the caller keeps it for its own
    /// (format-specific) "cannot extract" diagnostic.
    fn classify(body: &serde_json::Value) -> Option<EmbeddingResponse> {
        use serde::Deserialize as _;
        EmbeddingResponse::deserialize(body).ok()
    }

    /// Embed `text` in one request, as sent: [`embed`](EmbeddingProvider::embed) without the
    /// limit.
    fn embed_one(
        &self,
        endpoint: &str,
        text: &str,
        deadline: Option<Instant>,
    ) -> Result<Vec<f32>, SendError> {
        let body = self.post_embed(endpoint, text, deadline)?;

        let no_format = || {
            MemoryError::Internal(format!(
                "cannot extract embedding from response: {}",
                body_diagnostic(&serde_json::to_string(&body).unwrap_or_default())
            ))
        };

        // Dispatch on the typed response shape; the single path takes the first
        // embedding of whichever array variant matched. A shape that matches no
        // variant, or a matched-but-unparseable embedding, both surface as the
        // same "cannot extract" error (preserving the prior behaviour).
        let embedding = match Self::classify(&body) {
            Some(EmbeddingResponse::OpenAi { data }) => data
                .first()
                .and_then(|d| d.get("embedding"))
                .and_then(|e| serde_json::from_value::<Vec<f32>>(e.clone()).ok()),
            Some(EmbeddingResponse::Ollama { embeddings }) => embeddings
                .first()
                .and_then(|e| serde_json::from_value::<Vec<f32>>(e.clone()).ok()),
            Some(EmbeddingResponse::Direct { embedding }) => {
                serde_json::from_value::<Vec<f32>>(embedding).ok()
            }
            None => None,
        };

        let embedding = embedding.ok_or_else(no_format)?;

        self.validate_embedding(&embedding, None)?;

        // Validate the raw response against the native dim, THEN truncate (MRL): the
        // stored vector is the renormalized prefix when mrl_dim is set.
        Ok(self.maybe_truncate(embedding)?)
    }

    /// Embed `texts` in one request, as sent: [`embed_batch`](EmbeddingProvider::embed_batch)
    /// without the limit.
    fn embed_many(
        &self,
        endpoint: &str,
        texts: &[&str],
        deadline: Option<Instant>,
    ) -> Result<Vec<Vec<f32>>, SendError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let body = self.post_embed(endpoint, texts, deadline)?;

        // Dispatch on the typed response shape and extract all embeddings:
        // OpenAI: { "data": [{ "index": 0, "embedding": [...] }, ...] }
        // Ollama: { "embeddings": [[...], [...]] }
        // Direct: { "embedding": [...] } (only when one text was requested)
        let embeddings = match Self::classify(&body) {
            Some(EmbeddingResponse::OpenAi { data }) => {
                Self::parse_openai_batch(&data, texts.len())?
            }
            Some(EmbeddingResponse::Ollama { embeddings }) => {
                Self::parse_ollama_batch(&embeddings, texts.len())?
            }
            Some(EmbeddingResponse::Direct { embedding }) => {
                // Direct single-embedding format (e.g. Ollama's legacy
                // `/api/embeddings`, which accepts only one prompt). Only valid
                // when exactly one text was requested.
                if texts.len() != 1 {
                    return Err(MemoryError::Internal(format!(
                        "batch embedding: server returned a single 'embedding' but {} texts were requested",
                        texts.len()
                    ))
                    .into());
                }
                let emb = serde_json::from_value::<Vec<f32>>(embedding).map_err(|_| {
                    MemoryError::Internal("batch embedding: cannot parse single 'embedding'".into())
                })?;
                vec![emb]
            }
            None => {
                let body = body_diagnostic(&serde_json::to_string(&body).unwrap_or_default());
                return Err(MemoryError::Internal(format!(
                    "cannot extract embeddings from batch response: {body}"
                ))
                .into());
            }
        };

        // Validate all dimensions and NaN/Inf against the native dim, THEN truncate (MRL).
        for (i, emb) in embeddings.iter().enumerate() {
            self.validate_embedding(emb, Some(i))?;
        }

        Ok(embeddings
            .into_iter()
            .map(|emb| self.maybe_truncate(emb))
            .collect::<Result<_, _>>()?)
    }
}

impl HttpEmbeddingProvider {
    /// [`embed`](EmbeddingProvider::embed) against `endpoint`: one whole call on one URL.
    fn embed_at(
        &self,
        endpoint: &str,
        text: &str,
        deadline: Option<Instant>,
    ) -> Result<Vec<f32>, MemoryError> {
        if let Some(limit) = self.declared_limit() {
            return self
                .embed_within(
                    endpoint,
                    text,
                    limit,
                    self.provider == "llama.cpp",
                    deadline,
                )
                .or_else(|refused| self.within_served(endpoint, text, limit, refused, deadline));
        }
        self.embed_one(endpoint, text, deadline)
            .or_else(|refused| match refused.recorded_limit() {
                Some(limit) => self
                    .embed_within(endpoint, text, limit, true, deadline)
                    .map_err(|e| e.error),
                None => Err(refused.error),
            })
    }

    /// [`embed_batch`](EmbeddingProvider::embed_batch) against `endpoint`: one whole call on one URL.
    fn embed_batch_at(
        &self,
        endpoint: &str,
        texts: &[&str],
        deadline: Option<Instant>,
    ) -> Result<Vec<Vec<f32>>, MemoryError> {
        let Some(limit) = self.declared_limit() else {
            return self
                .embed_many(endpoint, texts, deadline)
                .or_else(|refused| {
                    if refused.recorded_limit().is_some() {
                        // The answer does not say which input is long.
                        texts
                            .iter()
                            .map(|t| self.embed_at(endpoint, t, deadline))
                            .collect()
                    } else {
                        Err(refused.error)
                    }
                });
        };
        let tokenize = self.provider == "llama.cpp";
        let mut pooled = Vec::with_capacity(texts.len());
        for text in texts {
            let pieces = self.split(endpoint, text, limit, tokenize, deadline)?;
            pooled.push(if pieces.len() > 1 {
                Some(self.pool(endpoint, &pieces, deadline).or_else(|refused| {
                    self.within_served(endpoint, text, limit, refused, deadline)
                })?)
            } else {
                None
            });
        }
        let whole: Vec<&str> = texts
            .iter()
            .zip(&pooled)
            .filter_map(|(text, vector)| vector.is_none().then_some(*text))
            .collect();
        let mut whole = match self.embed_many(endpoint, &whole, deadline) {
            Ok(vectors) => vectors,
            // The answer does not say which input is long.
            Err(refused) => match refused.recorded_limit() {
                Some(served) if served < limit => whole
                    .iter()
                    .map(|t| {
                        self.embed_within(endpoint, t, served, true, deadline)
                            .map_err(|e| e.error)
                    })
                    .collect::<Result<_, _>>()?,
                _ => return Err(refused.error),
            },
        }
        .into_iter();
        pooled
            .into_iter()
            .map(|vector| vector.or_else(|| whole.next()))
            .collect::<Option<_>>()
            .ok_or_else(|| MemoryError::Internal("batch embedding: a text got no vector".into()))
    }

    /// Embed the query `text` (with the query instruction, as `embed_query`), ending every HTTP
    /// attempt and the failover list at `deadline`.
    ///
    /// # Errors
    ///
    /// As `embed_query`, and [`EmbedderError::NoAnswer`] when no URL answered by `deadline`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use std::time::{Duration, Instant};
    /// # use memory_engine_embed::HttpEmbeddingProvider;
    /// let provider = HttpEmbeddingProvider::new(
    ///     "http://localhost:8080/v1/embeddings".to_string(),
    ///     "Qwen/Qwen3-Embedding-0.6B".to_string(),
    ///     "llama.cpp".to_string(),
    ///     None,
    ///     1024,
    ///     30,
    /// )?;
    /// let vector = provider.embed_query_until("the lock file", Instant::now() + Duration::from_millis(500))?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn embed_query_until(
        &self,
        text: &str,
        deadline: Instant,
    ) -> Result<Vec<f32>, MemoryError> {
        let text = self.as_query(text);
        self.failover.run(Some(deadline), |url| {
            self.embed_at(url, &text, Some(deadline))
        })
    }

    /// `text` as a query: the query instruction (none when empty) prepended. Documents never see
    /// the prefix.
    fn as_query<'t>(&self, text: &'t str) -> std::borrow::Cow<'t, str> {
        if self.query_instruction.is_empty() {
            text.into()
        } else {
            format!("{}{text}", self.query_instruction).into()
        }
    }
}

impl EmbeddingProvider for HttpEmbeddingProvider {
    /// Embed a single text: one HTTP POST to the configured endpoint (the first URL that
    /// answers, with [`with_fallbacks`](Self::with_fallbacks)), or one per piece when the text
    /// is longer than the embedder takes (#1021).
    ///
    /// The limit is the served `max_input_tokens` ([`with_served_artifact`](Self::with_served_artifact),
    /// ADR-0015 §1). With none declared, it is llama-server's own: when the server answers its
    /// over-length 400 (`exceed_context_size_error` with an integer `n_ctx`), the text is
    /// split within `n_ctx − 1` tokens. That answer to a text or piece counted within a
    /// declared limit larger than `n_ctx − 1` splits the text again, once, within
    /// `n_ctx − 1`. An over-length text is split into consecutive pieces that rejoin exactly,
    /// each within the limit as the server counts it: provider
    /// `llama.cpp`, or a server that answered that 400, counts at its `/tokenize`; any other
    /// counts the conservative bound of its UTF-8 bytes + 2, as does a server with no
    /// `/tokenize` (a `warn` per text that falls back). A text whose bytes + 2 fit is never
    /// counted. Each piece is embedded in order, one request at a time, and the text's one
    /// vector is their mean weighted by each piece's count, L2-normalised (decision D1;
    /// per-chunk vectors: #1084).
    ///
    /// Auto-detects the response format:
    /// - `OpenAI`: `{ "data": [{ "embedding": [...] }] }` (first item used)
    /// - Ollama: `{ "embeddings": [[...]] }` (first row used)
    /// - Direct: `{ "embedding": [...] }`
    ///
    /// When [`with_mrl_dim`](Self::with_mrl_dim) is configured, each returned
    /// vector is the L2-renormalized `mrl_dim`-length prefix of the validated
    /// native response, before any pooling.
    ///
    /// # Errors
    ///
    /// With a list of URLs the call is retried whole on the next URL for every failure but an
    /// [`InputRejected`](EmbedderError::InputRejected) answer, which ends it; when every URL
    /// fails the error is the one that asks the most of a retry (a rejected key, then an answer
    /// with no vector, then no answer, then no connection), unchanged.
    ///
    /// Returns [`MemoryError::Embedder`] if a request (an embed or a count) gets no answer
    /// or a non-2xx one (status and capped body included), classified as in
    /// [`EmbedderError`]; an over-length answer for a piece counted to fit the server's own
    /// limit is [`InputRejected`](EmbedderError::InputRejected), as is a limit in which not
    /// even one character fits.
    ///
    /// Returns [`MemoryError::Internal`] if:
    /// - the response body exceeds the 32 MiB size cap;
    /// - the body is not valid JSON, or matches no recognised format;
    /// - the returned vector contains `NaN` or infinite values;
    /// - MRL truncation is configured and the truncated prefix has a zero or
    ///   non-finite L2 norm;
    /// - the pooled vector has a zero or non-finite L2 norm.
    ///
    /// Returns [`MemoryError::EmbeddingDimension`] if the (pre-truncation) vector
    /// length does not match the native `expected_dim` supplied at construction.
    fn embed(&self, text: &str) -> Result<Vec<f32>, MemoryError> {
        self.failover
            .run(None, |url| self.embed_at(url, text, None))
    }

    /// Embed multiple texts in a single HTTP POST to the configured endpoint (the first URL that
    /// answers, with [`with_fallbacks`](Self::with_fallbacks): a failure restarts the whole batch
    /// on the next URL).
    ///
    /// Overrides the trait default (which loops [`embed`](Self::embed)) to make
    /// **one round-trip** for the whole batch — materially cheaper for providers
    /// with native batch APIs. An empty slice short-circuits to `Ok(vec![])`
    /// without any HTTP call.
    ///
    /// A text longer than the declared limit is embedded alone, as [`embed`](Self::embed)
    /// splits and pools it; the rest stay one request. llama-server's over-length answer to
    /// that request sends each of its texts alone, as the answer does not say which is long:
    /// through [`embed`](Self::embed) with no declared limit, or within the server's own limit
    /// when it is smaller than the declared one.
    ///
    /// Supports the `OpenAI` batch format (`data[]` with `index` fields, so
    /// out-of-order responses are reordered by index) and the Ollama batch format
    /// (`embeddings[]`). The Direct single-embedding format (`embedding`) is
    /// accepted only when exactly one text was requested. As with
    /// [`embed`](Self::embed), MRL truncation (if configured) is applied to each
    /// returned vector after native-dimension validation.
    ///
    /// # Errors
    ///
    /// As [`embed`](Self::embed) for each text (the list's error included), and
    /// [`MemoryError::Internal`] if:
    /// - the response body exceeds the 32 MiB size cap;
    /// - the body is not valid JSON, or matches no recognised batch format;
    /// - the server returns a different number of embeddings than `texts.len()`,
    ///   or a `Direct` single embedding when more than one text was requested;
    /// - an `OpenAI` `data` item is missing/duplicates an `index`, leaves a gap,
    ///   or carries an unparseable `embedding`;
    /// - any returned vector contains `NaN` or infinite values;
    /// - MRL truncation is configured and a truncated prefix has a zero or
    ///   non-finite L2 norm.
    ///
    /// Returns [`MemoryError::EmbeddingDimension`] if any (pre-truncation) vector
    /// length does not match the native `expected_dim` supplied at construction.
    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, MemoryError> {
        if texts.is_empty() {
            // Nothing is sent, so nothing answered: a list's health must not change.
            return Ok(Vec::new());
        }
        self.failover
            .run(None, |url| self.embed_batch_at(url, texts, None))
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, MemoryError> {
        // Asymmetric: the query instruction, then embed as usual.
        self.embed(&self.as_query(text))
    }

    fn embed_query_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, MemoryError> {
        if self.query_instruction.is_empty() {
            return self.embed_batch(texts);
        }
        let prefixed: Vec<String> = texts
            .iter()
            .map(|t| format!("{}{t}", self.query_instruction))
            .collect();
        let refs: Vec<&str> = prefixed.iter().map(String::as_str).collect();
        self.embed_batch(&refs)
    }

    #[allow(clippy::option_if_let_else)]
    fn fingerprint(&self) -> EmbeddingFingerprint {
        // `dim` is the stored (post-MRL) dimension; `matryoshka_base_dim` records the
        // native dim only when truncation is active.
        let fp = match self.mrl_dim {
            Some(stored_dim) => EmbeddingFingerprint::with_matryoshka(
                self.model.clone(),
                self.provider.clone(),
                stored_dim,
                self.expected_dim,
            ),
            None => EmbeddingFingerprint::new(
                self.model.clone(),
                self.provider.clone(),
                self.expected_dim,
            ),
        };
        EmbeddingFingerprint {
            served: self.served.clone(),
            ..fp
        }
    }
}

/// Read an HTTP response body into memory, refusing to buffer more than
/// [`MAX_BODY`] bytes.
///
/// Reads through [`std::io::Read::take`] so at most `MAX_BODY + 1` bytes are
/// ever buffered, regardless of what the server claims in `Content-Length` or
/// how slowly it trickles the body — the `+ 1` byte is the over-limit sentinel.
/// This is the genuine resource-exhaustion guard: `Content-Length` can be
/// absent or spoofed, so the cap is enforced on bytes actually read.
pub fn read_body_capped(
    resp: reqwest::blocking::Response,
    what: &str,
) -> Result<Vec<u8>, MemoryError> {
    let mut buf = Vec::new();
    let read = resp
        .take(MAX_BODY + 1)
        .read_to_end(&mut buf)
        .map_err(|e| EmbedderError::NoAnswer(format!("{what} read failed: {}", io_text(e))))?;
    if read as u64 > MAX_BODY {
        return Err(MemoryError::Internal(format!(
            "{what} too large: exceeds {MAX_BODY}-byte cap"
        )));
    }
    Ok(buf)
}

/// The `/tokenize` URL beside an embeddings `endpoint`: its path with a trailing `/v1/embeddings`
/// replaced, its query kept (a gateway key travels with it). An endpoint that is no URL gets the
/// same cut on its text.
fn tokenize_url(endpoint: &str) -> String {
    let beside = |path: &str| {
        let base = path.trim_end_matches('/');
        format!(
            "{}/tokenize",
            base.strip_suffix("/v1/embeddings").unwrap_or(base)
        )
    };
    reqwest::Url::parse(endpoint).map_or_else(
        |_| beside(endpoint),
        |mut url| {
            let path = beside(url.path());
            url.set_path(&path);
            url.to_string()
        },
    )
}

/// A reqwest error's text without the request URL, which its `Display` appends (query included):
/// its `source()` chain follows, so the OS cause ("connection refused") replaces the URL.
pub fn transport_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// A body-read `io::Error`'s text; one wrapping a [`reqwest::Error`] goes through [`transport_error`].
fn io_text(e: std::io::Error) -> String {
    if e.get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<reqwest::Error>)
    {
        return e
            .into_inner()
            .and_then(|inner| inner.downcast::<reqwest::Error>().ok())
            .map_or_else(String::new, |wrapped| transport_error(*wrapped));
    }
    e.to_string()
}

/// The largest upstream body a diagnostic scans.
const DIAGNOSTIC_SCAN: usize = 8 * 1024;

/// An upstream body as an error message quotes it (#1024): one of at most 8 KiB is redacted
/// whole, then cut to 1,000 bytes; a longer one is named by its size only, so the scan stays
/// bounded and no cut can split a secret before redaction. A JSON body is redacted in its
/// decoded strings: in its text an escape (`\n`) can sit against a token and hide it.
pub fn body_diagnostic(body: &str) -> String {
    if body.len() <= DIAGNOSTIC_SCAN
        && let Ok(clean) = scrub_body(body)
    {
        return truncate_on_char_boundary(&clean, 1000);
    }
    format!("a {}-byte body, not shown", body.len())
}

fn scrub_body(body: &str) -> Result<String, MemoryError> {
    fn walk(value: &mut serde_json::Value) -> Result<(), MemoryError> {
        match value {
            serde_json::Value::String(s) => *s = memory_engine::redact::scrub(s)?,
            serde_json::Value::Array(items) => items.iter_mut().try_for_each(walk)?,
            serde_json::Value::Object(members) => members.values_mut().try_for_each(walk)?,
            _ => {}
        }
        Ok(())
    }
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(mut value) => {
            walk(&mut value)?;
            // The serialized form is scanned too, as a whole body is, for what spans values.
            memory_engine::redact::scrub(&value.to_string())
        }
        Err(_) => memory_engine::redact::scrub(body),
    }
}

/// Truncate `s` to at most `max` bytes for an error message, snapping the cut
/// down to the nearest UTF-8 char boundary.
///
/// `serde_json::to_string` emits non-ASCII as raw UTF-8, so a serialized
/// response body can contain multibyte codepoints. Slicing at a raw byte index
/// that lands inside one panics; this walks the index down to a boundary first.
/// Byte 0 is always a boundary, so the loop terminates.
fn truncate_on_char_boundary(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... (truncated)", &s[..end])
}

/// Fuzz-only seam exposing the otherwise-private batch parsers.
///
/// [`HttpEmbeddingProvider::parse_openai_batch`] /
/// [`HttpEmbeddingProvider::parse_ollama_batch`] are private associated fns:
/// they parse untrusted network JSON (`serde_json::from_value::<Vec<f32>>` over
/// attacker-controlled `data`/`embeddings` arrays) yet have no external call
/// site a fuzz harness can reach. These thin wrappers live in the same module
/// as the `impl`, so they can call the private fns, and are gated on `--cfg
/// fuzzing` (set only by `cargo fuzz`) so they add nothing to the shipped crate.
#[cfg(fuzzing)]
pub mod fuzz_seam {
    use super::HttpEmbeddingProvider;

    /// Parse an `OpenAI`-shaped `data` array (untrusted). Returns `Err` on any
    /// malformed item; the contract is "must not panic".
    pub fn parse_openai_batch(
        data: &[serde_json::Value],
        expected_count: usize,
    ) -> Result<Vec<Vec<f32>>, memory_engine::error::MemoryError> {
        HttpEmbeddingProvider::parse_openai_batch(data, expected_count)
    }

    /// Parse an Ollama-shaped `embeddings` array (untrusted). Returns `Err` on
    /// any malformed item; the contract is "must not panic".
    pub fn parse_ollama_batch(
        embeddings: &[serde_json::Value],
        expected_count: usize,
    ) -> Result<Vec<Vec<f32>>, memory_engine::error::MemoryError> {
        HttpEmbeddingProvider::parse_ollama_batch(embeddings, expected_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_snaps_down_to_char_boundary() {
        // A 4-byte emoji at bytes 998..1002 straddles the byte-1000 cut.
        // A raw `&body_str[..1000]` slice would panic; the helper snaps to 998.
        let mut s = "a".repeat(998);
        s.push('\u{1F600}'); // emoji, 4 bytes: indices 998, 999, 1000, 1001
        s.push_str(&"b".repeat(50));
        assert!(s.len() > 1000);
        let out = truncate_on_char_boundary(&s, 1000);
        assert!(out.ends_with("... (truncated)"));
        assert!(out.starts_with(&"a".repeat(998)));
        assert!(!out.contains('\u{1F600}'));
    }

    #[test]
    fn truncate_leaves_short_strings_unchanged() {
        assert_eq!(truncate_on_char_boundary("short body", 1000), "short body");
    }

    #[test]
    fn parse_openai_batch_valid() {
        let data = vec![
            serde_json::json!({"index": 1, "embedding": [0.2, 0.3]}),
            serde_json::json!({"index": 0, "embedding": [0.1, 0.4]}),
        ];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 2).unwrap();
        // Should be sorted by index: index 0 first, then index 1
        assert_eq!(result[0], vec![0.1, 0.4]);
        assert_eq!(result[1], vec![0.2, 0.3]);
    }

    #[test]
    fn parse_openai_batch_count_mismatch() {
        let data = vec![serde_json::json!({"index": 0, "embedding": [0.1]})];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 2);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("expected 2 results, got 1")
        );
    }

    #[test]
    fn parse_openai_batch_gap_in_indices() {
        let data = vec![
            serde_json::json!({"index": 0, "embedding": [0.1]}),
            serde_json::json!({"index": 2, "embedding": [0.2]}), // gap: missing index 1
        ];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 2);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("gap or duplicate"));
    }

    #[test]
    fn parse_openai_batch_missing_index() {
        // Item lacks the "index" field -> the `ok_or_else` on line 60-62 fires.
        let data = vec![
            serde_json::json!({"index": 0, "embedding": [0.1]}),
            serde_json::json!({"embedding": [0.2]}), // no "index"
        ];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 2);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing 'index' in data item")
        );
    }

    #[test]
    fn parse_openai_batch_index_wrong_type() {
        // "index" present but not a u64 -> as_u64() returns None -> error.
        let data = vec![serde_json::json!({"index": "zero", "embedding": [0.1]})];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 1);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing 'index' in data item")
        );
    }

    #[test]
    fn parse_openai_batch_missing_embedding() {
        // Item lacks "embedding" -> the `ok_or_else` on line 67-71 fires,
        // reporting the index from the item.
        let data = vec![serde_json::json!({"index": 0})];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 1);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("cannot parse embedding at index 0")
        );
    }

    #[test]
    fn parse_openai_batch_unparseable_embedding() {
        // "embedding" present but not an array of numbers -> from_value fails.
        let data = vec![serde_json::json!({"index": 0, "embedding": "not-a-vec"})];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 1);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("cannot parse embedding at index 0")
        );
    }

    #[test]
    fn parse_openai_batch_duplicate_index() {
        // Two items share index 0, none is index 1 -> continuity check on
        // line 78-84 fires with the "gap or duplicate" message.
        let data = vec![
            serde_json::json!({"index": 0, "embedding": [0.1]}),
            serde_json::json!({"index": 0, "embedding": [0.2]}),
        ];
        let result = HttpEmbeddingProvider::parse_openai_batch(&data, 2);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("gap or duplicate"));
    }

    #[test]
    fn parse_ollama_batch_valid() {
        let data = vec![serde_json::json!([0.1, 0.2]), serde_json::json!([0.3, 0.4])];
        let result = HttpEmbeddingProvider::parse_ollama_batch(&data, 2).unwrap();
        assert_eq!(result[0], vec![0.1f32, 0.2]);
        assert_eq!(result[1], vec![0.3f32, 0.4]);
    }

    #[test]
    fn parse_ollama_batch_count_mismatch() {
        let data = vec![serde_json::json!([0.1])];
        let result = HttpEmbeddingProvider::parse_ollama_batch(&data, 3);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("expected 3 results, got 1")
        );
    }

    #[test]
    fn classify_disambiguates_openai_shape() {
        let body = serde_json::json!({ "data": [{ "index": 0, "embedding": [0.1, 0.2] }] });
        assert!(matches!(
            HttpEmbeddingProvider::classify(&body),
            Some(EmbeddingResponse::OpenAi { .. })
        ));
    }

    #[test]
    fn classify_disambiguates_ollama_shape() {
        let body = serde_json::json!({ "embeddings": [[0.1, 0.2], [0.3, 0.4]] });
        assert!(matches!(
            HttpEmbeddingProvider::classify(&body),
            Some(EmbeddingResponse::Ollama { .. })
        ));
    }

    #[test]
    fn classify_disambiguates_direct_shape() {
        let body = serde_json::json!({ "embedding": [0.1, 0.2] });
        assert!(matches!(
            HttpEmbeddingProvider::classify(&body),
            Some(EmbeddingResponse::Direct { .. })
        ));
    }

    #[test]
    fn classify_prefers_data_over_embedding_when_both_present() {
        // Historical dispatch precedence: `data` wins over a co-present `embedding`.
        let body = serde_json::json!({
            "data": [{ "index": 0, "embedding": [0.1] }],
            "embedding": [9.9],
        });
        assert!(matches!(
            HttpEmbeddingProvider::classify(&body),
            Some(EmbeddingResponse::OpenAi { .. })
        ));
    }

    #[test]
    fn classify_returns_none_for_unknown_shape() {
        let body = serde_json::json!({ "unexpected": "shape" });
        assert!(HttpEmbeddingProvider::classify(&body).is_none());
    }

    #[test]
    fn embed_batch_empty_input_returns_empty_vec() {
        // embed_batch short-circuits on empty input without making any HTTP call.
        let provider = HttpEmbeddingProvider::new(
            "http://127.0.0.1:0/v1/embeddings".to_string(),
            "test-model".to_string(),
            "test-provider".to_string(),
            None,
            768,
            5,
        )
        .expect("client build should not fail");

        let result = provider
            .embed_batch(&[])
            .expect("empty batch should succeed");
        assert_eq!(result, [] as [Vec<f32>; 0]);
    }

    #[test]
    fn validate_embedding_dimension_mismatch() {
        let provider = HttpEmbeddingProvider::new(
            "http://127.0.0.1:0/v1/embeddings".to_string(),
            "test-model".to_string(),
            "test-provider".to_string(),
            None,
            3,
            5,
        )
        .expect("client build should not fail");

        let err = provider.validate_embedding(&[0.1, 0.2], None).unwrap_err();
        assert!(matches!(
            err,
            MemoryError::EmbeddingDimension {
                expected: 3,
                actual: 2
            }
        ));
    }

    #[test]
    fn validate_embedding_nan_rejected() {
        let provider = HttpEmbeddingProvider::new(
            "http://127.0.0.1:0/v1/embeddings".to_string(),
            "test-model".to_string(),
            "test-provider".to_string(),
            None,
            2,
            5,
        )
        .expect("client build should not fail");

        let err = provider
            .validate_embedding(&[0.1, f32::NAN], None)
            .unwrap_err();
        assert!(err.to_string().contains("NaN"));
    }

    #[test]
    fn validate_embedding_inf_rejected() {
        let provider = HttpEmbeddingProvider::new(
            "http://127.0.0.1:0/v1/embeddings".to_string(),
            "test-model".to_string(),
            "test-provider".to_string(),
            None,
            2,
            5,
        )
        .expect("client build should not fail");

        let err = provider
            .validate_embedding(&[0.1, f32::INFINITY], None)
            .unwrap_err();
        assert!(err.to_string().contains("Inf"));
    }

    #[test]
    fn fingerprint_reports_configured_identity() {
        let provider = HttpEmbeddingProvider::new(
            "http://127.0.0.1:0/v1/embeddings".to_string(),
            "qwen3-0.6b".to_string(),
            "tei".to_string(),
            None,
            1024,
            5,
        )
        .expect("client build should not fail");
        assert_eq!(
            provider.fingerprint(),
            EmbeddingFingerprint::new("qwen3-0.6b", "tei", 1024)
        );
    }

    // --- #617: MRL truncation + asymmetric fingerprint ---

    fn tei_provider(expected_dim: usize) -> HttpEmbeddingProvider {
        HttpEmbeddingProvider::new(
            "http://127.0.0.1:0/v1/embeddings".to_string(),
            "Qwen/Qwen3-Embedding-0.6B".to_string(),
            "tei".to_string(),
            None,
            expected_dim,
            5,
        )
        .expect("client build should not fail")
    }

    #[test]
    fn mrl_truncate_slices_and_renormalizes_to_unit_l2() {
        // [3, 4, 99, 99] truncated to 2 -> [3, 4], L2 norm 5 -> [0.6, 0.8].
        let out = HttpEmbeddingProvider::mrl_truncate(vec![3.0, 4.0, 99.0, 99.0], 2).unwrap();
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.6).abs() < 1e-6, "got {}", out[0]);
        assert!((out[1] - 0.8).abs() < 1e-6, "got {}", out[1]);
        let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-6,
            "renormalized norm should be 1, got {norm}"
        );
    }

    #[test]
    fn mrl_truncate_target_equal_to_len_is_pure_renormalize() {
        let out = HttpEmbeddingProvider::mrl_truncate(vec![3.0, 4.0], 2).unwrap();
        // 0.6/0.8 are not exactly representable in f32; compare with an epsilon.
        assert!((out[0] - 0.6).abs() < 1e-6, "got {}", out[0]);
        assert!((out[1] - 0.8).abs() < 1e-6, "got {}", out[1]);
    }

    #[test]
    fn mrl_truncate_target_exceeds_len_errors() {
        let err = HttpEmbeddingProvider::mrl_truncate(vec![1.0, 2.0], 4).unwrap_err();
        assert!(
            err.to_string()
                .contains("mrl_dim 4 exceeds embedding dimension 2"),
            "error: {err}"
        );
    }

    #[test]
    fn mrl_truncate_zero_norm_prefix_errors() {
        // The first two components are zero -> truncated prefix norm is 0 -> reject
        // rather than divide-by-zero into NaN.
        let err = HttpEmbeddingProvider::mrl_truncate(vec![0.0, 0.0, 1.0], 2).unwrap_err();
        assert!(
            err.to_string().contains("zero or non-finite L2 norm"),
            "error: {err}"
        );
    }

    #[test]
    fn fingerprint_with_mrl_reports_matryoshka_base_dim() {
        // expected_dim is the NATIVE dim; mrl_dim is the stored/reported dim.
        let provider = tei_provider(1024).with_mrl_dim(256).unwrap();
        let fp = provider.fingerprint();
        assert_eq!(fp.dim, 256, "stored dim should be the truncated mrl_dim");
        assert_eq!(
            fp.matryoshka_base_dim,
            Some(1024),
            "base dim should be the native expected_dim"
        );
        assert_eq!(fp.model, "Qwen/Qwen3-Embedding-0.6B");
        assert_eq!(fp.provider, "tei");
        assert_eq!(fp.element_type, "float32");
    }

    #[test]
    fn fingerprint_reports_declared_served_artifact() {
        let served = memory_engine::ServedArtifact {
            artifact_sha256: "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439"
                .into(),
            pooling: "last".into(),
            normalization: "l2".into(),
            max_input_tokens: 2048,
        };
        assert_eq!(tei_provider(1024).fingerprint().served, None);
        let plain = tei_provider(1024).with_served_artifact(served.clone());
        assert_eq!(plain.fingerprint().served.as_ref(), Some(&served));
        let mrl = tei_provider(1024)
            .with_mrl_dim(256)
            .unwrap()
            .with_served_artifact(served.clone());
        let fp = mrl.fingerprint();
        assert_eq!(fp.served, Some(served));
        assert_eq!(fp.matryoshka_base_dim, Some(1024));
    }

    #[test]
    fn fingerprint_without_mrl_has_no_base_dim() {
        let fp = tei_provider(1024).fingerprint();
        assert_eq!(fp.dim, 1024);
        assert_eq!(fp.matryoshka_base_dim, None);
    }

    #[test]
    fn with_mrl_dim_rejects_target_exceeding_native_dim() {
        // mrl_dim > expected_dim is a deterministic config contradiction (the raw
        // response is validated to be exactly expected_dim long): reject at build time.
        // `.err()` avoids `unwrap_err`, which would require the provider (Ok type) to
        // impl Debug — deliberately not derived, since it holds an api_key.
        let err = tei_provider(256)
            .with_mrl_dim(1024)
            .err()
            .expect("mrl_dim > native dim must be rejected");
        assert!(
            err.to_string().contains("invalid mrl_dim 1024"),
            "error: {err}"
        );
    }

    #[test]
    fn with_mrl_dim_rejects_zero() {
        let err = tei_provider(1024)
            .with_mrl_dim(0)
            .err()
            .expect("mrl_dim 0 must be rejected");
        assert!(
            err.to_string().contains("invalid mrl_dim 0"),
            "error: {err}"
        );
    }

    #[test]
    fn with_mrl_dim_accepts_target_equal_to_native_dim() {
        // mrl_dim == expected_dim is valid (pure renormalize, no real truncation).
        let provider = tei_provider(1024).with_mrl_dim(1024).unwrap();
        assert_eq!(provider.fingerprint().dim, 1024);
        assert_eq!(provider.fingerprint().matryoshka_base_dim, Some(1024));
    }

    #[test]
    fn default_query_instruction_is_query_only_prefix() {
        assert!(HttpEmbeddingProvider::DEFAULT_QUERY_INSTRUCTION.starts_with("Instruct:"));
        assert!(HttpEmbeddingProvider::DEFAULT_QUERY_INSTRUCTION.contains("Query: "));
    }

    // --- #448: property-based tests for the batch parsers ---
    mod proptests {
        use super::HttpEmbeddingProvider;
        use proptest::prelude::*;

        /// A bounded, recursive arbitrary `serde_json::Value` for panic-safety
        /// fuzzing. Depth/size are capped so the parsers see deeply nested and
        /// wrongly-typed trees without unbounded generation cost.
        fn arb_json() -> impl Strategy<Value = serde_json::Value> {
            let leaf = prop_oneof![
                Just(serde_json::Value::Null),
                any::<bool>().prop_map(serde_json::Value::Bool),
                any::<i64>().prop_map(serde_json::Value::from),
                // Finite f64 only: serde_json cannot represent NaN/Inf as a Number.
                (-1e6f64..1e6).prop_map(serde_json::Value::from),
                ".*".prop_map(serde_json::Value::String),
            ];
            leaf.prop_recursive(4, 32, 6, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..6).prop_map(serde_json::Value::Array),
                    prop::collection::vec((".*", inner), 0..6)
                        .prop_map(|kvs| { serde_json::Value::Object(kvs.into_iter().collect()) }),
                ]
            })
        }

        proptest! {
            /// For any permutation of indices `0..n` carrying arbitrary embeddings,
            /// `parse_openai_batch` succeeds and returns them in index order.
            #[test]
            fn parse_openai_batch_permutation_returns_index_order(
                // Shuffle the indices 0..n; each index i carries the marker
                // embedding [i, i + 0.5] so the reorder is checkable.
                indices in (1usize..=8).prop_flat_map(|n| {
                    Just((0..n).collect::<Vec<_>>()).prop_shuffle()
                })
            ) {
                let n = indices.len();
                let data: Vec<serde_json::Value> = indices
                    .iter()
                    .map(|&i| {
                        // u8 -> f32 is exact (no precision loss); n <= 8 here.
                        let marker = f32::from(u8::try_from(i).expect("index < 8"));
                        serde_json::json!({ "index": i, "embedding": [marker, marker + 0.5] })
                    })
                    .collect();

                let out = HttpEmbeddingProvider::parse_openai_batch(&data, n)
                    .expect("a permutation of 0..n must parse");
                prop_assert_eq!(out.len(), n);
                for (i, emb) in out.iter().enumerate() {
                    let marker = f32::from(u8::try_from(i).expect("index < 8"));
                    prop_assert_eq!(emb, &vec![marker, marker + 0.5]);
                }
            }

            /// A non-permutation (a duplicate index, here index 0 twice) must error.
            #[test]
            fn parse_openai_batch_rejects_non_permutation(
                payload in prop::collection::vec(-1e3f32..1e3, 1..4)
            ) {
                let data = vec![
                    serde_json::json!({ "index": 0, "embedding": &payload }),
                    serde_json::json!({ "index": 0, "embedding": &payload }),
                ];
                prop_assert!(HttpEmbeddingProvider::parse_openai_batch(&data, 2).is_err());
            }

            /// Neither batch parser may panic on arbitrary JSON arrays paired
            /// with an arbitrary expected count.
            #[test]
            fn batch_parsers_never_panic_on_arbitrary_input(
                items in prop::collection::vec(arb_json(), 0..8),
                expected in 0usize..10,
            ) {
                // Both calls must return (Ok or Err) without panicking.
                let _ = HttpEmbeddingProvider::parse_openai_batch(&items, expected);
                let _ = HttpEmbeddingProvider::parse_ollama_batch(&items, expected);
            }
        }
    }
}
