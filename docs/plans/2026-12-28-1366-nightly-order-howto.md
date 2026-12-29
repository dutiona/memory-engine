# feat(cognitive): order a nightly run, and make a how-to note a promotion candidate (#1366)

## Outcome

A nightly run takes its Homes in the order that matters when it cannot finish: the Homes whose memories sessions were served most recently first, then the Home with the oldest segment to read, then the Homes that hold a how-to note no unit has read yet. And a memory imported with a how-to tag (`problem-solution`, `pattern`, `gotcha`) is proposed for promotion by itself, whatever the importance of its neighbours. Today a run goes in scope-ID order and a how-to note's 0.6 is lost among a hundred captured memories at 0.5.

## Constraints

- #1123: "Order of work comes from the recall log (ADR-0020 §9), age and the how-to tag (owner, 2026-12-25; #771 turned out to be another kind of registry)."
- ADR-0022 §7: "Units are ordered by recall history (ADR-0020 §9), age and how-to tags"; "An imported how-to tag (`problem-solution`, `pattern`, `gotcha`) makes a memory a promotion candidate by itself. The window's importance percentile no longer decides alone."
- #1123, owner, 2026-11-22: "enter our promotion cycle, maybe with a good ponderation at the start, but still decay-able".
- A promotion stays a held proposal (ADR-0022 §4): this slice proposes more, and applies nothing.
- One visibility class per unit (ADR-0022 §3): the order is between units, never inside one.
- A segment is marked once all its Homes ran, and a failed Home keeps its segments unmarked (`crates/memory-engine-mcp/src/nightly.rs:140-150`): the new order must keep "in the order of a segment's own Homes" where that rule needs it, so the segment's last Home is still the one that marks it.

## Implementation sequence

- [ ] **1. A how-to note is a candidate by itself.** `crates/me-cognitive/src/default_impl.rs`: before the cluster rule, each fact of the window whose metadata `concepts` holds one of the three tags is proposed with `Promote`, whatever its bucket's size. Its provenance is its own: `source_count: 1`, `session_count: 1`, both dates the fact's, `confidence: 1.0`, `representative_ids: [its id]` and `method_version: "how-to-tag-v1"` (a second constant beside `METHOD_VERSION`), which is what tells it from a cluster's promotion. The fact stays in the points given to DBSCAN, so no cluster changes; a cluster whose medoid is already proposed this way proposes nothing more, and rescoring skips the fact as it skips a promoted medoid. The three tags move from `crates/memory-engine-mcp/src/adapters/claude_code/claude_mem.rs:28` to `me-types` (one list, used by the importer and by the cycle). `crates/memory-engine/src/engine/nightly.rs:148-154`: the proposal's ground reads "an imported how-to note" when the provenance's `method_version` is that constant, else "the most important of N similar memories" as today. Failing tests first: `a_how_to_note_is_proposed_whatever_its_neighbours_weigh` (me-cognitive: 120 episodic facts at 0.5, one tagged at 0.6 and one tagged at 0.5, no cluster: both proposed, nothing else), `a_tagged_medoid_is_proposed_once` (a cluster of three whose medoid is tagged: one `Promote`, the how-to one), `a_tagged_user_memory_is_not_treated_otherwise` (the tag is read on any fact; a memory the user wrote is still never proposed for retirement), and in `tests/nightly_unit_test.rs` `a_how_to_note_is_held_with_its_ground`. The importer's own tests in `claude_mem.rs` keep passing on the moved list and are extended to name all three tags. `cargo test -p me-cognitive --all-features`, `cargo test -p memory-engine --all-features --test nightly_unit_test`, `cargo test -p memory-engine-mcp --all-features claude_mem`. Commit: `feat(cognitive): propose an imported how-to note for promotion by itself`.
- [ ] **2. The order of a run.** The server crate holds no connection, so the order is one read through the engine and a sort in `run_once`.
  - `crates/me-storage/src/lifecycle.rs`, beside `pending_segments` and `segment_work`: `nightly_signals(&self, homes: &[i64]) -> Result<Vec<HomeSignal>>`; `crates/me-types/src/types/nightly.rs`: `HomeSignal { home: i64, served_at: Option<Timestamp>, how_to: bool }`. `served_at` is the latest `read_at` of a `recall_injections` row whose `items` name a memory of the Home: each entry of that JSON array names its memory under the key `fact`, an entry without an integer there is ignored, and `candidates` is never read. `how_to` says whether the Home holds an active memory (`t_expired IS NULL`) with a how-to tag and no `dream_cycle` mark, that is, one a unit has still to read. The SQL lives in `crates/me-backend-sqlite/src/store/nightly.rs`, `sqlite/lifecycle.rs` implements the trait method, and `crates/memory-engine/src/engine/nightly.rs` exposes it as `nightly_signals`.
  - `crates/me-types/src/types/nightly.rs`: `SegmentWork` gains `start: OrderKey`, the segment's own start key, which `segment_work` already has the row of. A segment's ID is given when its row is inserted, so an older session that arrives later, an import for instance, has the larger ID: the ID is no age.
  - `crates/memory-engine-mcp/src/nightly.rs`: `run_once` asks once, after it has gathered the Homes, and sorts them by (a) `served_at`, newest first, Homes never served last; (b) the smallest `start` among the segments of this run that the Home belongs to, smallest first, a Home that is here only for its backlog last; (c) `how_to`, true first; (d) the scope ID, so the order is total. A segment is still finished by the unit of its Home that comes last **in that order**, and still not when one of its Homes failed.
  - Failing tests first. In `store/nightly.rs`: `the_signals_of_a_home` (served through `items`, named only in `candidates`, an empty `items`, an entry with no `fact`; a tagged memory active, dreamt and expired). In `memory-engine-mcp`: `the_homes_of_a_run_are_ordered` (one table that tells the four keys apart, two segments inserted in the reverse of their start order among them), `a_run_takes_the_home_served_last_first`, and `a_segment_of_two_homes_is_marked_by_the_later_one_in_the_run_order`, which also fails each Home in turn and finds the segment still pending, beside `a_segment_of_two_homes_is_marked_when_both_ran`. `cargo test -p me-backend-sqlite --all-features --lib store::nightly`, `cargo test -p memory-engine-mcp --all-features nightly`. Commit: `feat(mcp): order a nightly run by what sessions were served, age and how-to notes`.

## Documentation

`docs/reference/mcp-server.md` (the nightly job: the order of a run; "Expect many promotions" gains the how-to notes), ADR-0022 "As built" (how §7's order was read: "recall history" is what session starts were served, since model recalls are still rare), `docs/advanced/dream-cycle.md` (the candidate rule).

## Testing

Named in each item: unit tests of the candidate rule and of the order, the job's tests for the marking rule under the new order. Not tested: whether this order is the right one. It only matters when a run stops early or a Home has more to read, and nothing measures that yet: the first nights' reports say how often a run does not finish.

## Verification

Every command of "Verify" in `AGENTS.md` on the final head, unpiped. Skipped: the image build and the plugin's gate, both untouched. No schema step: both reads use existing tables and indexes (`idx_recall_injections_session` does not serve (a); the read is one scan of `recall_injections` per run, to be measured on a copy before the job is turned on).

## Resolution

Reviewer: agy (`gemini-4-hydrogen-medium`), one clean-slate reading, 2026-12-28.

1. **Blocker, the server crate has no connection to call the store with.** Accepted: the order's inputs come through `Lifecycle::nightly_signals` and the engine, and `run_once` sorts.
2. **High, the age key had no rule: segments carry no Home, "waiting" was the wrong word, a Home with no segment sorted first.** Accepted: the key is the smallest ID among the run's own segments of the Home, which `run_once` already holds; a Home here only for its backlog sorts last on that key.
3. **Medium, the how-to key had no direction and did not say whether a memory already read counts.** Accepted: true first, and only an active memory with no `dream_cycle` mark counts.
4. **Medium, the promotion's provenance and the cluster rule were left to guess.** Accepted: the provenance is spelled out, `method_version` tells the two promotions apart, the fact stays in the clustering and is proposed once.

Second reviewer: Codex (`gpt-6.1-terra`, medium), one clean-slate reading of the text above the first Resolution, 2026-12-28.

5. **High, a segment's ID is no age.** Accepted: the ID is given at insertion, so the sort uses the segment's start key, carried by `SegmentWork`, with two segments inserted in the reverse of their start order.
6. **High, a failed Home under the new order has no test.** Accepted: the marking test fails each Home in turn.
7. **Medium, the test command could pass without the new test.** Accepted: the test lives in `store/nightly.rs` and the command filters on that module.
8. **Medium, how a served item names its memory.** Accepted: the key `fact`, integers only, `candidates` never read, with the three cases tested.
9. **Medium, the shared list has no importer test.** Accepted: the importer's tests name all three tags, and their command is in item 1.
10. **Low, four sort tests duplicate coverage.** Accepted: one table-driven test.
