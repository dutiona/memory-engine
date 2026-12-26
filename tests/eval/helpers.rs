//! Shared test infrastructure for the evaluation harness.
//!
//! Self-contained — does NOT deduplicate helpers in other test files
//! (e.g., `ann_recall_test.rs` uses intentionally different embedder variants).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock};

use memory_engine::EmbeddingFingerprint;
use memory_engine::PrunePolicy;
use memory_engine::engine::MemoryEngine;
use memory_engine::error::Result;
use memory_engine::traits::{
    ConflictArbiter, CrudDecision, EmbeddingProvider, PersistenceClassifier, SummarizableContent,
    SummaryGenerator,
};
use memory_engine::types::{AddFactOptions, AddFactRequest, ClassifierInput, Fact, FactType};
use memory_engine::types::{Duration, Timestamp};

use crate::corpus::{CorpusDefinition, golden_corpus};

/// Embedding dimension used across all eval tests.
pub const DIM: usize = 128;

// ---------------------------------------------------------------------------
// TestEmbedder — blake3-based deterministic embeddings
// ---------------------------------------------------------------------------

/// Deterministic embedder using blake3 hash → normalized vector.
///
/// Produces varied but reproducible embeddings: same text always yields
/// the same vector, different texts yield different (pseudo-random) vectors.
/// No semantic understanding — FTS5 carries retrieval quality.
pub struct TestEmbedder;

impl EmbeddingProvider for TestEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let hash = blake3::hash(text.as_bytes());
        let bytes = hash.as_bytes();
        let mut embedding = vec![0.0_f32; DIM];
        for (i, val) in embedding.iter_mut().enumerate() {
            let byte = bytes[i % 32];
            *val = (f32::from(byte) - 128.0) / 128.0;
        }
        // Normalize to unit vector
        let norm: f32 = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for val in &mut embedding {
                *val /= norm;
            }
        }
        Ok(embedding)
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", DIM)
    }
}

// ---------------------------------------------------------------------------
// FixtureEmbedder — frozen real-model vectors for the golden corpus
// ---------------------------------------------------------------------------

/// The golden corpus's frozen Qwen3-Embedding-0.6B vectors, written by
/// `crates/memory-engine-embed/tests/golden_vectors.rs` (its module doc has the command).
/// Loaded once; the load refuses a file whose shape or texts differ from the committed corpus,
/// so the fixture can hold nothing but the fingerprint, the instruction and the corpus texts.
pub static FIXTURE: LazyLock<Arc<FixtureEmbedder>> = LazyLock::new(|| {
    Arc::new(FixtureEmbedder::load(
        include_str!("fixtures/golden_vectors.jsonl"),
        &golden_corpus(),
    ))
});

/// Looks each text up in the frozen fixture: a fact through `embed`, a query through `embed_query`.
pub struct FixtureEmbedder {
    model: String,
    dim: usize,
    facts: HashMap<String, Vec<f32>>,
    queries: HashMap<String, Vec<f32>>,
}

const REGENERATE: &str = "cargo test -p memory-engine-embed --test golden_vectors -- --ignored regenerate_golden_vectors \
     (see crates/memory-engine-embed/tests/golden_vectors.rs)";

/// Panics unless `value` is an object with exactly `keys`.
fn assert_keys(value: &serde_json::Value, keys: &[&str], what: &str) {
    let found: BTreeSet<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("{what} is not an object"))
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(found, keys.iter().copied().collect(), "{what} keys");
}

impl FixtureEmbedder {
    fn load(jsonl: &str, corpus: &CorpusDefinition) -> Self {
        let mut lines = jsonl.lines();
        let header: serde_json::Value =
            serde_json::from_str(lines.next().expect("fixture header")).expect("header is JSON");
        assert_keys(
            &header,
            &["fingerprint", "query_instruction"],
            "fixture header",
        );
        let fingerprint = &header["fingerprint"];
        assert_keys(
            fingerprint,
            &[
                "dim",
                "element_type",
                "matryoshka_base_dim",
                "model",
                "provider",
                "served",
            ],
            "fixture fingerprint",
        );
        assert_keys(
            &fingerprint["served"],
            &[
                "artifact_sha256",
                "max_input_tokens",
                "normalization",
                "pooling",
            ],
            "fixture served artifact",
        );
        assert_eq!(fingerprint["model"], "Qwen/Qwen3-Embedding-0.6B");
        let dim = usize::try_from(fingerprint["dim"].as_u64().expect("dim")).expect("dim fits");
        assert_eq!(dim, 1024, "the deployed dimension");

        let (mut facts, mut queries) = (HashMap::new(), HashMap::new());
        for line in lines {
            let record: serde_json::Value = serde_json::from_str(line).expect("record is JSON");
            assert_keys(&record, &["kind", "text", "vector"], "fixture record");
            let text = record["text"].as_str().expect("text").to_owned();
            let vector: Vec<f32> =
                serde_json::from_value(record["vector"].clone()).expect("vector");
            assert_eq!(vector.len(), dim, "vector of {text:?}");
            let map = match record["kind"].as_str() {
                Some("fact") => &mut facts,
                Some("query") => &mut queries,
                other => panic!("record kind {other:?}"),
            };
            assert!(map.insert(text.clone(), vector).is_none(), "{text:?} twice");
        }
        let expected = |texts: Vec<&str>| {
            texts
                .into_iter()
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        };
        let fact_texts = expected(corpus.facts.iter().map(|f| f.content).collect());
        let query_texts = expected(corpus.queries.iter().map(|q| q.text).collect());
        assert_eq!(
            facts.keys().cloned().collect::<BTreeSet<_>>(),
            fact_texts,
            "fixture facts differ from the corpus: regenerate with {REGENERATE}"
        );
        assert_eq!(
            queries.keys().cloned().collect::<BTreeSet<_>>(),
            query_texts,
            "fixture queries differ from the corpus: regenerate with {REGENERATE}"
        );
        Self {
            model: fingerprint["model"].as_str().expect("model").to_owned(),
            dim,
            facts,
            queries,
        }
    }

    pub const fn dim(&self) -> usize {
        self.dim
    }

    fn lookup<'a>(map: &'a HashMap<String, Vec<f32>>, text: &str) -> &'a Vec<f32> {
        map.get(text).unwrap_or_else(|| {
            panic!("{text:?} is not in the fixture: regenerate with {REGENERATE}")
        })
    }
}

impl EmbeddingProvider for FixtureEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        Ok(Self::lookup(&self.facts, text).clone())
    }
    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        Ok(Self::lookup(&self.queries, text).clone())
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new(self.model.clone(), "fixture", self.dim)
    }
}

// ---------------------------------------------------------------------------
// MockSummaryGenerator — deterministic summarization
// ---------------------------------------------------------------------------

/// Mock summarizer: joins fact content with "; ". Summary embedding is performed
/// by the [`TestEmbedder`] injected separately into consolidation (issue #116).
pub struct MockSummaryGenerator;

impl SummaryGenerator for MockSummaryGenerator {
    fn summarize(&self, items: &[SummarizableContent<'_>]) -> Result<String> {
        Ok(items.iter().map(|i| i.text).collect::<Vec<_>>().join("; "))
    }
}

// ---------------------------------------------------------------------------
// FixedArbiter — parameterized conflict resolution
// ---------------------------------------------------------------------------

/// Arbiter that always returns the same decision.
pub struct FixedArbiter {
    pub decision: CrudDecision,
}

impl ConflictArbiter for FixedArbiter {
    fn arbitrate(&self, _old: &Fact, _new: &Fact) -> Result<CrudDecision> {
        Ok(self.decision)
    }
}

// ---------------------------------------------------------------------------
// PinByType — pins facts of a specific type
// ---------------------------------------------------------------------------

/// Classifier that pins facts matching a given `FactType`.
pub struct PinByType {
    pub pinned_type: FactType,
}

impl PersistenceClassifier for PinByType {
    fn should_pin(&self, input: &ClassifierInput) -> bool {
        input.fact_type == self.pinned_type
    }
}

// ---------------------------------------------------------------------------
// CorpusBuilder — populates an engine from a corpus definition
// ---------------------------------------------------------------------------

/// Populates a `MemoryEngine` from a `CorpusDefinition`, returning the
/// mapping from corpus index to inserted fact ID.
pub struct CorpusBuilder;

impl CorpusBuilder {
    /// Insert all facts from `corpus` into `engine`. Returns a vec where
    /// `result[i]` is the fact ID for `corpus.facts[i]`. The fact at index `waiting` is stored
    /// without a vector, as one whose embedding is still queued.
    pub async fn populate(
        engine: &MemoryEngine,
        corpus: &CorpusDefinition,
        embedder: Arc<dyn EmbeddingProvider>,
        waiting: Option<usize>,
    ) -> Result<Vec<i64>> {
        let mut ids = Vec::with_capacity(corpus.facts.len());
        for (index, fact) in corpus.facts.iter().enumerate() {
            let opts = fact.opts.as_ref().map(|o| AddFactOptions {
                base_importance: o.importance,
                pinned: o.pinned,
                t_valid: o.t_valid,
                t_invalid: o.t_invalid,
                t_created: o.t_created,
                last_accessed: o.last_accessed,
                ..Default::default()
            });
            let request = AddFactRequest {
                content: fact.content.to_string(),
                fact_type: fact.fact_type,
                source_event_id: None,
                scope: fact.scope.map(String::from),
                opts,
            };
            let id = if waiting == Some(index) {
                engine.add_fact_deferred(&request).await?
            } else {
                engine.add_fact(&request, embedder.clone(), None).await?
            };
            ids.push(id);
        }
        Ok(ids)
    }
}

// ---------------------------------------------------------------------------
// Convenience helpers
// ---------------------------------------------------------------------------

/// Create an in-memory engine with the standard eval dimension.
pub fn eval_engine() -> MemoryEngine {
    MemoryEngine::builder(DIM)
        .build()
        .expect("failed to create in-memory engine")
}

/// Shorthand to add a single fact with minimal options.
pub async fn add_fact(engine: &MemoryEngine, content: &str, fact_type: FactType) -> i64 {
    engine
        .add_fact(
            &AddFactRequest {
                content: content.to_string(),
                fact_type,
                source_event_id: None,
                scope: None,
                opts: None,
            },
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            None,
        )
        .await
        .expect("add_fact failed")
}

/// Add a fact with scope.
pub async fn add_scoped_fact(
    engine: &MemoryEngine,
    content: &str,
    fact_type: FactType,
    scope: &str,
) -> i64 {
    engine
        .add_fact(
            &AddFactRequest {
                content: content.to_string(),
                fact_type,
                source_event_id: None,
                scope: Some(scope.to_string()),
                opts: None,
            },
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            None,
        )
        .await
        .expect("add_fact failed")
}

/// Add a fact with full options.
pub async fn add_fact_with_opts(
    engine: &MemoryEngine,
    content: &str,
    fact_type: FactType,
    scope: Option<&str>,
    opts: AddFactOptions,
) -> i64 {
    engine
        .add_fact(
            &AddFactRequest {
                content: content.to_string(),
                fact_type,
                source_event_id: None,
                scope: scope.map(String::from),
                opts: Some(opts),
            },
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            None,
        )
        .await
        .expect("add_fact failed")
}

/// Create a `PrunePolicy` that aggressively prunes (high threshold).
pub fn aggressive_prune_policy() -> PrunePolicy {
    PrunePolicy {
        min_importance: 0.99,
        ..Default::default()
    }
}

/// Compute the age offset: `now - days`.
pub fn days_ago(days: i64) -> Timestamp {
    Timestamp::now() - Duration::days(days)
}
