# feat(cli): list the nightly job's runs and show what a proposal holds (#1365)

## Outcome

`memory-engine-cli nightly list` prints the runs the store keeps, newest first, and `memory-engine-cli nightly show <run>` or `show <unit>/<position>` prints one run's units, or one held proposal with the memories it names. Both read the store's file read-only, as `status` does: no route, no token, no store lock, and they run beside the server. Nothing can be applied, rejected or reverted yet.

## Constraints

- ADR-0022 §9: "`memory-engine-cli` lists and shows reports, applies or rejects a held proposal, and reverts an applied one. It asks the running server through an operator route bound to loopback; it does not take the store lock."
- #1123, carried from #1289: "A proposal's address is `<unit id>/<position in held>`; a dry run's proposals have none."
- The operator route has no token; authentication is settled in the plan of `apply` and `reject` (orchestrator, 2026-12-28). So this slice adds no route. **It departs from ADR-0022 §9 for the two read commands,** which read the file as `status` does (`read_last_nightly`); the ADR gets a line under "As built".
- `status` shows the last run only (`crates/memory-engine-cli/src/commands/status.rs:49`); every unit of every run is kept in `nightly_units(id, run, home, report)`, and a run's own record (trigger, end, waiting) only for the last run (`config`, `LAST_RUN_KEY`). So an older run is shown without them.
- A run's key is its time to the microsecond, as `nightly_units.run` holds it; `status` prints seconds. `list` prints the key itself, so that `show <run>` takes it back.
- A memory's text is shown only by `show <unit>/<position>`, on the terminal of whoever can already read the file.

## Implementation sequence

- [ ] **1. The store reads.** `crates/me-backend-sqlite/src/store/nightly.rs`: `runs(conn) -> Vec<RunLine>` (one line per `run`: its key, its units, its failed units, its held proposals and its observations, the sum of each unit's `observed_total`, not the length of the truncated list; `GROUP BY run ORDER BY run DESC`, the counts from the report's JSON), `units_of(conn, run) -> Vec<RunUnit>` (`WHERE run = ?1 ORDER BY id`; `latest_units` stays as it is, for `read_last_nightly`) and `unit(conn, id) -> Option<RunUnit>`. `crates/me-types/src/types/nightly.rs`: `RunLine { run: String, units, failed, held, observed }`. Failing tests first, in the same file's tests: `the_runs_are_listed_newest_first_with_their_counts` (three runs written with `insert_unit`, one with a failed unit, one with two held proposals, one whose `observed_total` exceeds its listed observations) and `the_units_of_an_older_run_are_read` (which `latest_units` cannot do: it stops at the first row of another run), red then green with `cargo test -p me-backend-sqlite --all-features --lib nightly`. Commit: `feat(storage): read the nightly job's kept runs and units`.
- [ ] **2. The engine's read-only functions.** Each opens as `read_last_nightly` does (read-only, schema checked, never migrating) and reads everything it returns inside one read transaction, so an erasure or a run in progress cannot give a mixed answer.
  - `crates/me-types/src/types/facts.rs`: `MemoryKind::of_metadata(&serde_json::Value) -> MemoryKind` holds the rule, and `MemoryKind::of(fact)` calls it, so the proposal reads the kind as `recall` does without a whole `Fact`.
  - `crates/me-types/src/types/nightly.rs`, all `Serialize`: `KeptRun { run: String, last: Option<NightlyRun>, units: Vec<RunUnit>, names: RunNames }` (`last` is the run's own record, kept for the last run only); `Proposal { unit: i64, position: usize, held: ReportedDelta, memories: Vec<ProposalMemory> }`; `ProposalMemory { id: FactId, found: Option<FoundMemory> }`; `FoundMemory { content: String, kind: String, home: String, active: bool }`, where `kind` is `MemoryKind::label()` and `found` is `None` for a memory erased since. `memories` holds, for a held `Promote`, its one fact; for a held `Supersede`, the old fact then the new one; for any other delta, nothing (the delta itself is in `held`).
  - `crates/memory-engine/src/engine/nightly.rs`: `read_nightly_runs(db) -> Result<Vec<RunLine>>`, which adds the last run from `LAST_RUN_KEY` when no unit of it is kept yet (a run that found nothing to do, or one that has started and committed no unit), with zero counts; an older run with no unit left no trace and is not listed. `read_nightly_run(db, run) -> Result<Option<KeptRun>>`, `None` for a key that names neither a kept unit's run nor the last run. `read_nightly_proposal(db, unit, position) -> Result<Option<Proposal>>`, which reads each named memory by one direct projection of `facts` (`id, content, metadata, scope_id, t_expired`): the status connection has no embedding dimension, so `FactStore` is not used. `crates/memory-engine/src/lib.rs` re-exports the three beside `read_last_nightly`.
  - Tests: `a_proposal_is_read_with_the_memories_it_names` (a `Promote` and a `Supersede`, old then new; a captured, a remembered and an unmarked memory; an expired one is `active: false`), `an_erased_memory_is_named_and_not_found`, `a_position_past_the_held_list_is_none`, `an_older_run_is_read_without_its_own_record`, `the_last_run_is_listed_before_its_first_unit`; `cargo test -p memory-engine --lib nightly`. `tests/redaction_write_paths.rs` classifies the three as reads; `docs/reference/api.md` lists them (its parity test). Commit: `feat(engine): read a kept run and a held proposal without an engine`.
- [ ] **3. The commands.** `crates/memory-engine-cli/src/commands/nightly.rs`: `NightlyArgs` gains an optional subcommand, `list` and `show <what>`; with none, today's behaviour (ask the server for a run) is unchanged, flags included. `--dry-run` and `--operator-port` belong to the run request: clap refuses them with `list` or `show`. `crates/memory-engine-cli/src/main.rs`: `Commands::Nightly` passes the optional `--db` on, and its help says which of the three needs it; `list` and `show` refuse to run without it, a run request still needs none.
  - `show` takes a run's key as `list` prints it, or `<unit>/<position>`, and refuses anything else with a sentence. A key that names no kept run, a unit that is not kept and a position that holds nothing each exit 1 with a sentence (`no kept run <key>`, `no proposal at <unit>/<position>`).
  - Output, in the three formats, every text from the store through `escape_controls`. `list`: one line per run (table), `run=<key> units=… failed=… held=… observed=…` (plain), the `RunLine`s (JSON). `show <run>`: the units through the printer `status` uses for the last run; the run's own line (trigger, end, waiting count) is printed when `last` is there and replaced by `run <key>` when it is not; plain prints `nightly.run=<key>` and omits the three keys; JSON is the `KeptRun`, `last` null. `show <unit>/<position>`: the address, the kind (`promote`, `retire a copy`), the ground, and each memory as `#id [kind, home, active|gone] text`, or `#id [erased]`; JSON is the `Proposal`.
  - Tests in `crates/memory-engine-cli/tests/nightly.rs`: `list_prints_every_kept_run` (three formats), `show_prints_a_run_as_status_prints_the_last` (the last run and an older one, three formats), `show_prints_a_proposal_with_its_memories` (three formats, an erased memory, a text with a control character), `show_refuses_what_it_cannot_find` (an unknown run, a unit that is not kept, a position past the list, a malformed address: exit 1 and a sentence), `list_and_show_run_beside_a_writer_and_never_migrate` (a held `StoreLock`; a store at an older schema is refused by both and left as it was), `a_run_request_still_needs_no_db_and_keeps_its_flags` (and `list --dry-run` is refused); `cargo test -p memory-engine-cli --test nightly`. Commit: `feat(cli): list the nightly job's runs and show a proposal`.

## Documentation

`docs/reference/cli-inspector.md` (under `nightly`: the two commands, the address, the lock table: both read-only; the SQL query it gives for every run's units goes, the commands replace it), `docs/reference/mcp-server.md` (the nightly job: the review loop now starts with `list` and `show`), ADR-0022 "As built": the read commands read the file, the route is for what writes.

## Testing

Unit tests for the reads, CLI tests for the three formats and for running beside a writer, named in each item. No route is added, so no server test. Not tested: a store with thousands of runs. `list` and `show <run>` read the whole of `nightly_units`, which has no index by run; #1353 bounds the table, and this slice adds no schema step.

## Verification

Every command of "Verify" in `AGENTS.md` on the final head, unpiped. Skipped: the image build (no change to `Containerfile`, `.containerignore` or `Cargo.lock`), the plugin's gate (untouched).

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
