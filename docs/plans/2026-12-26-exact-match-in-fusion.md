# The best full-text match ranks first while it has no vector (#1240)

## Outcome

In a hybrid search, the best full-text match that has no vector yet ranks first, instead of below every fact that both channels found (11th
in the issue's case, so cut from `recall`'s 10). Any other answer keeps its facts, order and scores. The retrieval gate fails when the
rule is lost, and records what plain RRF scored.

## Measured on main d39396a

nDCG@10 unless said. "Waiting" means: stored, no vector yet. The channel lists come from the gate's own engine, and a copy of RRF over them gives
the gate's hybrid answer on all 29 queries. The gate alone cannot tell the rules apart: on its 26 answerable queries the best full-text match is also the
best vector match. So each query is also asked with its best fact waiting, and in question form ("what do we use for the ... and how does it work
with this project": 38 full-text matches instead of 3, the vector unchanged). Two public judged sets, SciFact (5,183 documents, 300 queries) and NFCorpus
(3,633, 323), embedded with the deployed model (cosine to the gate's frozen vectors: 0.999 at least), show what 50 facts cannot.

| Rule | Gate as it is | Gate, best fact waiting | Same, question form | Queries losing their evidence there | SciFact, none waiting | NFCorpus, none waiting |
| --- | --- | --- | --- | --- | --- | --- |
| RRF k=60 (today) | 0.9858 | 0.6211 (MRR 0.590) | 0.1388 | 23 of 26 | 0.7389 | 0.3659 |
| **First full-text match, if waiting, counts first in both lists** | 0.9858 | 0.9721 | 0.9785 | 0 | same | same |
| Every waiting match counts its full-text rank in both lists | 0.9858 | 0.9858 | 0.9934 | 0 | same | same |
| Last of the 10 places kept for the first full-text match, if in full text only | 0.9858 | 0.6211 | 0.3888 | 0 | 0.7389 | 0.3661 |
| First full-text match first whenever in full text only | 0.9858 | 0.9721 | 0.9785 | 0 | 0.7340 (2 better, 11 worse) | 0.3623 (5, 26) |
| RRF k=10 | 0.9865 | 0.6237 | 0.4012 | 1 | 0.7393 (19, 12) | 0.3672 (54, 31) |
| Convex, vector weight 0.8 | 0.9870 | 0.9870 | 0.9938 | 0 | 0.7288 (35, 39) | 0.3661 (70, 72) |
| Convex, vector weight 0.5 | 0.9863 | 0.9863 | 0.9946 | 0 | 0.7086 (29, 64) | 0.3491 (59, 99) |

The two rules that change nothing when no fact waits, against RRF:

| Case | RRF | First match only | Every waiting match |
| --- | --- | --- | --- |
| Gate, best irrelevant match waiting: queries that lose | - | 0 | 4 (question form 6, worst -0.044) |
| Gate, question form, all judged facts waiting: queries losing evidence | 25 | 4 | 0 |
| One wanted document waiting, SciFact / NFCorpus | 0.1731 / 0.2851 | 0.5941 / 0.3372 | 0.7415 / 0.3700 |
| Best irrelevant match waiting (worst case), SciFact / NFCorpus | 0.7906 / 0.3861 | 0.7204 / 0.3602 | 0.7133 / 0.3481 |
| 1% of documents waiting at random (10 draws), SciFact / NFCorpus | 0.7356 / 0.3653 | 0.7387 / 0.3652 | 0.7388 / 0.3645 |
| 5% | 0.7157 / 0.3621 | 0.7338 / 0.3636 | 0.7327 / 0.3619 |
| 30% | 0.5960 / 0.3343 | 0.7013 / 0.3448 | 0.7081 / 0.3494 |
| 60% | 0.4726 / 0.2965 | 0.6636 / 0.3174 | 0.6963 / 0.3389 |
| A document as the query, as a session start does (nDCG@20), 1% / 5% / 30% / 60% | 0.2559 / 0.2520 / 0.2255 / 0.1921 | 0.2558 / 0.2527 / 0.2312 / 0.2059 | 0.2551 / 0.2492 / 0.2277 / 0.2123 |

**An embedded exact match is not hurt.** The best full-text match is outside the vector's 30 on 25 SciFact and 73 NFCorpus queries, and relevant on 2 and 6 of
them. RRF drops it from the 10 on 5 and 15; it is relevant on 0 and 2 of those, and so is the 10th result it would replace. Of 150 ticket numbers planted in SciFact
documents, whose vectors are outside the 30 for 143 or more, RRF shows 150 in the first 10, median rank 2, asked alone or in a sentence.

**Production** (read-only, 2026-12-26): 34,960 active facts, none waiting. 1,012 hybrid session starts and 47 hybrid recalls are logged (929 starts with a
full general search, 2 recalls with 10 results): none lost its best full-text match. The defect shows in the seconds before a new memory is embedded, and
during a backlog such as an import.

## Constraints

- "Keep RRF as the baseline": `rrf_merge`, `RRF_K` and the channel depths do not change. No model change.
- "Results unchanged for queries without a lexical-only winner (existing hybrid tests)."
- "The comparison against baseline RRF is recorded on the gate before the default changes." No gate value is lowered.
- No extra read, port change, option or recall-log setting.

## Decisions

1. **Only the best full-text match, and only while it has no vector.** It is the smallest change that fixes the reproduced case, no query of the gate scores below RRF in any case
   tried, and its mean on the public sets is never more than 0.0001 below RRF at the random waiting rates tried (1, 5, 30 and 60%). Counting every waiting match finds more when several
   related facts wait (the gate's question form with all judged facts waiting: 4 queries still lose their evidence under the chosen rule, 25 under RRF, 0 under this one) and in a large
   backlog (30% and more, SciFact and NFCorpus). It costs 4 to 6 queries on the gate, and at 1% it is 0.0008 below RRF on NFCorpus and on the document
   queries. Production has no backlog today. Two is not tuned: it is the first rank in both lists, 2/61, above any other fact's best (1/61 + 1/62).
2. **An embedded fact stays where RRF puts it. This declines a part of the issue, so it needs an explicit yes.** The issue also expects an embedded exact match to be protected when its
   vector is outside the top k. Measured, RRF drops the best full-text match from the 10 on 20 of 623 queries, relevant on 2, and the fact it would replace is relevant on 2 as well:
   few cases, and no gain in them. Putting it first loses on both sets. Having no vector is missing evidence; being far is evidence.
3. **Accepted:** an irrelevant best match that waits goes first, one per search, until its vector arrives. At a session start each of the two searches can so move one waiting fact
   (evidence `pending`) to the front of its list, where it can take the place of another in the 9,000-byte block. The rule also covers a fact whose embedding failed for good
   (production has none): it can never enter the vector list. A session start leaves that one out (`no evidence`, `context/select.rs`).
4. **The rule runs after the facts are read back.** `fuse_and_fetch` already reads every candidate, and an empty `Fact.embedding` is how a session start tells a fact without a vector
   today. A configured `Reranker` still orders the results after it; `recall` and the session start have none.

## Implementation sequence

Write the tests of items 1 and 2 first and run both red on today's rule. The two items land in one commit, so that the gate holds the comparison when the default changes.

- [ ] **1. The rule.** `crates/me-query/src/hybrid.rs`
  - Fixture: ten facts `deploy note {i}` with vectors near the query's, then `quokka rollback`, with a vector or through `insert_fact_deferred`. Query text
    `quokka OR deploy`, query vector `[1, 0, 0, 0]`.
  - `the_best_full_text_match_without_a_vector_ranks_first`: hybrid, limit 10: ten results, the exact match first, its `vector` `None`, its score 2/61.
  - `a_text_only_answer_keeps_its_scores`: same store, no query vector: the exact match is first; its score equals its `fts.score` in `Fts` mode and 1/61 in `Hybrid` mode.
  - `an_embedded_exact_match_is_ranked_by_rrf_alone`: with the vector `[1, 0, 0, 0]` it is first (the issue's mirror); with `[-1, 0, 0, 0]` and limit 3, so outside the
    vector list, it is absent, as today.
  - Red: `cargo test -p me-query the_best_full_text_match_without_a_vector_ranks_first`: the exact match is not among the ten. If it is, stop: the premise is wrong. The other
    two pass today; see each fail once on the finished rule, without its position test and with "not in the vector list" in place of "no vector".
  - Change, in `fuse_and_fetch`: keep the id of `fts.first()`. After `get_facts`, when that fact was read back, has an empty `embedding` and is not already first in `ranked`,
    set its score to `2.0 / f64::from(RRF_K + 1)` and move it to the front. A search with one channel has it first already, so no mode test. Say the rule and its reason in the function's doc.
  - Green: `cargo test -p me-query`, no existing test edited.
- [ ] **2. The gate.** `tests/eval/helpers.rs`, `tests/eval/quality/retrieval.rs`
  - `CorpusBuilder::populate` and `populated` take `waiting: Option<usize>`, the corpus index stored with `add_fact_deferred`; existing calls pass `None`.
  - `the_gate_holds_while_each_querys_best_fact_waits`: each answerable query runs on an engine where its first highest-graded current fact waits, the no-answer queries on the plain one; all
    engines give the same fact ids (asserted). `verdict(.., Mode::Hybrid, ..)` is empty.
  - Red, without item 1's rule: `cargo test -p memory-engine --all-features --test eval -- quality::retrieval::the_gate_holds --nocapture` fails with `BelowGate` on MRR (about 0.5898, gate 0.96) and
    nDCG (about 0.6211, gate 0.94). Green, with it: MRR 1.0, nDCG about 0.9721. A different mean is a finding, not a number to adjust; P@5 below its gate is reported.
  - The test's doc comment records both runs' means as printed.
  - Commit, with item 1: `fix(retrieval): rank the best full-text match first while it has no vector`
- [ ] **3. The documents.** No executable behaviour; the doc builds check them. `docs/advanced/hybrid-search.md`, RRF section: the rule, its reason, the failed embedding, the
  reranker after it. One sentence in the rustdoc of `SearchMode::Hybrid` (`me-types`). Commit: `docs(retrieval): say where a fact without a vector ranks`
- [ ] **4. Collateral, stale since #1243.** The doc of `gate_fails_when_the_temporal_filter_is_disabled` says that valid time is judged after fusion; both channels apply it. Comment only.
  Commit: `docs(eval): say where valid time is filtered`
- [ ] **5. Collateral, examples that cannot compile.** `SearchQuery` is `#[non_exhaustive]`: its literals in `docs/usage/querying-memory.md` and `docs/getting-started/quickstart.md` become the
  builder calls. The copies of `SearchQuery` and `SearchResult` in `docs/advanced/hybrid-search.md` and `docs/usage/querying-memory.md`, which have lost fields, go, with the `MatchType` copy
  that lacks two variants. In their place one sentence links the rustdoc of the type; the field table of `querying-memory.md` stays. Commit: `docs: make the query examples match the types`

## Documentation

Items 3 to 5. The PR body says why items 4 and 5 are in it (Michaël's rule for this lane, against AGENTS.md's "file a separate issue"), links the plan issue, which keeps the two tables, and says that decision 2 declines a part of the issue. No ADR: RRF stays the baseline.

## Testing

Unit tests on a real SQLite backend (item 1) and the evaluation gate (item 2); `golden_corpus_retrieval_gate` prints the same means before and after. No new server test: the server calls
this search and its suites run unedited. No end-to-end run: nothing changes on the wire.

## Verification

- The two gate tests with `--nocapture`, before and after; `cargo doc --no-deps -p me-types`, which the Verify block does not build.
- Then the whole Verify block of `AGENTS.md`, unpiped. Skipped: the image build, the plugin gate and the MSRV job (none of their inputs changes).
- Then the PR, `/super-review` (Full: agy and Vibe) and `/finish-pr`; the orchestrator merges.
