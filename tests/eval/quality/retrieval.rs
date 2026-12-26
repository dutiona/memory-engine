//! C1: the retrieval quality gate over the golden corpus.
//!
//! Every golden query is asked the way the MCP recall tool asks it (`crates/memory-engine-mcp/src/tools/recall.rs`,
//! lines 17 and 152-178): its words quoted and OR-ed (`recall_terms::fts_terms`, a copy pinned to recall's), at most
//! `RESULTS` results, and the engine's default "now" cutoff. Two deviations, both recorded here: scoped queries use
//! recall's `scope_exact_set` with the corpus scope while unscoped ones carry no Home set (exact-set isolation is gated
//! in `conformance/scope_isolation.rs`), and a query with `as_of_day` sets `valid_at` to its instant.
//!
//! Each mode is judged per query and on its means:
//! - `Forbidden`: a judged fact that is not valid at the query's instant (history) is among the results.
//! - `MissingEvidence`: fewer current facts of grade 2 or more (evidence) than required are among the results. Full-text needs one: a single
//!   channel cannot close every vocabulary gap (fact 13 shares no stem with Q12).
//! - `BelowGate`: a mean over the answerable queries (those with a current fact) is below its gate.
//!
//! Gates are T = floor((M - 1/N) * 100) / 100 per mode and metric, with M the mean of the honest run and N the number of
//! answerable queries: the gate tolerates one query losing its whole score, and runs are deterministic, so the margin
//! is only for intentional ranking changes. Re-derive with `cargo test -p memory-engine --all-features --test eval --
//! quality::retrieval::golden_corpus_retrieval_gate --nocapture`, which prints the means. A gate is never lowered by
//! re-derivation: a mean below its recorded M is a regression to report, and only the maintainer approves a lower gate.
//! Precision divides by k, so the best mean P@5 any retriever can reach on this corpus is 37/130 = 0.285.

use std::collections::{HashMap, HashSet};

use memory_engine::MemoryQuery;
use memory_engine::engine::MemoryEngine;
use memory_engine::redact::scrub;
use memory_engine::traits::EmbeddingProvider;

use crate::corpus::{CorpusDefinition, golden_corpus};
use crate::helpers::{CorpusBuilder, FIXTURE};
use crate::metrics::{mrr, ndcg_at_k, precision_at_k, recall_at_k};
use crate::recall_terms::fts_terms;

/// Results per query, as recall returns them (`RESULTS` in `recall.rs`).
const RESULTS: usize = 10;

/// How the gate queries, after recall's modes (the `mode` match in `recall.rs`'s `search`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Recall without an embedder: the named full-text baseline.
    FullText,
    /// Recall's normal mode: the terms and the query vector.
    Hybrid,
    /// The query vector alone. Recall runs it only for a query without a word; the gate drops the terms on purpose to
    /// measure the vector channel by itself, which hybrid's fusion can hide.
    VectorOnly,
}

impl Mode {
    const ALL: [Self; 3] = [Self::FullText, Self::Hybrid, Self::VectorOnly];
}

/// One query's ranked fact ids, and how many candidates its vector channel returned.
struct Run {
    ids: Vec<i64>,
    vector_candidates: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Metric {
    P5,
    R10,
    Mrr,
    Ndcg10,
}

#[derive(Debug, PartialEq)]
enum Failure {
    Forbidden {
        query: usize,
        fact: usize,
    },
    MissingEvidence {
        query: usize,
        found: usize,
        required: usize,
    },
    NoVectorCandidates {
        query: usize,
    },
    BelowGate {
        metric: Metric,
        mean: f64,
        gate: f64,
    },
}

/// Means over the answerable queries, or the gates they must reach.
#[derive(Debug)]
struct Means {
    p5: f64,
    r10: f64,
    mrr: f64,
    ndcg10: f64,
}

/// Measured on main 03360a4 by the commit that set them: M = { p5: 0.2538, r10: 0.9615, mrr: 1.0000, ndcg10: 0.9740 },
/// N = 26.
const FULL_TEXT_GATES: Means = Means {
    p5: 0.21,
    r10: 0.92,
    mrr: 0.96,
    ndcg10: 0.93,
};

/// Measured on main 03360a4 by the commit that set them: M = { p5: 0.2692, r10: 1.0000, mrr: 1.0000, ndcg10: 0.9858 },
/// N = 26.
const HYBRID_GATES: Means = Means {
    p5: 0.23,
    r10: 0.96,
    mrr: 0.96,
    ndcg10: 0.94,
};

/// Measured on main 03360a4 by the commit that set them: M = { p5: 0.2769, r10: 1.0000, mrr: 1.0000, ndcg10: 0.9874 },
/// N = 26.
const VECTOR_ONLY_GATES: Means = Means {
    p5: 0.23,
    r10: 0.96,
    mrr: 0.96,
    ndcg10: 0.94,
};

const fn gates(mode: Mode) -> &'static Means {
    match mode {
        Mode::FullText => &FULL_TEXT_GATES,
        Mode::Hybrid => &HYBRID_GATES,
        Mode::VectorOnly => &VECTOR_ONLY_GATES,
    }
}

/// An in-memory engine holding `corpus` embedded with the frozen vectors, but for the fact at index `waiting`, which has
/// no vector yet, and the engine id of each corpus fact.
async fn populated(corpus: &CorpusDefinition, waiting: Option<usize>) -> (MemoryEngine, Vec<i64>) {
    let engine = MemoryEngine::builder(FIXTURE.dim())
        .build()
        .expect("failed to create in-memory engine");
    let fact_ids = CorpusBuilder::populate(&engine, corpus, FIXTURE.clone(), waiting)
        .await
        .expect("populate failed");
    (engine, fact_ids)
}

/// `corpus` with every fact's validity bounds removed: what a retriever that ignores valid time sees.
fn strip_validity(corpus: &CorpusDefinition) -> CorpusDefinition {
    let facts = corpus
        .facts
        .iter()
        .cloned()
        .map(|mut fact| {
            if let Some(opts) = &mut fact.opts {
                opts.t_valid = None;
                opts.t_invalid = None;
            }
            fact
        })
        .collect();
    CorpusDefinition {
        epoch: corpus.epoch,
        facts,
        queries: corpus.queries.clone(),
    }
}

/// A query's frozen vector.
fn frozen(text: &str) -> Vec<f32> {
    FIXTURE.embed_query(text).expect("frozen query vector")
}

/// A query's frozen vector, negated: cos(-q, d) = -cos(q, d) reverses the vector channel's order.
fn negated(text: &str) -> Vec<f32> {
    frozen(text).into_iter().map(|x| -x).collect()
}

/// Ask every corpus query the way recall asks it, in `mode`, with `query_vector` for the vector modes.
async fn retrieve(
    engine: &MemoryEngine,
    corpus: &CorpusDefinition,
    mode: Mode,
    query_vector: fn(&str) -> Vec<f32>,
) -> Vec<Run> {
    let mut runs = Vec::with_capacity(corpus.queries.len());
    for query in &corpus.queries {
        let mut mq = MemoryQuery::new().limit(RESULTS);
        if mode != Mode::VectorOnly {
            mq = mq.text(fts_terms(query.text).expect("every golden query has a word"));
        }
        if mode != Mode::FullText {
            mq = mq.embedding(query_vector(query.text));
        }
        if let Some(scope) = query.scope {
            mq = mq.scope_exact_set([scope]);
        }
        if query.as_of_day.is_some() {
            mq = mq.valid_at(corpus.instant(query));
        }
        let response = engine.execute_query(&mq).await.expect("query failed");
        runs.push(Run {
            ids: response.results.iter().map(|r| r.fact.id).collect(),
            vector_candidates: response.diagnostics.vector_candidates,
        });
    }
    runs
}

/// Judge `runs` (one per corpus query, from engine ids `fact_ids`) against the corpus and `mode`'s gates. Prints the
/// means.
fn verdict(corpus: &CorpusDefinition, fact_ids: &[i64], mode: Mode, runs: &[Run]) -> Vec<Failure> {
    let gates = gates(mode);
    let mut failures = Vec::new();
    let mut sums = Means {
        p5: 0.0,
        r10: 0.0,
        mrr: 0.0,
        ndcg10: 0.0,
    };
    let mut answerable = 0_u32;
    for (qi, (query, run)) in corpus.queries.iter().zip(runs).enumerate() {
        let top = &run.ids[..run.ids.len().min(RESULTS)];
        let mut current = HashSet::new();
        let mut grades = HashMap::new();
        for &(idx, grade) in query.relevance {
            if corpus.is_current(query, idx) {
                current.insert(fact_ids[idx]);
                grades.insert(fact_ids[idx], grade);
            } else if top.contains(&fact_ids[idx]) {
                failures.push(Failure::Forbidden {
                    query: qi,
                    fact: idx,
                });
            }
        }
        let required = match mode {
            Mode::Hybrid => query.min_evidence,
            Mode::FullText | Mode::VectorOnly => query.min_evidence.min(1),
        };
        let found = top
            .iter()
            .filter(|id| grades.get(id).is_some_and(|&grade| grade >= 2))
            .count();
        if found < required {
            failures.push(Failure::MissingEvidence {
                query: qi,
                found,
                required,
            });
        }
        if current.is_empty() {
            continue;
        }
        if mode != Mode::FullText && run.vector_candidates == 0 {
            failures.push(Failure::NoVectorCandidates { query: qi });
        }
        answerable += 1;
        sums.p5 += precision_at_k(top, &current, 5);
        sums.r10 += recall_at_k(top, &current, 10);
        sums.mrr += mrr(top, &current);
        sums.ndcg10 += ndcg_at_k(top, &grades, 10);
    }
    let n = f64::from(answerable);
    let means = Means {
        p5: sums.p5 / n,
        r10: sums.r10 / n,
        mrr: sums.mrr / n,
        ndcg10: sums.ndcg10 / n,
    };
    eprintln!("{mode:?}: N = {answerable}, {means:?}");
    for (metric, mean, gate) in [
        (Metric::P5, means.p5, gates.p5),
        (Metric::R10, means.r10, gates.r10),
        (Metric::Mrr, means.mrr, gates.mrr),
        (Metric::Ndcg10, means.ndcg10, gates.ndcg10),
    ] {
        if mean < gate {
            failures.push(Failure::BelowGate { metric, mean, gate });
        }
    }
    failures
}

/// `failures`, one per line, each per-query failure with its query's description.
fn explain(corpus: &CorpusDefinition, failures: &[Failure]) -> String {
    failures
        .iter()
        .map(|failure| match failure {
            Failure::Forbidden { query, .. }
            | Failure::MissingEvidence { query, .. }
            | Failure::NoVectorCandidates { query } => {
                format!(
                    "Q{query} ({}): {failure:?}",
                    corpus.queries[*query].description
                )
            }
            Failure::BelowGate { .. } => format!("{failure:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn golden_corpus_retrieval_gate() {
    let corpus = golden_corpus();
    let (engine, fact_ids) = populated(&corpus, None).await;
    for mode in Mode::ALL {
        let runs = retrieve(&engine, &corpus, mode, frozen).await;
        let failures = verdict(&corpus, &fact_ids, mode, &runs);
        assert!(
            failures.is_empty(),
            "{mode:?}:\n{}",
            explain(&corpus, &failures)
        );
    }
}

/// The hybrid gate holds while each query's best fact, its first highest-graded current one, waits for its vector (#1240).
///
/// The best full-text match without a vector ranks first (`fuse_and_fetch` in `me-query`). Measured on main 4bf17f2, N = 26:
/// - plain RRF (k = 60): { p5: 0.2231, r10: 1.0000, mrr: 0.5898, ndcg10: 0.6211 }, below three gates;
/// - with the rule: { p5: 0.2615, r10: 1.0000, mrr: 1.0000, ndcg10: 0.9721 }.
///
/// With no fact waiting, both give the means recorded at `HYBRID_GATES`. The other fusions compared: #1298.
#[tokio::test]
async fn the_gate_holds_while_each_querys_best_fact_waits() {
    let corpus = golden_corpus();
    let (engine, fact_ids) = populated(&corpus, None).await;
    let mut runs = retrieve(&engine, &corpus, Mode::Hybrid, frozen).await;
    for (qi, query) in corpus.queries.iter().enumerate() {
        let best = query
            .relevance
            .iter()
            .filter(|&&(idx, _)| corpus.is_current(query, idx))
            .min_by_key(|&&(_, grade)| std::cmp::Reverse(grade));
        let Some(&(best, _)) = best else {
            continue;
        };
        let (engine, ids) = populated(&corpus, Some(best)).await;
        assert_eq!(ids, fact_ids, "one id per corpus fact in every engine");
        let mut waiting = retrieve(&engine, &corpus, Mode::Hybrid, frozen).await;
        runs[qi] = waiting.swap_remove(qi);
    }
    let failures = verdict(&corpus, &fact_ids, Mode::Hybrid, &runs);
    assert!(failures.is_empty(), "{}", explain(&corpus, &failures));
}

/// A retriever that ignores validity returns what the engine returns for the corpus stripped of its validity
/// bounds: valid time is judged after fusion, when candidates are read back, so stripping it changes nothing else.
#[tokio::test]
async fn gate_fails_when_the_temporal_filter_is_disabled() {
    let corpus = golden_corpus();
    let blind = strip_validity(&corpus);
    let (engine, fact_ids) = populated(&corpus, None).await;
    let (blind_engine, blind_ids) = populated(&blind, None).await;
    for mode in Mode::ALL {
        let runs = retrieve(&engine, &corpus, mode, frozen).await;
        let honest = verdict(&corpus, &fact_ids, mode, &runs);
        assert!(
            honest.is_empty(),
            "{mode:?}: the honest run must pass:\n{}",
            explain(&corpus, &honest)
        );

        let runs = retrieve(&blind_engine, &blind, mode, frozen).await;
        let failures = verdict(&corpus, &blind_ids, mode, &runs);
        for query in [2, 25, 26, 27, 28] {
            assert!(
                failures
                    .iter()
                    .any(|f| matches!(f, Failure::Forbidden { query: q, .. } if *q == query)),
                "{mode:?}: Q{query} must return its historical fact when validity is ignored: {failures:#?}"
            );
        }
    }
}

/// The judgments the gate relies on hold for every query: indices exist, the texts are what recall would search
/// (`scrub` leaves them unchanged), an answerable query asks for evidence it can find, and a no-answer query names the
/// expired or future fact it must not return.
#[test]
fn golden_judgments_are_well_formed() {
    let corpus = golden_corpus();
    let texts = corpus
        .facts
        .iter()
        .map(|f| f.content)
        .chain(corpus.queries.iter().map(|q| q.text));
    for text in texts {
        assert_eq!(scrub(text).unwrap(), text, "scrub rewrites {text:?}");
    }
    for (qi, query) in corpus.queries.iter().enumerate() {
        let current: Vec<_> = query
            .relevance
            .iter()
            .filter(|&&(idx, _)| {
                assert!(idx < corpus.facts.len(), "Q{qi} judges missing fact {idx}");
                corpus.is_current(query, idx)
            })
            .collect();
        let evidence = current.iter().filter(|&&&(_, grade)| grade >= 2).count();
        assert!(
            query.min_evidence <= evidence,
            "Q{qi} asks for {} pieces of evidence, has {evidence}",
            query.min_evidence
        );
        assert_eq!(
            query.min_evidence == 0,
            current.is_empty(),
            "Q{qi}: min_evidence is 0 exactly when nothing judged is current"
        );
        if current.is_empty() {
            assert!(
                !query.relevance.is_empty(),
                "Q{qi} is a no-answer query that forbids nothing"
            );
        }
    }
}

/// A retriever that returns only its first result: the strongest such retriever keeps the honest rank 1.
#[tokio::test]
async fn gate_fails_when_results_are_truncated_to_rank_one() {
    let corpus = golden_corpus();
    let (engine, fact_ids) = populated(&corpus, None).await;
    let mut runs = retrieve(&engine, &corpus, Mode::Hybrid, frozen).await;
    let honest = verdict(&corpus, &fact_ids, Mode::Hybrid, &runs);
    assert!(
        honest.is_empty(),
        "the honest run must pass:\n{}",
        explain(&corpus, &honest)
    );

    for run in &mut runs {
        run.ids.truncate(1);
    }
    let failures = verdict(&corpus, &fact_ids, Mode::Hybrid, &runs);
    for query in [4, 8, 12, 15] {
        assert!(
            failures
                .iter()
                .any(|f| matches!(f, Failure::MissingEvidence { query: q, .. } if *q == query)),
            "Q{query} needs two or more facts and must miss evidence at rank 1:\n{}",
            explain(&corpus, &failures)
        );
    }
    assert!(
        !failures
            .iter()
            .any(|f| matches!(f, Failure::Forbidden { .. })),
        "truncation returns nothing the honest run did not:\n{}",
        explain(&corpus, &failures)
    );
}

/// Negating the query vector reverses the brute-force cosine order exactly: the in-memory engine has no search
/// configuration, so it never builds an approximate index.
#[tokio::test]
async fn gate_fails_when_vector_order_is_reversed() {
    let corpus = golden_corpus();
    let (engine, fact_ids) = populated(&corpus, None).await;
    let runs = retrieve(&engine, &corpus, Mode::VectorOnly, frozen).await;
    let honest = verdict(&corpus, &fact_ids, Mode::VectorOnly, &runs);
    assert!(
        honest.is_empty(),
        "the honest run must pass:\n{}",
        explain(&corpus, &honest)
    );

    let runs = retrieve(&engine, &corpus, Mode::VectorOnly, negated).await;
    let failures = verdict(&corpus, &fact_ids, Mode::VectorOnly, &runs);
    assert!(
        failures.iter().any(|f| matches!(
            f,
            Failure::BelowGate {
                metric: Metric::Mrr,
                ..
            }
        )),
        "reversed vector order must fail the MRR gate:\n{}",
        explain(&corpus, &failures)
    );
    assert!(
        !failures
            .iter()
            .any(|f| matches!(f, Failure::NoVectorCandidates { .. })),
        "the reversed channel must still answer, or this mutation no longer tests ranking (a vector floor, \
         #1241, would empty it: re-express the mutation):\n{}",
        explain(&corpus, &failures)
    );

    let runs = retrieve(&engine, &corpus, Mode::Hybrid, negated).await;
    let hybrid = verdict(&corpus, &fact_ids, Mode::Hybrid, &runs);
    eprintln!(
        "Hybrid under reversed vectors:\n{}",
        explain(&corpus, &hybrid)
    );
}

/// Evidence is a current fact of grade 2 or more: a marginal fact answers nothing. Engine-free: each query gets its
/// current facts in grade order, ids equal to corpus indices, except Q5, which returns only its marginal fact 27.
#[test]
fn marginal_facts_are_not_evidence() {
    let corpus = golden_corpus();
    let fact_ids: Vec<i64> = (0..corpus.facts.len())
        .map(|i| i64::try_from(i).unwrap())
        .collect();
    let runs: Vec<Run> = corpus
        .queries
        .iter()
        .enumerate()
        .map(|(qi, query)| {
            let mut judged: Vec<_> = query
                .relevance
                .iter()
                .filter(|&&(idx, _)| corpus.is_current(query, idx))
                .collect();
            judged.sort_by_key(|&&(_, grade)| std::cmp::Reverse(grade));
            let ids = if qi == 5 {
                vec![27]
            } else {
                judged.iter().map(|&&(idx, _)| fact_ids[idx]).collect()
            };
            Run {
                ids,
                vector_candidates: 1,
            }
        })
        .collect();
    for mode in Mode::ALL {
        let failures = verdict(&corpus, &fact_ids, mode, &runs);
        assert!(
            failures
                .iter()
                .any(|f| matches!(f, Failure::MissingEvidence { query: 5, .. })),
            "{mode:?}: Q5 surfaced only a marginal fact:\n{}",
            explain(&corpus, &failures)
        );
    }
}
