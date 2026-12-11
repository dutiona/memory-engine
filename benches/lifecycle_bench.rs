//! Criterion benchmarks for lifecycle operations (consolidate, prune, ingest).
//!
//! These benchmarks measure the core write-path primitives at various corpus
//! sizes to track performance regressions and validate scaling behavior.
//!
//! # Usage
//!
//! ```bash
//! cargo bench -- consolidation              # consolidation only
//! cargo bench -- pruning                    # prune only
//! cargo bench -- add_fact_single            # single ingest
//! cargo bench -- add_facts_batch            # batch ingest
//! cargo bench -- --save-baseline v0.1.0     # save named baseline
//! cargo bench -- --baseline v0.1.0          # compare to baseline
//! ```
//!
//! # Methodology
//!
//! - Data generation is deterministic (blake3 hash → embedding).
//! - `ConstEmbedder` mirrors `search_bench.rs` for consistency.
//! - `ConcatSummaryGenerator` joins fact content and produces a constant
//!   embedding — no LLM cost, deterministic output.
//! - `consolidate()` and `prune()` are idempotent — `iter_with_setup`
//!   creates a fresh engine per iteration to measure actual work, not no-ops.

#![allow(clippy::unwrap_used)] // test/bench code: panic-on-unwrap is the intended failure signal (#725)

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use memory_engine::EmbeddingFingerprint;
use memory_engine::PrunePolicy;
use memory_engine::engine::MemoryEngine;
use memory_engine::traits::{
    ConsolidationConfig, EmbeddingProvider, SummarizableContent, SummaryGenerator,
};
use memory_engine::types::{AddFactOptions, AddFactRequest, FactType};
use memory_engine::types::{Duration, Timestamp};

const DIM: usize = 128;

// ---------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------

/// Deterministic embedder: blake3 hash of the text projected to `dim` floats.
/// Same implementation as `search_bench.rs` for cross-benchmark consistency.
struct ConstEmbedder {
    dim: usize,
}

impl EmbeddingProvider for ConstEmbedder {
    fn embed(&self, text: &str) -> memory_engine::error::Result<Vec<f32>> {
        let hash = blake3::hash(text.as_bytes());
        let bytes = hash.as_bytes();
        let embedding: Vec<f32> = (0..self.dim)
            .map(|i| {
                let byte = bytes[i % 32];
                (f32::from(byte) / 255.0).mul_add(2.0, -1.0)
            })
            .collect();
        Ok(embedding)
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", self.dim)
    }
}

/// Trivial summary generator: concatenates fact content.
/// Produces deterministic text without any LLM dependency. Summary embedding is
/// performed by the [`ConstEmbedder`] injected into consolidation (issue #116).
struct ConcatSummaryGenerator;

impl SummaryGenerator for ConcatSummaryGenerator {
    fn summarize(&self, items: &[SummarizableContent<'_>]) -> memory_engine::error::Result<String> {
        let summary: String = items.iter().map(|i| i.text).collect::<Vec<_>>().join("; ");
        Ok(summary)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const TOPICS: [&str; 10] = [
    "Rust memory safety and ownership",
    "Python machine learning with PyTorch",
    "JavaScript web development frameworks",
    "Database query optimization techniques",
    "Distributed systems consensus protocols",
    "Neural network architecture design",
    "Kubernetes container orchestration",
    "Graph algorithms and data structures",
    "Cryptographic hash functions and security",
    "Real-time operating systems embedded",
];

/// Create a file-backed engine pre-populated with `n` facts.
/// Returns `(engine, _dir)` — the `_dir` handle keeps the tempdir alive.
/// The corpus-building `add_fact` loop is driven through `rt` (the engine API
/// is async under #631).
fn setup_engine(rt: &tokio::runtime::Runtime, n: usize) -> (MemoryEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("bench.db");
    let engine = MemoryEngine::builder(DIM)
        .path(db_path)
        .build()
        .expect("open engine");
    let embedder: std::sync::Arc<dyn EmbeddingProvider> =
        std::sync::Arc::new(ConstEmbedder { dim: DIM });

    rt.block_on(async {
        for i in 0..n {
            let topic = TOPICS[i % TOPICS.len()];
            let content = format!("{topic} — fact number {i}");
            engine
                .add_fact(
                    &AddFactRequest {
                        content,
                        fact_type: FactType::Semantic,
                        source_event_id: None,
                        scope: None,
                        opts: None,
                    },
                    embedder.clone(),
                    None,
                )
                .await
                .expect("add_fact");
        }
    });

    (engine, dir)
}

/// Create a file-backed engine with `n` old, low-importance facts that will
/// actually be expired by `prune()`. Without this, fresh high-importance facts
/// all survive and the benchmark only measures scan overhead.
fn setup_prunable_engine(
    rt: &tokio::runtime::Runtime,
    n: usize,
) -> (MemoryEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("bench.db");
    let engine = MemoryEngine::builder(DIM)
        .path(db_path)
        .build()
        .expect("open engine");
    let embedder: std::sync::Arc<dyn EmbeddingProvider> =
        std::sync::Arc::new(ConstEmbedder { dim: DIM });

    let old = Timestamp::now() - Duration::days(120);
    rt.block_on(async {
        for i in 0..n {
            let topic = TOPICS[i % TOPICS.len()];
            let content = format!("{topic} — stale fact {i}");
            engine
                .add_fact(
                    &AddFactRequest {
                        content,
                        fact_type: FactType::Episodic,
                        source_event_id: None,
                        scope: None,
                        opts: Some(AddFactOptions {
                            base_importance: Some(0.1),
                            t_created: Some(old),
                            last_accessed: Some(old),
                            ..Default::default()
                        }),
                    },
                    embedder.clone(),
                    None,
                )
                .await
                .expect("add_fact");
        }
    });

    (engine, dir)
}

fn make_requests(n: usize) -> Vec<AddFactRequest> {
    (0..n)
        .map(|i| {
            let topic = TOPICS[i % TOPICS.len()];
            AddFactRequest {
                content: format!("{topic} — batch fact {i}"),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: None,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Consolidation benchmark
// ---------------------------------------------------------------------------

fn bench_consolidation(c: &mut Criterion) {
    let mut group = c.benchmark_group("consolidation");
    let rt = tokio::runtime::Runtime::new().unwrap();

    for &size in &[100, 1_000, 5_000, 10_000, 50_000] {
        let samples = if size >= 10_000 { 10 } else { 20 };
        group.sample_size(samples);

        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, &n| {
            b.iter_with_setup(
                || setup_engine(&rt, n),
                |(engine, _dir)| {
                    let generator: std::sync::Arc<dyn SummaryGenerator> =
                        std::sync::Arc::new(ConcatSummaryGenerator);
                    let embedder: std::sync::Arc<dyn EmbeddingProvider> =
                        std::sync::Arc::new(ConstEmbedder { dim: DIM });
                    let config = ConsolidationConfig::builder()
                        .dedup_threshold(0.95)
                        .min_cluster_size(3)
                        .build();
                    rt.block_on(async {
                        engine
                            .consolidate(generator, embedder, &config)
                            .await
                            .unwrap();
                    });
                },
            );
        });
    }
    group.finish();
}

// ---------------------------------------------------------------------------
// Pruning benchmark
// ---------------------------------------------------------------------------

fn bench_pruning(c: &mut Criterion) {
    let mut group = c.benchmark_group("pruning");
    let rt = tokio::runtime::Runtime::new().unwrap();

    for &size in &[100, 1_000, 5_000, 10_000, 50_000] {
        let samples = if size >= 10_000 { 10 } else { 20 };
        group.sample_size(samples);

        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, &n| {
            b.iter_with_setup(
                || setup_prunable_engine(&rt, n),
                |(engine, _dir)| {
                    let policy = PrunePolicy {
                        min_importance: 0.3,
                        ..Default::default()
                    };
                    rt.block_on(async {
                        engine.prune(&policy).await.unwrap();
                    });
                },
            );
        });
    }
    group.finish();
}

// ---------------------------------------------------------------------------
// Single-fact ingest at various corpus sizes
// ---------------------------------------------------------------------------

fn bench_add_fact_single(c: &mut Criterion) {
    let mut group = c.benchmark_group("add_fact_single");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let embedder: std::sync::Arc<dyn EmbeddingProvider> =
        std::sync::Arc::new(ConstEmbedder { dim: DIM });

    for &corpus_size in &[0, 1_000, 10_000] {
        let samples = if corpus_size >= 10_000 { 10 } else { 20 };
        group.sample_size(samples);

        group.bench_with_input(
            BenchmarkId::new("corpus", corpus_size),
            &corpus_size,
            |b, &n| {
                b.iter_with_setup(
                    || setup_engine(&rt, n),
                    |(engine, _dir)| {
                        rt.block_on(async {
                            engine
                                .add_fact(
                                    &AddFactRequest {
                                        content: "benchmark insertion probe".to_string(),
                                        fact_type: FactType::Semantic,
                                        source_event_id: None,
                                        scope: None,
                                        opts: None,
                                    },
                                    embedder.clone(),
                                    None,
                                )
                                .await
                                .unwrap();
                        });
                    },
                );
            },
        );
    }
    group.finish();
}

// ---------------------------------------------------------------------------
// Batch ingest throughput
// ---------------------------------------------------------------------------

fn bench_add_facts_batch(c: &mut Criterion) {
    let mut group = c.benchmark_group("add_facts_batch");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let embedder: std::sync::Arc<dyn EmbeddingProvider> =
        std::sync::Arc::new(ConstEmbedder { dim: DIM });

    for &batch_size in &[10, 100, 1_000] {
        let samples = if batch_size >= 1_000 { 10 } else { 20 };
        group.sample_size(samples);

        let requests = make_requests(batch_size);

        group.bench_with_input(
            BenchmarkId::new("batch", batch_size),
            &batch_size,
            |b, _| {
                b.iter_with_setup(
                    || {
                        let dir = tempfile::tempdir().expect("tempdir");
                        let db_path = dir.path().join("bench_batch.db");
                        let engine = MemoryEngine::builder(DIM)
                            .path(db_path)
                            .build()
                            .expect("open engine");
                        (engine, dir)
                    },
                    |(engine, _dir)| {
                        rt.block_on(async {
                            engine
                                .add_facts_batch(&requests, embedder.clone(), None)
                                .await
                                .unwrap();
                        });
                    },
                );
            },
        );
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_consolidation,
    bench_pruning,
    bench_add_fact_single,
    bench_add_facts_batch
);
criterion_main!(benches);
