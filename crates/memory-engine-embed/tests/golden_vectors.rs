//! Golden-vector fixture generator for the evaluation harness.
//!
//! Writes `tests/eval/fixtures/golden_vectors.jsonl`: a fingerprint/query-instruction
//! header line, then one line per golden-corpus fact and one line per distinct query,
//! each embedding fetched from the **deployed** Qwen model over an OpenAI-compatible
//! `/v1/embeddings` endpoint. The endpoint and API key are read from the environment and
//! are never written into the file.
//!
//! **The test is `#[ignore]`d** — it needs a live endpoint and is never run by the
//! ordinary suite. Rerun it after any change to a corpus fact's content or a query text,
//! after a change of model, or after a change of the query instruction. The env values
//! come from the deployed server's `[embedding]` table:
//!
//! ```bash
//! QWEN_ENDPOINT=<deployed endpoint> \
//! QWEN_ARTIFACT_SHA256=<[embedding].artifact_sha256> \
//! QWEN_POOLING=<pooling> \
//! QWEN_NORMALIZATION=<normalization> \
//! QWEN_MAX_INPUT_TOKENS=<max_input_tokens> \
//! cargo test -p memory-engine-embed --test golden_vectors -- --ignored regenerate_golden_vectors
//! ```
//!
//! `QWEN_API_KEY` is optional (set it only when the endpoint requires one).
#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use memory_engine::ServedArtifact;
use memory_engine::traits::EmbeddingProvider;
use memory_engine_embed::HttpEmbeddingProvider;

#[allow(dead_code)]
#[path = "../../../tests/eval/corpus.rs"]
mod corpus;

const NATIVE_DIM: usize = 1024;
const MODEL: &str = "Qwen/Qwen3-Embedding-0.6B";
const PROVIDER: &str = "llama.cpp";
const FIXTURE_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/eval/fixtures/golden_vectors.jsonl"
);

/// Read a required env var; panic with a pointer to this file's module doc when unset or empty.
fn required(name: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => panic!("{name} must be set: see this file's module doc"),
    }
}

/// Embed the whole golden corpus against the live endpoint and write the JSONL fixture.
#[test]
#[ignore = "requires a live Qwen embedding endpoint; run with --ignored (see module docs)"]
fn regenerate_golden_vectors() {
    let served = ServedArtifact::from_parts(
        Some(required("QWEN_ARTIFACT_SHA256")),
        Some(required("QWEN_POOLING")),
        Some(required("QWEN_NORMALIZATION")),
        Some(
            required("QWEN_MAX_INPUT_TOKENS")
                .parse()
                .expect("QWEN_MAX_INPUT_TOKENS must be a usize"),
        ),
    )
    .expect("ServedArtifact::from_parts rejects an invalid declaration")
    .expect("all four served-artifact parts set");

    let provider = HttpEmbeddingProvider::new(
        required("QWEN_ENDPOINT"),
        MODEL.into(),
        PROVIDER.into(),
        std::env::var("QWEN_API_KEY").ok().filter(|k| !k.is_empty()),
        NATIVE_DIM,
        60,
    )
    .expect("build provider")
    .with_served_artifact(served);
    // Default query instruction kept (ADR 0015 §6): no `with_query_instruction` here.

    let corpus = corpus::golden_corpus();

    let mut out = String::new();
    out.push_str(
        &serde_json::to_string(&serde_json::json!({
            "fingerprint": provider.fingerprint(),
            "query_instruction": HttpEmbeddingProvider::DEFAULT_QUERY_INSTRUCTION,
        }))
        .expect("serialize fingerprint line"),
    );
    out.push('\n');

    let mut seen_facts: Vec<&str> = Vec::new();
    for fact in &corpus.facts {
        if seen_facts.contains(&fact.content) {
            continue; // one vector per distinct text, as for the queries below.
        }
        seen_facts.push(fact.content);
        let vector = provider.embed(fact.content).expect("embed fact");
        assert_eq!(vector.len(), NATIVE_DIM, "fact dim: {:?}", fact.content);
        out.push_str(
            &serde_json::to_string(&serde_json::json!({
                "kind": "fact",
                "text": fact.content,
                "vector": vector,
            }))
            .expect("serialize fact line"),
        );
        out.push('\n');
    }

    let mut seen: Vec<&str> = Vec::new();
    for query in &corpus.queries {
        if seen.contains(&query.text) {
            continue; // Q2 and Q25 share a text: emit it once.
        }
        seen.push(query.text);
        let vector = provider.embed_query(query.text).expect("embed query");
        assert_eq!(vector.len(), NATIVE_DIM, "query dim: {:?}", query.text);
        out.push_str(
            &serde_json::to_string(&serde_json::json!({
                "kind": "query",
                "text": query.text,
                "vector": vector,
            }))
            .expect("serialize query line"),
        );
        out.push('\n');
    }

    std::fs::create_dir_all(
        FIXTURE_PATH
            .rsplit_once('/')
            .expect("fixture path has a directory")
            .0,
    )
    .expect("create fixtures dir");
    std::fs::write(FIXTURE_PATH, out).expect("write golden_vectors.jsonl");
}

/// The committed fixture was embedded with the query instruction every provider applies by default. The
/// embedding fingerprint leaves the instruction out, so only this check notices when the two part ways.
#[test]
fn golden_vectors_use_the_default_query_instruction() {
    let fixture = include_str!("../../../tests/eval/fixtures/golden_vectors.jsonl");
    let header: serde_json::Value =
        serde_json::from_str(fixture.lines().next().expect("a header line"))
            .expect("header is JSON");
    assert_eq!(
        header["query_instruction"],
        HttpEmbeddingProvider::DEFAULT_QUERY_INSTRUCTION,
        "re-run regenerate_golden_vectors: the default query instruction changed"
    );
}
