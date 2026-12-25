# fix(consolidation): keep consolidation and the dream cycle inside one visibility class (#1277)

## Outcome

A caller can run the dream cycle over one visibility class, apply its report, and list the class's near pairs, through four new facade
methods. Such a unit cannot read, compare or write outside its class. It retires nothing on similarity and never proposes to retire a memory
the user wrote. Every guard refuses with a typed error or takes the delta out; none falls back to the whole store. The existing library entry
points behave as today, the server still runs none of this, and `memory-engine-cli consolidate` refuses a store the memory service has written.

## Constraints

- One visibility class per run unit in both pipelines: the snapshot, the window and the prior memories shown to a proposer are those of the unit's class; `user` memories are context only for another class's unit.
- No Home meet or no Audience left: the derived memory is not produced.
- Similarity nominates and never retires: in the service, pass 1 lists near pairs and expires nothing; passes 2 and 3 are not run by the service.
- A memory the user wrote is never proposed for retirement (#829).
- The library's embedded behaviour is unchanged unless a caller asks for the class-scoped mode, or the change is stated as a break.
- Contradiction and isolation fixtures exist first and fail on `main`.
- Out of scope: the in-server job, the reports and the review commands (later slices of #1123).
- Design: ADR-0022 §1, §3 to §6 and ADR-0021 §10, both accepted. No schema change.

## Evidence (run against `ccf6b72`'s code, through the public API)

- `consolidate` over two projects with near-identical memories expired the second project's memory, and a memory with no capture marker (one the user wrote).
- `LlmDreamCycle` was handed both projects' windows and the other project's pinned memory in one prompt.
- `DefaultDreamCycle` made one cluster of three memories from two projects; the apply filed the promoted copy at root, which ADR-0021 §3 says is never a Home.

## What a unit could reach, and what closes it

| # | Path across classes | Guard | Item |
| --- | --- | --- | --- |
| 1 | A malformed class: root, a legacy node, a project with a `user` that is not its parent, swapped ids | `VisibilityClass`: private fields, one constructor that checks the shape of stored nodes. It does not check who asks: the store has one owner (ADR-0021) | 2 |
| 2 | An empty scope list, which `list_pinned_facts` and `list_undreamt_facts_in_period` read as all scopes | the lists come only from `VisibilityClass`, which always holds a Home | 5 |
| 3 | A delta or a `processed_ids` entry that names another class's fact, a `user` one included | the apply refuses the report and writes nothing | 4 |
| 4 | A memory moved by `set_level` between the run and the apply | the same check, on the write connection a move also needs | 4 |
| 5 | A new fact filed elsewhere; `Promote`, always filed at root today | refused; filed at the unit's Home | 4 |
| 6 | The shared keys `last_dream_cycle_at` and `dream_cycle_history` (it holds fact ids) | a unit neither reads nor writes them | 4, 5 |
| 7 | The caller-write cursor, the dedup watermark, the consolidation generation | a unit never reads or writes them | 5, 6 |
| 8 | The methods a cycle receives: `query`, `list_active_facts`, `get_fact`, `outcome_counts` read every scope; `prune`, `consolidate`, `promote` write every scope | a unit gets its own context, which refuses these seven | 5 |
| 9 | `outcome_counts_batch` with foreign ids | the ids are first narrowed to the class | 5 |
| 10 | A unit's report applied under another class | `UnitReport` carries its class, in private fields | 5 |
| 11 | Passes 1 to 3: expiry on cosine, majority scope, root summary | `near_pairs` takes no generator and has no write | 6 |
| 12 | The CLI on the service's own store, which the docs recommend today | refused | 7 |

One crossing is allowed on purpose: a project or bucket unit reads the pinned `user` memories, and may derive from them into its own class
(`user` ∧ X = X, case C19).

## Implementation sequence (one PR, `Fixes #1277`)

- [ ] **1. Fixtures, red on `main`.** `tests/visibility_class_test.rs` (new), its `[[test]]` entry in `crates/memory-engine/Cargo.toml`.
  - Homes `user:alice`, `user:alice/project:p`, `user:alice/project:q`; one vector per text prefix; captured means metadata `{"capture":"final_message"}`.
    Three helpers, `near`, `run_unit` and `apply_unit`, hold the only calls under test. They first call today's `consolidate`, `run_dream_cycle` and
    `apply_cycle_report`; items 5 and 6 change those bodies and no assertion. Assertions read the store, the deltas and `is_err()`, so they compile on `main`; item 4 pins the typed errors.
  - `near_identical_memories_of_two_homes_both_stand`; `a_correction_and_the_memory_it_corrects_both_stand` (one number changed, equal importance; listed as one pair);
    `a_user_written_memory_is_never_proposed_for_retirement` (merged with its captured near-duplicate; quarantined after three negative outcomes);
    `a_proposer_sees_one_class_and_the_user_pins`; `a_merge_group_that_straddles_classes_is_not_produced` (a stub cycle merges a memory of P with one of Q: after the run and the apply both stand and no merged fact exists);
    `a_memory_moved_after_the_run_is_refused`; `a_promotion_stays_in_its_home` (and the shared cycle keys stay unset); `a_unit_cycle_cannot_reach_the_store`.
  - Red: `cargo test -p memory-engine --all-features --test visibility_class_test`: 8 failed. The output goes in the PR body.
  - Commit: `test(consolidation): pin class isolation and retirement fixtures`
- [ ] **2. The class.** `crates/me-types/src/types/{scope,mod}.rs`, `crates/memory-engine/src/engine/cognitive.rs`, `crates/memory-engine/src/lib.rs`, `tests/redaction_write_paths.rs`.
  - `VisibilityClass { home: i64, user: i64 }`, no `Default`, no `Deserialize`; `VisibilityClass::of(home: &ScopeNode, user: &ScopeNode)`. `user` is a `user:` node under root;
    `home` is that node, a `project:` node directly under it, or an `unscoped:` node under root. Anything else is refused.
    `readable()` gives the Home, then `user` when it is another node.
  - Facade: `async fn visibility_class(&self, home: i64, user: i64) -> Result<VisibilityClass>`, both nodes read from the store; `ConflictError::ScopeLabel` or `NotFound`.
  - Its doc says that Audiences are not stored yet, so a class is a Home today, and that ADR-0021's stage 2 must extend this type.
  - Red, a table: `a_class_is_one_home_under_one_user`. `cargo test -p me-types a_class_is`.
  - Commit: `feat(types): add VisibilityClass, checked against stored scope nodes`
- [ ] **3. What may be retired.** `crates/me-types/src/types/facts.rs`, `crates/memory-engine-mcp/src/tools/recall.rs`; assertions added to the tests of `crates/memory-engine-mcp/src/adapters/claude_code/{claude_mem,claude_memory}.rs` and `crates/memory-engine/src/bootstrap/memory_dir.rs`.
  - `MemoryKind` moves from `recall.rs` to `me-types`, re-exported where it was: ADR-0022 §5 defines user-written by what `recall` calls remembered, so one function answers both. `MemoryKind::is_captured()`, true for
    `FinalMessage` and `CompactionSummary` and for no kind added later without a decision, is the one test items 4 and 5 use. Protected: `remember`, memory files, claude-mem rows, unknown markers, and a derived memory that carries no capture marker. `dream_cycle` is no sign of a derived one: the apply stamps it
    on every processed fact, the user's included. The doc says the kind trusts stored metadata: no tool lets a client set it, an embedded caller can.
  - Red: `only_a_known_capture_marker_is_captured` (absent, null, a number, an unknown string, `dream_cycle` present). The importers' tests, which already pin the metadata they write, gain its kind: remembered for memory files and claude-mem rows,
    final message for what `claude_memory.rs` sends through the capture route. `cargo test -p me-types -p memory-engine-mcp -p memory-engine --all-features`.
  - Commit: `refactor(types): move MemoryKind down, so recall and the job agree on what the user wrote`
- [ ] **4. The apply guard.** `crates/me-storage/src/consolidation.rs`, `crates/me-backend-sqlite/src/sqlite/consolidation.rs`, `crates/me-cognitive/src/apply.rs`, `crates/me-types/src/error.rs`, `crates/me-test-support/src/{atomic,lib}.rs`.
  - The port's `apply_cycle_deltas_atomic` gains `class: Option<&VisibilityClass>`; `None` is today's behaviour. A break for an outside storage backend only.
  - With a class: the one closure that looks facts up refuses a `scope_id` other than the Home, so every delta and `processed_ids` pass through it; a new fact's scope must be the Home;
    `Quarantine`, `Supersede.old_id` and `Synthesize.sources` need `is_captured`; `Promote` files at the Home; the two shared cycle keys are not written. The `dream_cycle` mark still is, in the same transaction: it alone keeps the next run
    from adjusting a score or promoting a memory twice.
    The port's doc requires these checks and the writes to see one state: SQLite has it from its single write connection; a backend with concurrent writers must check inside the transaction.
    Errors `CycleError::OutsideClass` and `CycleError::UserWritten`. One foreign or moved fact refuses the whole report: the unit runs again.
  - Red, in the backend battery: `apply_cycle_deltas_atomic_stays_in_its_class`: each delta variant and `processed_ids` with a fact of Q, then of `user`; the three retirements of an unmarked fact;
    a new fact at root; each a typed error, store unchanged. Then an all-P report applies, its promotion at P, the shared keys unset. `cargo test -p me-test-support --all-features apply_cycle_deltas`.
  - Commit: `feat(cognitive)!: refuse a cycle report that leaves its visibility class`
- [ ] **5. The unit run.** New `crates/me-cognitive/src/unit.rs`; `crates/me-cognitive/src/{lib,cognitive}.rs`, `crates/memory-engine/src/engine/cognitive.rs`, `crates/memory-engine/src/lib.rs`, `crates/me-types/src/error.rs`, `crates/me-traits/src/lib.rs` (doc), `crates/memory-engine-mcp/clippy.toml`, `tests/redaction_write_paths.rs`.
  - `UnitCtx` implements `DreamCtx` over the storage port and the class: the window from `&[home]`, open since the beginning, because the `dream_cycle` mark already leaves out what was processed, minus the facts whose validity has ended, as in item 6, which `UnitCtx` drops after the read (the port's period is an overlap); `outcome_counts_batch` for the ids that `get_facts` admits in the Home; the other seven methods return
    `CycleError::UnitCapability`. `run_unit_cycle` takes no `&dyn DreamCtx`, so the whole-store methods are not in reach. Pinned context comes from `readable()`.
  - After the run, a delta that retires a memory not read back as captured and in the Home is taken out of the report, with one log line that names the ids. `UnitReport` (the class and the report) lives in `unit.rs`, has private fields, no public constructor and no `Deserialize`.
  - Facade: `run_unit_cycle(&self, class: &VisibilityClass, cycle: &dyn DreamCycle) -> Result<UnitReport>`; `apply_unit_report(&self, unit: &UnitReport) -> Result<ApplyResult>`, through the redaction gate of `apply_cycle_report` (#1024).
  - `clippy.toml` refuses both in the server, as it does the others. The two shipped cycles do not change: they read only through their context.
  - Red, in `unit.rs`: `a_second_run_selects_nothing` (after an apply; a fact added since is selected), `a_fact_whose_validity_ended_is_not_selected`. Green: they pass, and the item 1 command gives 6 passed, 2 failed (the near-pair tests).
  - Commit: `feat(cognitive): run a dream cycle inside one visibility class`
- [ ] **6. Pass 1 as a finder.** `crates/me-consolidate/src/{lib.rs,pipeline/dedup.rs}`, `crates/me-types/src/{limits.rs,types/consolidation.rs}`, `crates/memory-engine/src/{lib.rs,engine/consolidation.rs}`, `crates/memory-engine-mcp/clippy.toml`, `tests/redaction_write_paths.rs`.
  - `near_pairs(&self, class: &VisibilityClass, config: &ConsolidationConfig) -> Result<NearPairs>`; `NearPairs { pairs: Vec<NearPair { older, newer, similarity }>, complete: bool }`. No write, no config key.
  - It loads with the port's `list_filtered_facts_by_importance`, filtered to the Home, to unpinned facts and to what is valid now, with a limit of `MAX_FACTS_FOR_DEDUP + 1`. So only the class's vectors load and `facts.rs` is not touched.
    That listing also returns facts still waiting for their vector, by importance: the finder first compares the count it got with the cap, then drops those and sorts by id. The largest Home in production holds 7,447 facts.
  - Pinned facts are left out, as pass 1 does: a promoted copy has its source's vector. The cosine test with its tolerance becomes one function that both use. It runs in `spawn_blocking`.
  - Newest first. Over `MAX_FACTS_FOR_DEDUP` it compares nothing; at `MAX_NEAR_PAIRS = 50_000` it stops. Both say `complete: false`: many identical one-word messages would otherwise grow the list quadratically.
  - Red: `near_pairs_list_each_pair_once_newest_first`, `near_pairs_stop_at_a_cap_and_say_so`, `near_pairs_skip_pinned_and_vectorless_facts`. `cargo test -p me-consolidate near_pairs`. Green: the item 1 command gives 8 passed.
  - Commit: `feat(consolidate): list the near pairs of one class and expire nothing`
- [ ] **7. The CLI refuses the service's store.** `crates/memory-engine-cli/src/{db.rs,commands/consolidate.rs}`, `crates/memory-engine-cli/tests/consolidate.rs`.
  - `consolidate` runs over the whole store and applies at once, retirements included, and `docs/reference/mcp-server.md` tells the owner to run it on the service's store. It now exits with an error naming #1123 when the service has written
    the store: an event of source `mcp` (every tool call leaves one; `idx_events_mcp_call` covers it) or a row in `lifecycle_receipts` (every capture and upload does). Scope labels are not the test, since an embedded store may use the same ones.
    A program that writes through the library's capture API (`record_lifecycle_event`, `import_backfill`) files under Homes as the service does, and its store is refused too.
    Read under the lock on a read-only connection, as `peek_schema_version_from_db` does, before a migration or a model call; a store too old to have the table (schema 17 or older) predates capture, so its `mcp` events decide. A stated break, for such stores alone.
  - Red: `a_store_the_service_has_written_is_refused_untouched` (one case per mark; the file's bytes unchanged), `an_embedded_store_with_user_scopes_still_runs`. `cargo test -p memory-engine-cli --all-features --test consolidate`.
  - Commit: `fix(cli)!: refuse to consolidate the memory service's store`
- [ ] **8. Documentation**, below. Commit: `docs(consolidation): document the class-scoped unit and its guards`

## Approving this plan also decides

1. **The CLI command is refused on the service's store** (item 7), with no flag to pass it, until the job slice gives the owner reports to review. Without item 7 the command the docs recommend stays a way across every project.
2. **Imported claude-mem observations count as the user's**, by ADR-0022 §5's own words (no capture marker), so the job will never propose to retire one. Changing that later is one line in `MemoryKind`; a memory retired by a wrong default is harder to get back.
3. **This slice does not hold proposals back; it has nobody to show them to.** `run_unit_cycle` returns them unapplied, and `apply_unit_report` applies all of a report, retirements of captured memories included, because calling it is the approval.
   Holding them for the owner (ADR-0022 §4) is the job slice's. That slice must also settle a gap: read strictly, §5 gives neither a model's merge nor a quarantine on repeated negative outcomes an accepted ground.

## Left out on purpose

- The state ADR-0022 §1 keeps per class (window watermark, caller-write cursor, cycle history). It belongs to the job, and a unit is correct without it: the mark selects the window, no guarded unit exists, and the shipped cycles use the history
  only to number themselves (a unit's `cycle_id` is 0 until then).
- An incremental finder: each call compares the whole class. The job slice adds it with that state.
- A report of the retirements taken out (§5: "a conflict with it is reported"): the job slice's reports hold it; here it is a log line.
- A marker for derived memories: until the job slice adds one, those without a capture marker count as the user's and are never retired.
- Exact duplicates as proposals, `t_invalid` for corrections, segment units, the framing of a prompt as quoted data (#957).
- A `meet` function: every source of a unit is in one Home, so there is nothing to compute.

## Documentation

`docs/advanced/dream-cycle.md` (the unit, with an example; what it takes out and refuses); `docs/advanced/consolidation.md` (`near_pairs`, with an example; passes 2 and 3 are for embedded use);
`docs/reference/api.md` (four rows, checked by `api_doc_parity`); `docs/reference/redaction.md`; `docs/reference/cli-inspector.md` (the refusal); `docs/reference/mcp-server.md`, "Derived jobs" (it no longer recommends the command).

## Testing

Unit tests for the class, the marker and the finder; the backend battery for the apply; integration tests through the facade; the CLI by subprocess. Unchanged behaviour: every existing test passes and no existing assertion changes;
calls to the changed port method only gain `None`. C19's lane rows wait for stored Audiences. No model runs: a recording proposer stands in, since the property is what it is shown.

## Verification

The whole `AGENTS.md` matrix, unpiped, one build at a time under the lane's lock, the fuzz build included. Skipped: the image build (no `Containerfile` or `Cargo.lock` change) and the plugin gate (no plugin file). By hand once: a call to each
new method from the server crate gives a `disallowed_methods` error. `git diff --name-only origin/main...HEAD` lists nothing under `crates/me-backend-sqlite/src/{store,search}`, held by #1228. Both branches add lines to
`crates/me-test-support/src/lib.rs`, `tests/redaction_write_paths.rs` and `docs/reference/mcp-server.md`: the later one rebases.
