Reviewer: Vibe mistral-5-0-flash via vibe-round.sh (resumed session)

~~~~
Altitude report SHA-256: f4e1191a8914a1b0a868daf77670c45de28e0f25ddedb0778d91c433981a69d8

**Round-2 findings vs. resolution-r2.md:**

1. [MEDIUM] Statement inventory unverified — **resolved**. The owner ran the sweep over every crate: 11 UPDATEs in `store/facts.rs`, 1 in `store/embed_queue.rs`, 1 in `store/fact_vectors.rs`, 2 in `store/tombstones.rs` (15 total, matching the plan's count), 2 INSERTs, 1 DELETE, no SET list naming `id`/`content`/`rowid`; me-prune, me-cognitive, me-archive, CLI and server hold none outside test modules. This is consistent with everything I read directly (AGENTS.md rule 6, `migrations.rs`, ddl.rs FK actions, `FactStore::insert_row`/`insert_or_reinforce`). The delta now fully qualifies both INSERT paths. The owner owns this evidence; I have no code evidence contradicting it.
2. [MEDIUM] Walk feasibility through the public API — **resolved**. The named `pub` methods (`add_fact`, `forget_fact`, `unforget_fact`, `archive`, `restore_json`, `restore_sqlite`, `erase`, `run_dream_cycle`, …) cover the walk's steps; move and surfacing are correctly excluded from the walk since they touch no text and are covered by item 2's column test. Sound.
3. [LOW] `[[test]]` path — **resolved**: delta spells out `path = "../../tests/fts_in_step_test.rs"`, matching the `autotests = false` convention I confirmed in `crates/memory-engine/Cargo.toml`.
4. [LOW] CLI version for the comparing check — **resolved**: measured on SQLite 3.45.1 (accepts an in-step index, refuses an out-of-step one — exactly the oracle property the Outcome section requires), image is Debian trixie, newer; Rollout 1 now says so.
5. [LOW] `SET rowid` semantics — **resolved**: measured, neither `OF` variant fires for `SET rowid = …`, and the delete trigger does not fire for `INSERT OR REPLACE`; "no code does either" ties to the sweep. The Evidence bullet and the Documentation rule's parenthetical now agree as measured facts, which removes my uncertainty.
6. [LOW] `simulate_v19` repoint — **resolved**: item 2 now names it ("also in the tests' `simulate_v19`").

**Delta review (r3):** all five hunks implement the resolutions above; none introduces a new claim that conflicts with the code I read. The added Evidence sentence ("Neither fires for `SET rowid`…") is internally consistent with the unchanged Documentation rule and with the sweep's "no code does either". The Rollout 1 addition names the tool and its measured floor version. No new gaps, risks, or over-engineering in the delta; nothing further to cut.

No kept decision is challenged — I have no new argument or code evidence against any of them. Nothing above LOW remains.

LGTM

REVIEW COMPLETE
~~~~

## Resolution

#### Round 1: what became of each finding

agy
1. LOW, `MemoryEngine::archive` needs the `archive` feature: accepted. The new test file starts with `#![cfg(feature = "archive")]`, as `tests/archive_test.rs` does.

Vibe: its round hit the time limit before it wrote a review.

Simplicity review (advisory, Claude Sonnet: the local models were unreachable)
1. Delete item 1, the walk, and the table of text paths: kept. The orchestrator's brief asks for every path that changes a text to be listed and proven with a check that compares the index with the table; the other tests never run that check on those paths.
2. Merge the migration-from-19 test into the downgrade test: accepted.
3. Replace the MATCH assertions by the comparing check: accepted.
4. Drop the mutant `OF embedding`: accepted. The mutant without `facts_fts_ad` stays with the walk.
5. Drop the sentence that restates the test levels: shortened.
6. Drop the by-hand run against a held write lock: accepted.
7. `create_stale_db`: remove the step's name instead of updating it: accepted.
8. Drop two duplicate rollout lines and the unchanged index count: accepted.
9. `migrations.rs` names the old downgrade file: accepted, item 2 lists it.

#### Round 2: what became of each finding

agy: LGTM.

Vibe
1. MEDIUM, the inventory of statements was not checked by the review: closed. The sweep you ask for was run over every crate and each hit placed before or inside its file's test module.
   Outside tests and migrations: 11 UPDATEs in store/facts.rs, 1 in store/embed_queue.rs, 1 in store/fact_vectors.rs, 2 in store/tombstones.rs, 2 INSERTs, 1 DELETE; none of the 15 SET lists names `id`, `content` or `rowid`. me-prune, me-cognitive, me-archive and
   the CLI's and server's own code hold none; me-consolidate's and the server's context.rs hits are in their test modules. agy's round 1 found the same counts. The plan now names both INSERT files in full.
2. MEDIUM, whether the walk can use the public API: closed. `add_fact`, `bootstrap_memory_directory`, `resolve_conflict`, `run_dream_cycle`, `apply_cycle_report`, `forget_fact`, `unforget_fact`, `archive`, `dump_state`,
   `restore_json`, `restore_sqlite` and `erase` are all `pub` on the engine. Move and surfacing are not steps of the walk: item 2's column test covers them.
3. LOW, the test's path: accepted, spelled out.
4. LOW, the CLI's version for the comparing check: measured with SQLite 3.45.1, which passes an index in step and refuses one that is not. The image is Debian trixie, which is newer. The plan says so.
5. LOW, `SET rowid`: measured, the trigger does not fire. The Evidence section says so.
6. LOW, `simulate_v19`: accepted, named.

#### Round 3

agy and Vibe: LGTM, no finding.

Degraded: Vibe's round 1 hit its time limit; its complete review came in round 2, in the same session. The simplicity review ran on Claude Sonnet, the local models being unreachable.
