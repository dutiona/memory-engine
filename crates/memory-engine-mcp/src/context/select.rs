//! What the session-start block may show (#1203): the one rule behind both the retrieval seed and
//! the block, and the log of its decisions.
//!
//! Capture keeps every final message and compaction summary, and `recall` finds them (ADR-0020
//! section 6). A session start has no prompt and a 9,000-byte budget, so it injects only memories
//! that plausibly carry a fact: every remembered memory, a final message of at least [`MIN_WORDS`]
//! distinct words, never a compaction summary. The floor is a heuristic, not a fact detector.
//!
//! A retrieved memory is offered only on evidence of relevance to the seed (#1241): in a read
//! that ran its vector search, a cosine at or above [`VECTOR_FLOOR`], or a full-text match for a
//! memory whose embedding was still to come; in a read without a vector, a full-text match. The
//! full-text query ORs every word of the seed, so in a vector read a lexical match alone is no
//! evidence. The seed's own memories and a listing are exempt.
//!
//! A message the asking session said itself is not shown to it (#1382), though it may seed the
//! search: after a compaction or a resume, the session's context already holds it. The searches of
//! such a start leave those messages out before they rank; this rule takes what still comes.
//!
//! A session without a project is offered no final message at all (#1426), and no session an imported
//! note (#1431): the store leaves them out of its searches and its seed.
//!
//! Memories of one Home whose text is the same after whitespace and case folding take one place
//! (#1246): the log names the one that stands for each of the others.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use memory_engine::types::nightly::folded;
use memory_engine::types::search::SearchResult;
use memory_engine::types::{Fact, IMPORT_SOURCES, MemoryKind, MetadataPredicate};
use serde_json::{Value, json};

use crate::home::is_bucket;
use crate::tools::recall::{results_log, words};

/// The distinct words below which a final message carries no fact ("ok", "Done.", "All tests pass.").
pub(super) const MIN_WORDS: usize = 4;

/// The cosine at or above which a vector read counts a memory as relevant to the seed: policy
/// [`EVIDENCE_POLICY`], judged on a sample of the live store's recall log and provisional until
/// the gate is repaired (#1238). It belongs to one embedding model and query instruction.
pub(super) const VECTOR_FLOOR: f64 = 0.50;
// -1 would be no floor at all; the tests rely on a cosine of -1 being below it.
const _: () = assert!(VECTOR_FLOOR > -1.0 && VECTOR_FLOOR <= 1.0);

/// The version of the evidence rule and its floor, recorded in each injection's settings.
pub(super) const EVIDENCE_POLICY: u32 = 1;

/// What a read ran, which decides what counts as evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadKind {
    /// The vector search ran and was fused.
    Vector,
    /// Full text alone: no vector, or the deadline cut it.
    FullText,
    /// Neither text nor a vector: a listing by importance.
    Listing,
}

/// What a candidate's evidence is judged against.
pub(super) struct Evidence<'e> {
    pub read: ReadKind,
    /// The seed's memories: exempt, as the recency lane.
    pub seed: &'e [i64],
    /// The candidates whose embedding was still to come when they were read (not refused).
    pub waiting: &'e HashSet<i64>,
}

/// What a session may be shown: every memory but what it said itself, which its summary or its
/// restored conversation already holds (#1382). A capture names its session, on whatever machine
/// the session goes on; what `remember` stores names none.
pub(super) fn not_said_by(session: &str) -> MetadataPredicate {
    MetadataPredicate::KeyNotEquals("session_id".into(), json!(session))
}

/// Why the block may not show this memory to any session, or `None` when it may.
pub(super) fn left_out(fact: &Fact) -> Option<&'static str> {
    match MemoryKind::of(fact) {
        MemoryKind::CompactionSummary => Some("compaction summary"),
        MemoryKind::FinalMessage if words(&fact.content).take(MIN_WORDS).count() < MIN_WORDS => {
            Some("below floor")
        }
        MemoryKind::FinalMessage | MemoryKind::Remembered => None,
    }
}

/// What the store leaves out before ranking for a session whose own Home is `own`: compaction
/// summaries, imported notes (#1431), and outside a project the final messages too (#1426). A
/// bucket holds what every such session of its machine said last, which has no subject in common.
///
/// The keys are those the store's Home index holds: with another one, a start would read each memory
/// of its Homes from the disk (#1243).
pub(super) fn candidate_filter(own: &str) -> Vec<MetadataPredicate> {
    let mut kinds = vec!["compaction_summary"];
    if is_bucket(own) {
        kinds.push("final_message");
    }
    let not = |kind| MetadataPredicate::KeyNotEquals("capture".into(), json!(kind));
    let import = |source| MetadataPredicate::KeyNotEquals("source".into(), json!(source));
    let imports = IMPORT_SOURCES.into_iter().map(import);
    kinds.into_iter().map(not).chain(imports).collect()
}

/// What the seed read keeps: a memory the block may show whose text no newer one of its kind holds.
/// Per kind, so that a captured copy never hides the remembered one, which the seed exempts from
/// evidence. The read starts again from the newest when it widens, so the filter remembers which
/// memory took each text and keeps it again.
pub(super) fn seed_filter() -> impl Fn(&Fact) -> bool {
    let taken = RefCell::new(HashMap::new());
    move |fact| {
        left_out(fact).is_none()
            && *taken
                .borrow_mut()
                .entry((MemoryKind::of(fact).label(), folded(&fact.content)))
                .or_insert(fact.id)
                == fact.id
    }
}

/// The memories an answer may show, and the retrieved candidates as the recall log keeps them.
pub struct Selection<'a> {
    /// In the block, remembered memories first, then final messages, each in the order retrieved.
    /// In a `recall`, the order retrieved.
    pub offer: Vec<&'a Fact>,
    /// Every candidate as retrieved, in rank order, with its kind, its word count, why the block
    /// may not show it and, for a copy of another one's text, that one's ID in `same_as`.
    pub candidates: Value,
}

/// Apply the rule to the retrieved `results`: the durable lane's `durable` first, then the
/// general lane's, of which the offer takes the first `general_slots` texts the block may show. A
/// candidate is offered only on its evidence, never to the session that said it, and a text once
/// ([`offer`]). Every result stays a logged candidate with its verdict.
pub(super) fn select<'a>(
    session: &str,
    results: &'a [SearchResult],
    durable: usize,
    general_slots: usize,
    evidence: &Evidence<'_>,
) -> Selection<'a> {
    let mut candidates = results_log(results);
    let proofs: Vec<_> = results.iter().map(|r| proof(r, evidence)).collect();
    let entries = candidates.as_array_mut().into_iter().flatten();
    for ((entry, result), proof) in entries.zip(results).zip(&proofs) {
        annotate(entry, &result.fact, session);
        entry["evidence"] = json!(proof.ok());
        if entry["left_out"].is_null() {
            entry["left_out"] = json!(proof.err());
        }
    }
    remembered_first(offer(
        candidates,
        results.iter().map(|r| &r.fact),
        durable,
        general_slots,
    ))
}

/// A candidate's evidence of relevance, or why it has none.
type Proof = Result<&'static str, &'static str>;

/// The first evidence that holds for `result`, in this order: the seed, a listing, a cosine at or
/// above the floor in a vector read, a full-text match for a memory still waiting for its
/// embedding in a vector read, a full-text match in a read without a vector.
fn proof(result: &SearchResult, e: &Evidence<'_>) -> Proof {
    let id = result.fact.id;
    let fts = result.fts.is_some();
    match (e.read, result.vector) {
        _ if e.seed.contains(&id) => Ok("seed"),
        (ReadKind::Listing, _) => Ok("listing"),
        (ReadKind::Vector, Some(v)) if v.score >= VECTOR_FLOOR => Ok("vector"),
        (ReadKind::Vector, _) if fts && e.waiting.contains(&id) => Ok("pending"),
        (ReadKind::FullText, _) if fts => Ok("full text"),
        (_, Some(_)) => Err("below vector floor"),
        (_, None) => Err("no evidence"),
    }
}

/// Apply the rule to the seed's memories, served when the searches missed the build deadline.
/// Their candidates keep [`results_log`]'s keys, with no score, in the lane `seed`.
pub(super) fn select_seed<'a>(session: &str, facts: &'a [Fact]) -> Selection<'a> {
    let candidates = facts
        .iter()
        .enumerate()
        .map(|(i, fact)| {
            let mut entry = json!({
                "id": fact.id,
                "rank": i + 1,
                "fused": null,
                "fts": null,
                "vector": null,
                "lanes": ["seed"],
            });
            annotate(&mut entry, fact, session);
            entry["evidence"] = json!("seed");
            entry
        })
        .collect();
    remembered_first(offer(candidates, facts, facts.len(), 0))
}

/// The block's order: remembered memories first, each kind in the order offered.
fn remembered_first(mut selection: Selection<'_>) -> Selection<'_> {
    selection
        .offer
        .sort_by_key(|f| MemoryKind::of(f) != MemoryKind::Remembered);
    selection
}

/// Offer the ranked `facts` whose entry in `candidates` leaves them in, each text of a Home once, at
/// the best rank of its copies: every text the first `durable` facts open, then the first
/// `general_slots` others. Each other copy is logged with the ID that stands for it.
///
/// A remembered copy is preferred to a captured one, then the newest: under an older date, a claim
/// repeated after its correction would read as the one corrected.
///
/// `recall` applies this rule to what it found (#1297), with no durable facts.
pub fn offer<'a>(
    mut candidates: Value,
    facts: impl IntoIterator<Item = &'a Fact>,
    durable: usize,
    general_slots: usize,
) -> Selection<'a> {
    let preference = |f: &Fact| {
        (
            MemoryKind::of(f) == MemoryKind::Remembered,
            f.t_valid.unwrap_or(f.t_created),
        )
    };
    let mut places: Vec<(usize, &Fact)> = Vec::new();
    let mut place_of = HashMap::new();
    let mut offerable = Vec::new();
    let entries = candidates.as_array_mut().into_iter().flatten();
    for (rank, (entry, fact)) in entries.zip(facts).enumerate() {
        if !entry["left_out"].is_null() {
            continue;
        }
        let place = *place_of
            .entry((fact.scope_id, folded(&fact.content)))
            .or_insert(places.len());
        if place == places.len() {
            places.push((rank, fact));
        } else if preference(fact) > preference(places[place].1) {
            places[place].1 = fact;
        }
        offerable.push((entry, fact.id, place));
    }
    for (entry, id, place) in offerable {
        let shown = places[place].1.id;
        if id != shown {
            entry["left_out"] = json!("same text");
            entry["same_as"] = json!(shown);
        }
    }
    let durable = places.partition_point(|(rank, _)| *rank < durable);
    places.truncate(durable.saturating_add(general_slots));
    let offer = places.into_iter().map(|(_, fact)| fact).collect();
    Selection { offer, candidates }
}

/// A candidate's kind, word count and why the block may not show it.
fn annotate(entry: &mut Value, fact: &Fact, session: &str) {
    let own = (!not_said_by(session).holds(&fact.metadata)).then_some("own session");
    entry["kind"] = json!(MemoryKind::of(fact).label());
    entry["words"] = json!(words(&fact.content).count());
    entry["left_out"] = json!(left_out(fact).or(own));
}

#[cfg(test)]
mod tests {
    use memory_engine::MatchType;
    use memory_engine::types::Timestamp;
    use memory_engine::types::search::ChannelScore;
    use memory_engine::types::{FactType, NewFact};

    use super::*;

    /// A session that said none of the tests' memories.
    const ANOTHER: &str = "another";

    fn result(id: i64, content: &str, capture: Option<&str>, fact_type: FactType) -> SearchResult {
        let mut new = NewFact::builder(content, Vec::new(), fact_type)
            .scope_id(1)
            .build();
        if let Some(capture) = capture {
            new.metadata = json!({ "capture": capture });
        }
        let mut fact = Fact::from_new_for_arbiter(&new);
        fact.id = id;
        SearchResult {
            fact,
            score: 1.0,
            match_type: MatchType::Fts,
            fts: None,
            vector: None,
        }
    }

    fn scored(mut result: SearchResult, fts: bool, vector: Option<f64>) -> SearchResult {
        result.fts = fts.then_some(ChannelScore {
            rank: 1,
            score: 1.0,
        });
        result.vector = vector.map(|score| ChannelScore { rank: 1, score });
        result
    }

    /// A vector read whose seed is every result: the rule as the tests before #1241 ran it.
    fn seeded(results: &[SearchResult]) -> Vec<i64> {
        results.iter().map(|r| r.fact.id).collect()
    }

    fn evidence<'e>(read: ReadKind, seed: &'e [i64], waiting: &'e HashSet<i64>) -> Evidence<'e> {
        Evidence {
            read,
            seed,
            waiting,
        }
    }

    fn final_message(id: i64, content: &str) -> SearchResult {
        result(id, content, Some("final_message"), FactType::Episodic)
    }

    fn remembered(id: i64, content: &str) -> SearchResult {
        result(id, content, None, FactType::Semantic)
    }

    #[test]
    fn a_compaction_summary_is_left_out_however_long() {
        let summary = result(
            1,
            &"continue the previous task with all of its context ".repeat(300),
            Some("compaction_summary"),
            FactType::Episodic,
        );
        assert_eq!(left_out(&summary.fact), Some("compaction summary"));
    }

    #[test]
    fn a_final_message_needs_the_floor_in_distinct_words() {
        for content in [
            "ok",
            "ok ok ok ok ok",
            "Ok, OK ok!",
            "All tests pass.",
            "  ",
        ] {
            assert_eq!(
                left_out(&final_message(1, content).fact),
                Some("below floor"),
                "{content:?}"
            );
        }
        let at_floor = "Fixed the stale lock.";
        assert_eq!(words(at_floor).count(), MIN_WORDS);
        assert_eq!(left_out(&final_message(1, at_floor).fact), None);
    }

    #[test]
    fn a_remembered_memory_is_never_left_out_for_its_length() {
        assert_eq!(left_out(&remembered(1, "uv").fact), None);
        let unknown = result(2, "uv", Some("something_new"), FactType::Semantic);
        assert_eq!(
            left_out(&unknown.fact),
            None,
            "an unknown capture reads as remembered"
        );
    }

    #[test]
    fn the_kind_decides_not_the_fact_type() {
        let typed_semantic = result(1, "ok", Some("final_message"), FactType::Semantic);
        assert_eq!(left_out(&typed_semantic.fact), Some("below floor"));
    }

    #[test]
    fn the_log_keeps_every_candidate_in_rank_order_with_its_verdict() {
        let long = "the lock rework landed and the gateway list feeds both embedders";
        let results = [
            final_message(1, long),
            remembered(2, "uv"),
            result(3, "summary", Some("compaction_summary"), FactType::Episodic),
            final_message(4, "ok"),
        ];
        let selection = select(
            ANOTHER,
            &results,
            0,
            usize::MAX,
            &evidence(ReadKind::Vector, &seeded(&results), &HashSet::new()),
        );
        let offered: Vec<i64> = selection.offer.iter().map(|f| f.id).collect();
        assert_eq!(offered, [2, 1], "remembered first");

        let logged = selection.candidates.as_array().unwrap();
        let ids: Vec<i64> = logged.iter().map(|c| c["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, [1, 2, 3, 4], "the log keeps the retrieved order");
        assert_eq!(logged[2]["left_out"], "compaction summary");
        assert_eq!(logged[3]["left_out"], "below floor");
        assert_eq!(logged[3]["kind"], "final message");
        assert_eq!(logged[3]["words"], 1);
        assert_eq!(logged[1]["left_out"], Value::Null);
        assert_eq!(logged[1]["kind"], "remembered");
    }

    #[test]
    fn remembered_memories_come_first_each_group_in_rank_order() {
        let long = "the lock rework landed and the gateway list feeds both embedders";
        let results = [
            final_message(1, long),
            remembered(2, "uv"),
            final_message(3, "the gateway list feeds both embedders again"),
            remembered(4, "never tag on a Friday"),
        ];
        let selection = select(
            ANOTHER,
            &results,
            0,
            usize::MAX,
            &evidence(ReadKind::Vector, &seeded(&results), &HashSet::new()),
        );
        let offered: Vec<i64> = selection.offer.iter().map(|f| f.id).collect();
        assert_eq!(offered, [2, 4, 1, 3]);
        let ids: Vec<i64> = selection
            .candidates
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, [1, 2, 3, 4], "the log stays in the retrieved order");
    }

    #[test]
    fn a_seed_is_offered_remembered_first_and_logged_without_scores() {
        let seed = [
            final_message(1, "Fixed the stale lock file today.").fact,
            remembered(2, "the kestrel nests on the cliff").fact,
        ];
        let selection = select_seed(ANOTHER, &seed);
        let offered: Vec<i64> = selection.offer.iter().map(|f| f.id).collect();
        assert_eq!(offered, [2, 1], "remembered first");
        let candidates = selection.candidates.as_array().unwrap();
        assert_eq!(candidates[0]["id"], 1);
        assert_eq!(candidates[0]["rank"], 1);
        assert_eq!(candidates[0]["lanes"], json!(["seed"]));
        assert!(candidates[0]["fused"].is_null() && candidates[0]["fts"].is_null());
        assert_eq!(candidates[1]["kind"], "remembered");
    }

    #[test]
    fn the_candidate_filter_never_refuses_an_eligible_memory() {
        let facts = [
            result(
                1,
                "continue the task",
                Some("compaction_summary"),
                FactType::Episodic,
            ),
            final_message(2, "ok"),
            final_message(3, "Fixed the stale lock file today."),
            remembered(4, "the kestrel nests on the cliff"),
            result(
                5,
                "a capture of another kind",
                Some("tool_use"),
                FactType::Episodic,
            ),
        ];
        let passing = |own: &str| -> Vec<i64> {
            let filter = candidate_filter(own);
            let passes = |r: &&SearchResult| filter.iter().all(|p| p.holds(&r.fact.metadata));
            facts.iter().filter(passes).map(|r| r.fact.id).collect()
        };
        let project = passing("user:alice/project:p");
        for result in &facts {
            if !project.contains(&result.fact.id) {
                assert!(left_out(&result.fact).is_some(), "{}", result.fact.content);
            }
        }
        assert_eq!(project, [2, 3, 4, 5]);
        // Outside a project a final message is refused whatever it says (#1426).
        assert_eq!(passing("unscoped:laptop"), [4, 5]);
        // The Home index holds these two keys and no other (#1243).
        for predicate in candidate_filter("unscoped:laptop") {
            assert!(
                matches!(&predicate, MetadataPredicate::KeyNotEquals(key, _)
                    if ["capture", "source"].contains(&key.as_str())),
                "{predicate:?}"
            );
        }
    }

    #[test]
    fn the_general_lane_offers_only_its_first_eligible_slots() {
        let results: Vec<SearchResult> = std::iter::once(remembered(1, "the durable decision"))
            .chain((2..=5).map(|i| final_message(i, "ok")))
            .chain((6..=9).map(|i| final_message(i, &format!("Fixed the stale lock number {i}."))))
            .collect();
        let seed = seeded(&results);
        let selection = select(
            ANOTHER,
            &results,
            1,
            2,
            &evidence(ReadKind::Vector, &seed, &HashSet::new()),
        );
        let offered: Vec<i64> = selection.offer.iter().map(|f| f.id).collect();
        assert_eq!(offered, [1, 6, 7]);
        assert_eq!(
            selection.candidates.as_array().unwrap().len(),
            9,
            "every verdict is logged"
        );
    }

    /// One candidate's verdict: its `evidence` and `left_out` log keys, and whether it is offered.
    fn verdict(result: SearchResult, e: &Evidence<'_>) -> (Value, Value, bool) {
        let results = [result];
        let selection = select(ANOTHER, &results, 0, usize::MAX, e);
        let entry = &selection.candidates[0];
        (
            entry["evidence"].clone(),
            entry["left_out"].clone(),
            !selection.offer.is_empty(),
        )
    }

    #[test]
    fn a_candidate_is_offered_only_on_evidence_of_relevance() {
        use ReadKind::{FullText, Listing, Vector};
        let fact = || remembered(7, "the kestrel nests on the cliff");
        let (seed, none) = ([7], HashSet::new());
        let waiting = HashSet::from([7]);
        let below = VECTOR_FLOOR - 0.01;
        let offered = |label: &str| (json!(label), Value::Null, true);
        let refused = |reason: &str| (Value::Null, json!(reason), false);
        for (read, seed, waiting, fts, vector, expected) in [
            (Vector, &seed[..], &none, false, Some(-1.0), offered("seed")),
            (Listing, &[][..], &none, false, None, offered("listing")),
            (
                Vector,
                &[],
                &none,
                false,
                Some(VECTOR_FLOOR),
                offered("vector"),
            ),
            (Vector, &[], &waiting, true, None, offered("pending")),
            (FullText, &[], &none, true, None, offered("full text")),
            (
                Vector,
                &[],
                &none,
                true,
                Some(below),
                refused("below vector floor"),
            ),
            (Vector, &[], &none, true, None, refused("no evidence")),
            (Vector, &[], &waiting, false, None, refused("no evidence")),
            (FullText, &[], &none, false, None, refused("no evidence")),
        ] {
            let e = evidence(read, seed, waiting);
            let result = scored(fact(), fts, vector);
            assert_eq!(
                verdict(result, &e),
                expected,
                "{read:?} seed {seed:?} waiting {waiting:?} fts {fts} vector {vector:?}"
            );
        }
    }

    #[test]
    fn a_kind_reason_wins_over_evidence() {
        let summary = result(1, "summary", Some("compaction_summary"), FactType::Episodic);
        let (evidence_key, left_out_key, offered) =
            verdict(summary, &evidence(ReadKind::Vector, &[1], &HashSet::new()));
        assert_eq!(evidence_key, "seed");
        assert_eq!(left_out_key, "compaction summary");
        assert!(!offered);
    }

    #[test]
    fn an_unevidenced_candidate_takes_no_general_slot() {
        let long = |i| final_message(i, &format!("Fixed the stale lock number {i}."));
        let results = [
            scored(long(1), true, Some(-0.5)),
            scored(long(2), true, Some(0.9)),
            scored(long(3), true, Some(0.8)),
        ];
        let selection = select(
            ANOTHER,
            &results,
            0,
            1,
            &evidence(ReadKind::Vector, &[], &HashSet::new()),
        );
        let offered: Vec<i64> = selection.offer.iter().map(|f| f.id).collect();
        assert_eq!(offered, [2]);
    }

    #[test]
    fn a_seed_fallback_logs_its_memories_as_seed_evidence() {
        let seed = [remembered(2, "the kestrel nests on the cliff").fact];
        let selection = select_seed(ANOTHER, &seed);
        assert_eq!(selection.candidates[0]["evidence"], "seed");
        assert_eq!(selection.candidates[0]["left_out"], Value::Null);
    }

    /// `result`, filed `day` days after the epoch.
    fn filed(day: i64, mut result: SearchResult) -> SearchResult {
        result.fact.t_created = Timestamp::from_timestamp(day * 86_400, 0).unwrap();
        result
    }

    /// The IDs offered from `results` when each has evidence, and the log.
    fn offered(results: &[SearchResult], durable: usize, slots: usize) -> (Vec<i64>, Value) {
        let seed = seeded(results);
        let none = HashSet::new();
        let selection = select(
            ANOTHER,
            results,
            durable,
            slots,
            &evidence(ReadKind::Vector, &seed, &none),
        );
        (ids(&selection.offer), selection.candidates)
    }

    fn ids(offer: &[&Fact]) -> Vec<i64> {
        offer.iter().map(|f| f.id).collect()
    }

    /// Each candidate's ID, `left_out` and `same_as`.
    fn verdicts(candidates: &Value) -> Vec<(i64, Option<&str>, Option<i64>)> {
        candidates
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["id"].as_i64().unwrap(),
                    c["left_out"].as_str(),
                    c["same_as"].as_i64(),
                )
            })
            .collect()
    }

    #[test]
    fn a_session_is_not_offered_what_it_said_itself() {
        let said_by = |session: &str, mut result: SearchResult| {
            result.fact.metadata["session_id"] = json!(session);
            result
        };
        let text = "the kestrel nests on the cliff";
        let results = [
            said_by("asking", final_message(1, text)),
            said_by("other", final_message(2, "the osprey migrates south")),
            // An imported note of the same session, which carries no capture marker.
            said_by("asking", remembered(3, "the falcon hunts at dawn")),
            remembered(4, "never tag on a Friday"),
            // The same words from another session are news of that session.
            said_by("other", final_message(5, text)),
        ];
        let (seed, none) = (seeded(&results), HashSet::new());
        let searched = select(
            "asking",
            &results,
            0,
            usize::MAX,
            &evidence(ReadKind::Vector, &seed, &none),
        );
        let facts = results.clone().map(|r| r.fact);
        for selection in [searched, select_seed("asking", &facts)] {
            assert_eq!(ids(&selection.offer), [4, 2, 5]);
            let log = verdicts(&selection.candidates);
            let own = Some("own session");
            let left_out: Vec<_> = log.iter().map(|v| v.1).collect();
            assert_eq!(left_out, [own, None, own, None, None]);
        }
    }

    #[test]
    fn copies_of_one_text_are_offered_once_and_logged() {
        let results = [
            filed(3, remembered(1, "Never tag on a Friday")),
            filed(2, remembered(2, "never  tag on\n a friday ")),
            filed(1, remembered(3, "NEVER TAG ON A FRIDAY")),
        ];
        let (offer, log) = offered(&results, 0, usize::MAX);
        assert_eq!(offer, [1]);
        assert_eq!(
            verdicts(&log),
            [
                (1, None, None),
                (2, Some("same text"), Some(1)),
                (3, Some("same text"), Some(1)),
            ]
        );
        assert!(
            log[0].get("same_as").is_none(),
            "only a copy left out names another: {log}"
        );
    }

    #[test]
    fn a_remembered_copy_stands_for_a_newer_captured_one() {
        let text = "the gateway list feeds both embedders";
        let captured = filed(9, final_message(1, text));
        let kept = filed(1, remembered(2, text));
        // One copy in each lane, either way round.
        for results in [[captured.clone(), kept.clone()], [kept, captured]] {
            let (offer, log) = offered(&results, 1, usize::MAX);
            assert_eq!(offer, [2], "{log}");
            assert!(verdicts(&log).contains(&(1, Some("same text"), Some(2))));
        }
    }

    #[test]
    fn the_newest_copy_is_shown_in_the_place_of_the_best_ranked() {
        let mut results = [
            filed(1, remembered(1, "the kestrel nests on the cliff")),
            filed(5, remembered(2, "the osprey migrates south")),
            filed(5, remembered(3, "the falcon hunts at dawn")),
            filed(9, remembered(4, "The kestrel nests on the cliff")),
        ];
        // One general slot: the newest copy ranks beyond it and still takes the first place.
        let (offer, log) = offered(&results, 1, 1);
        assert_eq!(offer, [4, 2]);
        assert_eq!(verdicts(&log)[0], (1, Some("same text"), Some(4)));

        results[0].fact.t_valid = Timestamp::from_timestamp(20 * 86_400, 0);
        let (offer, _) = offered(&results, 1, 1);
        assert_eq!(offer, [1, 2], "the date shown is the valid one");
    }

    #[test]
    fn copies_take_no_general_slot() {
        let results = [
            filed(9, remembered(1, "the durable decision")),
            filed(8, remembered(2, "The durable decision")),
            filed(7, remembered(3, "the kestrel nests on the cliff")),
            filed(6, remembered(4, "the kestrel nests  on the cliff")),
            filed(5, remembered(5, "the osprey migrates south")),
            filed(4, remembered(6, "the falcon hunts at dawn")),
        ];
        let (offer, _) = offered(&results, 1, 2);
        assert_eq!(offer, [1, 3, 5]);
    }

    #[test]
    fn a_seed_fallback_shows_a_text_once() {
        let text = "the kestrel nests on the cliff";
        let seed = [
            filed(3, final_message(1, text)).fact,
            filed(2, remembered(2, text)).fact,
            filed(1, remembered(3, "never tag on a Friday")).fact,
        ];
        let selection = select_seed(ANOTHER, &seed);
        assert_eq!(ids(&selection.offer), [2, 3]);
        assert_eq!(
            verdicts(&selection.candidates),
            [
                (1, Some("same text"), Some(2)),
                (2, None, None),
                (3, None, None),
            ]
        );
    }

    #[test]
    fn one_text_in_two_homes_is_offered_twice() {
        let mut other = remembered(2, "never tag on a Friday");
        other.fact.scope_id = 2;
        let results = [remembered(1, "never tag on a Friday"), other];
        let (offer, _) = offered(&results, 0, usize::MAX);
        assert_eq!(offer, [1, 2]);
    }

    #[test]
    fn a_copy_without_evidence_stands_for_nothing() {
        let text = "the kestrel nests on the cliff";
        let results = [
            scored(filed(9, remembered(1, text)), true, Some(-0.5)),
            scored(filed(1, final_message(2, text)), true, Some(0.9)),
        ];
        let none = HashSet::new();
        let selection = select(
            ANOTHER,
            &results,
            1,
            usize::MAX,
            &evidence(ReadKind::Vector, &[], &none),
        );
        assert_eq!(ids(&selection.offer), [2]);
        assert_eq!(
            verdicts(&selection.candidates),
            [(1, Some("below vector floor"), None), (2, None, None)]
        );
    }

    #[test]
    fn near_identical_texts_are_both_offered() {
        let results = [
            remembered(1, "never tag on a Friday"),
            remembered(2, "never tag on a Friday."),
        ];
        let (offer, _) = offered(&results, 0, usize::MAX);
        assert_eq!(offer, [1, 2]);
    }
}
