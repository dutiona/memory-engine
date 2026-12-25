# perf(storage): re-index a fact's text only when its text changes (#1250)

## Outcome

Storing an embedding, or any other change that leaves a fact's text alone, no longer rewrites the full-text index `facts_fts` under the store's
write lock. Existing stores get there by one schema step, 20 to 21, that replaces one trigger and touches no row. An operator still goes back to
schema 19 with one command, which keeps every row and leaves an index known to match.

"In step" below means that `INSERT INTO facts_fts(facts_fts, rank) VALUES('integrity-check', 1)` succeeds. It is the only check that compares the
index with `facts`: with rank 0 or no rank, and with `PRAGMA integrity_check`, an index that misses a changed text passes (measured).

## Constraints

- "Expected: only a change of `content` touches the FTS index."
- "Test: updating a non-content column leaves the FTS index untouched (trace or `facts_fts` row version); updating content still re-indexes."
- "Migration test from schema 19." "Measured drain time recorded in the PR."
- One release carries schema 20 and 21, so the production store is copied once. The rollback to 19 stays one documented step.

## Evidence (SQLite 3.54 and 3.55 on a synthetic store of 20,000 facts, 30 MB of text, `synchronous = FULL` as the engine runs)

- 5,000 embedding writes, one transaction each: 1.4 to 1.7 s today, 0.23 s with the narrow trigger. One importance update of every fact: 1.8 to 2.2 s, then 0.12 s.
- `OF content`, the issue's wording, misses `UPDATE facts SET id = …` and leaves the index out of step. A test in `store/facts.rs` does that update.
  `OF id, content` covers it at no cost. Neither fires for `SET rowid = …`, nor does the delete trigger for `INSERT OR REPLACE`; no code does either.
- Without `-bail`, `sqlite3 memory.db < file.sql` goes on after a failed statement. With a failing `CREATE TRIGGER` the store ended at version 19 with no
  update trigger; with `-bail` it stayed as it was. Today's documented command has no `-bail`.
- Rebuilding the index of that store takes 1.7 s; the comparing check takes 0.3 s.
- Today an update of a fact missing from the index fails ("database disk image is malformed"). The narrow trigger ends that accidental alarm for
  every column but the text, which is why the production index is checked before the release (Rollout, 1).

## Every way a fact's text enters, changes or leaves

Outside tests and migrations, `facts` has 15 UPDATE statements, and none sets `id`, `content` or `rowid`. Text enters by two INSERTs
(`crates/me-backend-sqlite/src/store/facts.rs`, `crates/memory-engine/src/inspect/restore.rs`) and leaves by one DELETE (`hard_delete_ids`, in the first file). Swept in every crate; each SET list read. So no path of today's code rewrites a stored text; the trigger guards the next one.

| Path | What it does to `facts` | Proof |
| --- | --- | --- |
| remember; redaction | INSERT. The text is scrubbed before it; a stored text is never rewritten | walk: a text holding a secret |
| import | INSERT, or UPDATE of a twin's counters | walk: the same directory twice |
| supersede | INSERT, UPDATE of `t_expired` and `t_invalid` | walk |
| merge | INSERT of the merged fact, UPDATE of its sources' `t_expired` | walk |
| forget, unforget | UPDATE of `t_expired` and `t_invalid` | walk: each in turn |
| archive | DELETE | walk |
| erase | DELETE, then the index's `optimize` | walk: with another fact left |
| restore | JSON: INSERT with ids. SQLite: a file copy, index included | walk: the check on each new store |
| embedding, pin, score, access, move, surfacing, metadata | UPDATE of other columns | item 2, column by column |
| migration chain | the 2 to 3 step rebuilds `facts` and its index | item 1, on the existing test |

## Implementation sequence (one PR, `Fixes #1250`)

- [ ] **1. The comparing check on every text path, green before the trigger changes.** New `tests/fts_in_step_test.rs`, with its `[[test]]` entry
  (`path = "../../tests/fts_in_step_test.rs"`) in `crates/memory-engine/Cargo.toml` and, as `archive_test.rs` has it, `#![cfg(feature = "archive")]`. One file-backed test, `every_text_path_keeps_the_index_in_step`, takes the walk above through the public API. Each step first
  asserts that it did something, then runs the check on a second `rusqlite` connection. The same check goes at the end of `migrate_v2_to_v3_preserves_fts`.
  - Shown able to fail: with `facts_fts_ad` taken out of `TRIGGERS_DDL` in a scratch edit, the walk fails at the archive step.
  - Green: `cargo test -p memory-engine --all-features --test fts_in_step_test`.
  - Commit: `test(storage): compare the full-text index with facts on every text path`
- [ ] **2. Schema 21 and its way back.** `crates/me-backend-sqlite/src/store/schema/{ddl,migrations,mod,tests}.rs`; `downgrade_v21_to_v19.sql` replaces
  `downgrade_v20_to_v19.sql`, also in the tests' `simulate_v19`. Red first with `cargo test -p me-backend-sqlite --all-features store::schema`:
  - `only_a_text_or_id_update_touches_the_index`: for each column that `pragma_table_info('facts')` lists, `UPDATE facts SET c = c` changes the rows of
    `facts_fts_data` if and only if `c` is `id` or `content` (red today for every other column; a column added later is covered by itself). Then one row gets a new text and
    another a new `id`, and the index is in step.
  - `the_downgrade_gives_back_v19_and_migrates_again` (today `the_v20_downgrade_…`): from 21, from 20 and again from 19, with the index put out of step first; each time version 19,
    the row kept, no `idx_facts_home`, the trigger of schema 19, and in step. Then it migrates again from 19, the version current, with `facts_fts_data` identical and in step (the issue's migration test).
    `fresh_vs_migrated_home_index_converge` already compares every object of the schema from 19.

  The trigger is `CREATE TRIGGER facts_fts_au AFTER UPDATE OF id, content ON facts` with today's body, in `ddl.rs` and, frozen, in `migrate_v20_to_v21` after
  `DROP TRIGGER IF EXISTS facts_fts_au`. It is a new step, not an edit of 19 to 20: a store that a main build opened is at 20 already and would never run the edit.
  The downgrade, in one transaction: drop `idx_facts_home`; drop `facts_fts_au` and create it as schema 19 has it; `INSERT INTO facts_fts(facts_fts) VALUES('rebuild')`; set the
  version to 19 where it is 20 or 21. The rebuild is what stops a missed path from outliving the rollback. The upgrade does not rebuild: it would lengthen the start for a fault that Rollout 1 looks for first.
  The comment of `migrate_v19_to_v20` names the new file.
  Goldens: the trigger line in `schema_ddl_snapshot_is_stable` and both `schema_v11*.snap`; the version in `snapshot_empty_engine_dump.snap`.
  - Commit: `perf(storage): re-index a fact's text only when its text or id changes`
- [ ] **3. Stale text, its own commit.** `create_stale_db` in `crates/memory-engine-cli/tests/cli_integration.rs` names 18 to 19 as the newest step: it loses the step's name and details, so it cannot go stale again. The policy still says
  `conn: &Connection` for a migration (a `&Transaction` since #938) and `schema_v10_snapshot` (now `schema_v11_snapshot`). Comments and prose, no behaviour.
  - Commit: `docs(schema): fix stale migration comments`

Delivery: this branch's locked worktree; the plan issue before the PR's first review; `/super-review` Full (agy and Vibe); `/finish-pr` to READY. The orchestrator merges.

## Rollout and rollback (for the PR's Deploy section; the operator's steps, not this PR's)

1. Before the release, on a copy of the production store, never on the live one (the check reads every text): the comparing check, with the `sqlite3` CLI (it works in 3.45, older than the image's). If it fails, stop and find the cause before releasing.
2. In the restore drill, with the release image and its own `sqlite3`: upgrade the copy, run the downgrade, open it with rc.13, recall a known fact. The image does not ship the SQL file, so the runbook names where to take it.
3. Rollback: stop the server, `sqlite3 -bail memory.db < downgrade_v21_to_v19.sql`, start rc.13. Exit 0 means done; any other means nothing changed. The `.bak` is only for a damaged
   store: it loses what came after it, and a second upgrade overwrites it.

## Documentation

`docs/design/schema-evolution-policy.md`, in the commit of item 2: a 20 to 21 paragraph (the trigger, its oracles, the command with `-bail`, the comparing check and `rebuild` as the repair);
the 19 to 20 paragraph points to the new file; one rule: a write to `facts` that the triggers cannot see (`SET rowid`, `INSERT OR REPLACE`, a table rebuild) must rebuild the index. No public API changes, so no sample.

## Testing

Unit and integration tests, as the items say; the CLI and server suites also replay the newest step on a current schema. No Postgres test: its text index is a generated column.
Mutants that must turn a test red: `OF content` (the column test), no `rebuild` in the downgrade (the downgrade test), no `facts_fts_ad` (the walk).

## Verification

- The commands of the items, then the full `AGENTS.md` matrix, since the on-disk schema changes. Skipped, their inputs being untouched: the image build and the plugin's gate.
- `git diff -- '*.snap'` shows the lines that item 2 names and no other.
- By hand, with a store the CLI wrote: the documented downgrade command exits 0 and gives version 19, in step.
- Drain time for the PR: a throwaway program, not committed, completes 5,000 embeddings through the storage port on the base and on the head. The gap is several-fold, so a shared host is enough; the PR says so.
