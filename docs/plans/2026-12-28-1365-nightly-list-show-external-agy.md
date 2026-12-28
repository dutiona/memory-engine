Reviewer: agy (gemini-4-hydrogen-medium) via agy-review-round.py, one clean-slate reading

~~~~~~~~
[Antigravity Review] [BLOCKER] Item 1 (`crates/me-backend-sqlite/src/store/nightly.rs:51-68`): `units_of(conn, run)` cannot be "`latest_units` made public under that name". `latest_units` is already `pub fn`, and its query selects `ORDER BY id DESC` and `break`s on the first row where `run != run`, so calling it for any older run immediately breaks and returns `[]`. Smallest fix: keep `latest_units` (or update `read_last_nightly` at `crates/memory-engine/src/engine/nightly.rs:423`) and implement `units_of(conn, run)` with `WHERE run = ?1 ORDER BY id ASC`.

[Antigravity Review] [BLOCKER] Item 2 (`crates/me-types/src/types/nightly.rs:95-103`): `read_nightly_run(db, run) -> Result<Option<RunReport>>` cannot rebuild `RunReport.run` (`NightlyRun`) with "no trigger shown" for an older run. `NightlyRun.trigger` is `NightlyTrigger` (non-optional: `Schedule | Request`), and `waiting: usize` is also only stored on `LAST_RUN_KEY`, not in `nightly_units`. Smallest fix: either return a separate `KeptRun` struct from `read_nightly_run` with `trigger: Option<NightlyTrigger>` and `waiting: Option<usize>`, or make those fields optional on `NightlyRun` (checking `status --format json` compatibility).

[Antigravity Review] [HIGH] Testing (`crates/me-backend-sqlite/src/store/schema/ddl.rs:246-251, 324`): the plan claims "the read is one indexed scan of `nightly_units`", but `nightly_units` has only `idx_nightly_units_home ON nightly_units(home, id)` and no index on `run`. Both `runs(conn)` and `units_of(conn, run)` will perform full table scans. Smallest fix: drop the "indexed scan" claim in Testing (acceptable while #1353 bounds the table) or add a schema migration creating `idx_nightly_units_run ON nightly_units(run, id)`.

[Antigravity Review] [MEDIUM] Items 2 & 3 (`crates/me-types/src/types/nightly.rs`, `docs/reference/cli-inspector.md:247`): `Proposal` (and its memory-entry struct) is not yet defined and item 2 does not name `crates/me-types/src/types/nightly.rs` as its home. More importantly, `cli-inspector.md:247` notes that a proposal's memory may have been `erase`d (hard-deleted from `facts`), whereas item 2 assumes every named memory has text, kind, Home, and active/gone status. Also, `FactStore::get` requires `embed_dim` (unavailable on `open_status_connection`), so `read_nightly_proposal` must query `facts` columns directly. Smallest fix: define `Proposal` in `crates/me-types/src/types/nightly.rs` with optional text/kind/Home (or an explicit `Erased` state) when `facts` has no row, and specify the direct SQL projection.

[Antigravity Review] [MEDIUM] Items 2 & 3 (`crates/memory-engine/src/lib.rs:193`, `crates/memory-engine-cli/src/main.rs:94-96, 179-181`): two required files are omitted from the plan. In `memory-engine`, `engine::nightly` is `pub(crate)` (`crates/memory-engine/src/engine/mod.rs:47`), so the three new functions must be re-exported in `crates/memory-engine/src/lib.rs:193`. In `memory-engine-cli`, `main.rs:179` currently calls `commands::nightly::run(args, cli.format)` without `db`, so `main.rs` must pass `db: Option<&Path>` and update the `Commands::Nightly` help text (`main.rs:94-95`). Smallest fix: add both files to items 2 and 3.

[Antigravity Review] [LOW] Items 1, 3 & Documentation (`crates/memory-engine/src/engine/nightly.rs:429`, `crates/memory-engine-cli/src/commands/nightly.rs:88`, `docs/reference/cli-inspector.md:231-245`): (1) `nightly_units.run` stores `to_utc_micros()` while `nightly::print_table` prints `to_utc_seconds()`; specify that `list` prints the exact `run` key (`to_utc_micros()`) so `show <run>` matches `WHERE run = ?1`. (2) Documentation places "(the SQL query for every run's units goes)" under `docs/reference/mcp-server.md`, whereas the SQL query is actually in `docs/reference/cli-inspector.md:231-245` (`mcp-server.md:1080` only links to it).

REVIEW COMPLETE
~~~~~~~~

## Resolution

Reviewer: agy (`gemini-4-hydrogen-medium`), one clean-slate reading, 2026-12-28.

1. **Blocker, `units_of` cannot be `latest_units` renamed.** Accepted: `latest_units` stops at the first row of another run. `units_of` is its own read, `WHERE run = ?1 ORDER BY id`, with a test on an older run; `latest_units` stays.
2. **Blocker, an older run has no trigger and no waiting count to rebuild a `RunReport` from.** Accepted: `read_nightly_run` returns a `KeptRun` whose `last` holds the run's own record only for the last run; `NightlyRun` and `status`'s JSON are unchanged.
3. **High, "one indexed scan" is untrue: no index by run.** Accepted by cutting the claim. No index is added: #1353 bounds the table.
4. **Medium, `Proposal` is undefined, a named memory may be erased, and `FactStore` needs a dimension.** Accepted: the types are named with their home, an erased memory is `found: None`, and the read is a direct projection.
5. **Medium, `lib.rs` and the CLI's `main.rs` are missing from the files.** Accepted: both are in items 2 and 3.
6. **Low, the run's key is to the microsecond while `status` prints seconds; the SQL query is in the CLI reference.** Accepted: `list` prints the key, and Documentation names the right file.

Second reviewer: Codex (`gpt-6.1-terra`, medium), one clean-slate reading of the text above the first Resolution, 2026-12-28.

7. **High, a run with no unit is not listed.** Accepted: `read_nightly_runs` adds the last run from its own record; an older run with no unit left no trace, which the plan states.
8. **High, the kind cannot be read from five columns with `MemoryKind::of`.** Accepted: the rule moves to `MemoryKind::of_metadata`, which `of` calls; the proposal carries the kind's label.
9. **High, no snapshot across the reads of one answer.** Accepted: one read transaction per public read, as `read_last_nightly` has. No test interleaves a writer: the tests cannot place a write between two statements of one transaction.
10. **Medium, which observation count.** Accepted: the sum of `observed_total`, with a unit whose total exceeds its list.
11. **Medium, acceptance lines without a named test.** Accepted: the CLI tests name the missing address, the schema refusal for both commands, the escaped text and the three formats.
12. **Medium, an older run has no stated output.** Accepted: stated for the three formats, with the error for an unknown run.
13. **Medium, which memories a proposal names, and the JSON.** Accepted: one fact for a promotion, old then new for a retirement, none for another delta; the types are `Serialize`.
14. **Low, the run request's flags with a subcommand.** Accepted: refused by clap, tested.
15. **Low, `more` in `RunLine`.** Accepted: cut.
