//! What the session-start block may show (#1203): the one rule behind both the retrieval seed and
//! the block, and the log of its decisions.
//!
//! Capture keeps every final message and compaction summary, and `recall` finds them (ADR-0020
//! section 6). A session start has no prompt and a 9,000-byte budget, so it injects only memories
//! that plausibly carry a fact: every remembered memory, a final message of at least [`MIN_WORDS`]
//! distinct words, never a compaction summary. The floor is a heuristic, not a fact detector.

use memory_engine::types::search::SearchResult;
use memory_engine::types::{Fact, MetadataPredicate};
use serde_json::{Value, json};

use crate::tools::recall::{MemoryKind, results_log, words};

/// The distinct words below which a final message carries no fact ("ok", "Done.", "All tests pass.").
pub(super) const MIN_WORDS: usize = 4;

/// Why the block may not show this memory, or `None` when it may.
pub(super) fn left_out(fact: &Fact) -> Option<&'static str> {
    match MemoryKind::of(fact) {
        MemoryKind::CompactionSummary => Some("compaction summary"),
        MemoryKind::FinalMessage if words(&fact.content).take(MIN_WORDS).count() < MIN_WORDS => {
            Some("below floor")
        }
        MemoryKind::FinalMessage | MemoryKind::Remembered => None,
    }
}

/// The part of [`left_out`] the store applies before ranking: every memory but a compaction
/// summary. It never refuses a memory `left_out` keeps.
pub(super) fn candidate_filter() -> MetadataPredicate {
    MetadataPredicate::KeyNotEquals("capture".into(), json!("compaction_summary"))
}

/// What the block is offered, and the retrieved candidates as the recall log keeps them.
pub(super) struct Selection<'a> {
    /// The memories the block may show: remembered ones first, then final messages, each in the
    /// order retrieved.
    pub offer: Vec<&'a Fact>,
    /// Every candidate as retrieved, in rank order, with its kind, its word count and why the
    /// block may not show it.
    pub candidates: Value,
}

/// Apply the rule to the retrieved `results`: the durable lane's `durable` first, then the
/// general lane's, of which the offer takes the first `general_slots` the block may show. Every
/// result stays a logged candidate with its verdict.
pub(super) fn select(
    results: &[SearchResult],
    durable: usize,
    general_slots: usize,
) -> Selection<'_> {
    let mut candidates = results_log(results);
    for (entry, result) in candidates.as_array_mut().into_iter().flatten().zip(results) {
        annotate(entry, &result.fact);
    }
    let (durable, general) = results.split_at(durable.min(results.len()));
    let general = general
        .iter()
        .map(|r| &r.fact)
        .filter(|f| left_out(f).is_none())
        .take(general_slots);
    Selection {
        offer: offer_facts(durable.iter().map(|r| &r.fact).chain(general)),
        candidates,
    }
}

/// Apply the rule to the seed's memories, served when the searches missed the build deadline.
/// Their candidates keep [`results_log`]'s keys, with no score, in the lane `seed`.
pub(super) fn select_seed(facts: &[Fact]) -> Selection<'_> {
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
            annotate(&mut entry, fact);
            entry
        })
        .collect();
    Selection {
        offer: offer_facts(facts),
        candidates,
    }
}

/// The memories of `facts` the block may show, remembered ones first, each kind in the order
/// given.
pub(super) fn offer_facts<'a>(facts: impl IntoIterator<Item = &'a Fact>) -> Vec<&'a Fact> {
    let mut offer: Vec<&Fact> = facts
        .into_iter()
        .filter(|f| left_out(f).is_none())
        .collect();
    // Stable: the given order holds within each kind.
    offer.sort_by_key(|f| MemoryKind::of(f) != MemoryKind::Remembered);
    offer
}

/// A candidate's kind, word count and why the block may not show it.
fn annotate(entry: &mut Value, fact: &Fact) {
    entry["kind"] = json!(MemoryKind::of(fact).label());
    entry["words"] = json!(words(&fact.content).count());
    entry["left_out"] = json!(left_out(fact));
}

#[cfg(test)]
mod tests {
    use memory_engine::MatchType;
    use memory_engine::types::{FactType, NewFact};

    use super::*;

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
        let selection = select(&results, 0, usize::MAX);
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
            final_message(3, long),
            remembered(4, "never tag on a Friday"),
        ];
        let selection = select(&results, 0, usize::MAX);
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
        let selection = select_seed(&seed);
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
        for result in &facts {
            if !candidate_filter().holds(&result.fact.metadata) {
                assert!(left_out(&result.fact).is_some(), "{}", result.fact.content);
            }
        }
        assert!(!candidate_filter().holds(&facts[0].fact.metadata));
    }

    #[test]
    fn the_general_lane_offers_only_its_first_eligible_slots() {
        let results: Vec<SearchResult> = std::iter::once(remembered(1, "the durable decision"))
            .chain((2..=5).map(|i| final_message(i, "ok")))
            .chain((6..=9).map(|i| final_message(i, &format!("Fixed the stale lock number {i}."))))
            .collect();
        let selection = select(&results, 1, 2);
        let offered: Vec<i64> = selection.offer.iter().map(|f| f.id).collect();
        assert_eq!(offered, [1, 6, 7]);
        assert_eq!(
            selection.candidates.as_array().unwrap().len(),
            9,
            "every verdict is logged"
        );
    }
}
