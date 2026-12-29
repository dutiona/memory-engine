//! HTTP embedding provider for `memory-engine`.
//!
//! Implements [`memory_engine::traits::EmbeddingProvider`] by calling an
//! OpenAI-compatible `/v1/embeddings` endpoint (`OpenAI`, Ollama, and any
//! compatible server).
//!
//! # Quick start
//!
//! ```no_run
//! use memory_engine_embed::HttpEmbeddingProvider;
//!
//! let provider = HttpEmbeddingProvider::new(
//!     "http://localhost:11434/v1/embeddings".to_string(),
//!     "nomic-embed-text".to_string(),
//!     "ollama".to_string(),   // serving backend (operator-declared)
//!     None,   // no API key needed for local Ollama
//!     768,    // expected embedding dimension
//!     30,     // HTTP timeout in seconds
//! )
//! .expect("failed to build HTTP client")
//! // nomic is symmetric: opt out of ME's default query instruction (ADR 0015 §6).
//! .with_query_instruction("");
//! ```
//!
//! # In async code
//!
//! The client is a blocking one, because [`EmbeddingProvider`](memory_engine::traits::EmbeddingProvider)
//! is not async. Build it and call it on a thread that may block, such as one of
//! `tokio::task::spawn_blocking`, never directly in an async function: there a debug build panics
//! (`Cannot drop a runtime in a context where blocking is not allowed`), and a release build holds
//! the thread up, with every task that waits for it, until the server answers. The provider cannot
//! refuse such a call, since it cannot tell it from one on a blocking thread. Drop its last owner on
//! such a thread too: the drop waits for the client's own thread to end. A `MemoryEngine` takes care
//! of its own calls: this is for those your program makes.
//!
//! ```
//! use std::sync::Arc;
//!
//! use memory_engine::traits::EmbeddingProvider;
//! use memory_engine_embed::HttpEmbeddingProvider;
//! use tokio::task::spawn_blocking;
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let server = wiremock::MockServer::start().await;
//! # let answer = serde_json::json!({ "data": [{ "embedding": [0.1, 0.2, 0.3, 0.4] }] });
//! # wiremock::Mock::given(wiremock::matchers::method("POST"))
//! #     .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(answer))
//! #     .mount(&server)
//! #     .await;
//! # let url = format!("{}/v1/embeddings", server.uri());
//! // `url` is the server's, such as "http://localhost:11434/v1/embeddings".to_string()
//! let provider = spawn_blocking(move || {
//!     HttpEmbeddingProvider::new(url, "a-model".into(), "ollama".into(), None, 4, 30)
//! })
//! .await??;
//! let provider = Arc::new(provider);
//!
//! let shared = Arc::clone(&provider);
//! let vector = spawn_blocking(move || shared.embed("a text")).await??;
//! assert_eq!(vector.len(), 4);
//!
//! spawn_blocking(move || drop(provider)).await?;
//! # Ok(())
//! # }
//! ```

//! This crate also provides [`HttpDeltaProposer`], an HTTP
//! [`memory_engine::traits::DeltaProposer`] for the pluggable consolidation backend
//! (#554), driving an Ollama `/api/generate` endpoint to propose fact merges.

// Panic-safety gate (#725): `unwrap_used = "deny"` forbids `.unwrap()` in production
// paths, where a panic aborts the *consumer's* process. This crate's own `#[cfg(test)]`
// unit tests are exempt: a panic there is the intended failure signal.
#![cfg_attr(test, allow(clippy::unwrap_used))]

mod chunk;
mod failover;
mod http;
mod key_file;
mod proposer;

pub use http::HttpEmbeddingProvider;
pub use key_file::read_api_key_file;
pub use proposer::{HttpDeltaProposer, ProposerStats};

/// Fuzz-only seam (`--cfg fuzzing`, set only by `cargo fuzz`).
///
/// Re-exports the otherwise-private batch response parsers so cargo-fuzz targets
/// can drive them directly. Compiles to nothing on a normal build, so it adds no
/// public API to the shipped crate. See [`http::fuzz_seam`].
#[cfg(fuzzing)]
#[doc(hidden)]
pub use http::fuzz_seam;
