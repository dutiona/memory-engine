Reviewer: Antigravity gemini-4-hydrogen-medium via agy-review-round.py (resumed conversation)

~~~~
Michaël, here is the round 3 review of the revised plan.

Altitude report SHA-256: f4e1191a8914a1b0a868daf77670c45de28e0f25ddedb0778d91c433981a69d8

Round 2 had no open findings (`LGTM`).

Delta review: the `SET rowid` / `INSERT OR REPLACE` note in Evidence, the explicit file paths for the two `INSERT`s and `hard_delete_ids`, `path = "../../tests/fts_in_step_test.rs"` in item 1, updating `simulate_v19` to `downgrade_v21_to_v19.sql` in item 2, and the `sqlite3` CLI version note in Rollout 1 are all accurate against the codebase and introduce no new issues.

[Antigravity Review] LGTM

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
