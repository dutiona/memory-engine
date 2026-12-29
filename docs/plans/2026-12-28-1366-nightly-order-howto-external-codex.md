Reviewer: Codex (gpt-6.1-terra, medium) via codex-headless-round.sh, one clean-slate reading

~~~~~~~~
Michaël, the plan needs revision before implementation. Confidence: high in the age-ordering and test-coverage findings.

- **[HIGH] Item 2 — segment ID does not establish segment age.** The plan states that an ID grows with the segment’s start, but [lifecycle.rs](crates/me-backend-sqlite/src/store/lifecycle.rs:890) assigns the ID when the segment is inserted. An older session received later can therefore have a larger ID. This can reverse the ticket’s oldest-segment ordering. **Fix:** carry the segment’s actual start order key into the sort, and test two segments inserted in the reverse of their start order.

- **[HIGH] Item 2 — the changed-order failure case has no specified test.** The existing marking logic relies on each segment’s Homes being in run order ([nightly.rs](crates/memory-engine-mcp/src/nightly.rs:140)). The existing test exercises failures in scope-ID order ([nightly.rs](crates/memory-engine-mcp/src/nightly.rs:789)); the new test names only successful marking under the changed order. Thus the acceptance requirement that a failed Home leave the segment unmarked is not tested under the new ordering. **Fix:** extend the changed-order test to fail each Home in turn and assert that the segment remains pending.

- **[MEDIUM] Item 2 — the SQLite test command can miss the named test.** `cargo test -p me-backend-sqlite --all-features --lib nightly` filters test names by `nightly`, but `the_signals_of_a_home` placed in the lifecycle module does not contain that string ([lifecycle.rs](crates/me-backend-sqlite/src/store/lifecycle.rs:1093)). A green command could run without the new signal test. **Fix:** filter by `the_signals_of_a_home`, or use the full module-qualified test name.

- **[MEDIUM] Item 2 — the signal read is underspecified at the stored-data boundary.** The plan says served items “name a memory” but does not state that the stored item key is `fact`, nor how missing or malformed item entries are handled. The writer extracts `items[*].fact` ([context.rs](crates/memory-engine-mcp/src/context.rs:999)). **Fix:** specify that key and ignore entries without an integer fact ID; test served items separately from candidates and empty items.

- **[MEDIUM] Item 1 — shared-tag use has no explicit test for the importer.** The ticket requires one list used by both importer and cycle. The plan moves the list and tests the cycle, but names no importer test or command proving the importer still recognizes the tags ([claude_mem.rs](crates/memory-engine-mcp/src/adapters/claude_code/claude_mem.rs:301)). **Fix:** retain or extend the importer’s existing test to exercise all three tags and name the command that runs it.

- **[LOW] Item 2 — the extra sort test can be cut.** Four isolated sort-key tests plus a run-order test duplicate some coverage ([nightly.rs](crates/memory-engine-mcp/src/nightly.rs:140)). **Fix:** use one table-driven ordering test that distinguishes all four keys, alongside the integration tests for execution and segment marking.

REVIEW COMPLETE
~~~~~~~~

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
