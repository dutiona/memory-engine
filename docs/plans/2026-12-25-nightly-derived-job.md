# The nightly derived job, deterministic and off by default (#1289, slice 3 of #1123)

## Outcome

Started with `--nightly-at HH:MM`, the server runs ADR-0022's job once a night over the session segments that ended since
the last run, one unit per visibility class, and `memory-engine-cli nightly [--dry-run]` asks the running server for the
same run without the store lock. A unit applies rescorings by itself, holds promotions and exact duplicates as proposals,
lists every other near pair, and keeps its report; `status` shows the last run and each session that ended without a
summary. A session start always goes first. Without the setting there is no task, no listener and no write. No path of
this slice expires, supersedes, merges or pins a memory, and no kept report holds a memory's text.

What the owner will see, read in the code and not yet run: the first reports hold many promotions (captured memories have
equal importance, so every dense cluster passes the 75th percentile in `DefaultDreamCycle::run`), and "rescoring applies
by itself" applies almost nothing, because nothing in the server records an outcome signal today.

## Constraints

From #1289, ADR-0022 and the owner:

- Off by default. No model (owner, 2026-12-25). Nothing is retired or merged without his approval.
- Once a night at a configured time, over the segments that ended since the last run, as units of one visibility class.
- A segment is marked once its units have run; a late event does not clear the mark; a second run does not redo it.
- On demand, the CLI asks the running server, without the store lock. A dry run produces the report and applies nothing.
- A unit runs the deterministic backend through `visibility_class`, `run_unit_cycle` and `near_pairs` (#1285).
- Rescoring and outcome tags apply by themselves; promotions and exact duplicates (identical text after whitespace and
  case folding) are held as proposals; every other near pair is an observation.
- Every unit's report is kept: read, applied, held, refused, observed, each with its ground, the backend and the time.
- The report flags each segment that ended without a summary.
- A memory waiting for its first vector is held back by the embedding queue's state, not by a missing-vector test.
- A session start during a run still answers within its deadline (`BUILD_DEADLINE`, 2,500 ms), on a slow disk too.
- A unit fails alone. The mark and the kept report are a schema step (21 to 22) with its way back.
- Not here: `list`, `show`, `apply`, `reject`, `revert` (slice 4), a model, the segment reader, the cold tier, the
  promotion gate, ordering by recall history (ADR-0022 §7). The smallest slice he can use; no speculative option.

## Decisions

ADR-0022 works as written. Two readings are recorded in it by item 10: its per-class watermark, cursor and history (§1)
need no stored value here, because the `dream_cycle` mark says what a class has left and the kept units are its history;
and `Quarantine` on negative outcomes has no accepted ground under §5, so it is shown and never proposed.

1. **How the job yields.** It works in steps: one segment's read, one unit's read and comparison, one unit's write.
   Before each step it waits until no session start is being read. If a start arrives during a reading step, the step is
   dropped and begun again once the start is served: a dropped read stops within 1,000 SQLite instructions
   (`SqliteBackend::block_read`, `CHECK_EVERY`, #1266). A start never waits for the write lock (its only write follows
   its answer, #1228), so a write step is not interrupted; it is kept short by the bound below.
   The count of starts in flight is tied to the `Claim` value: raised when one is made (a repeated read makes none) and
   lowered by its drop. Accepted: a comparison already on the blocking pool ends by itself (at most 256 memories against
   their Home, processor only), and starts that never stop hold the job off, which is the rule asked for.
2. **What bounds a step.** A unit reads at most `MAX_UNIT_FACTS` = 256 unprocessed memories of its Home; the rest waits
   for the next run, and `nightly` on demand takes the next share at once. This bounds the clustering (256² comparisons)
   and the write (256 marked rows). The largest production Home held 7,447 memories on 2026-12-25: about 30 runs.
   The near-pair step is not bounded by 256: it reads every unpinned memory of the Home with its vector (up to
   `MAX_FACTS_FOR_DEDUP`, 50,000), once per unit, which is why a class gets one round per run. It is the long read of
   the night and the one the rehearsal watches. Its comparison is bounded: only pairs with a member the unit read are
   compared (256 times the Home's size), where `near_pairs` compares every two (27.7 million for that Home) and the job
   would throw the rest away. `near_pairs_of` is `near_pairs` with that restriction, behind the same class guard; its
   loop walks the members only, each against the Home.
   The outcome count must not read the event log: `count_outcome_signals_batch` filters `events` on `event_type`, which
   has no index, so step 22 adds a partial one.
3. **How it is measured.** (a) A test holds a start in flight and shows that no step begins, and that a start arriving
   during a long read is answered while the read is dropped (the SQL path; the comparison is bounded above). (b) A query
   added to `docs/reference/recall-log.sql` reads from the recall log, for a run's window, the starts it overlapped,
   how many were late (`context timed out` or `context lexical fallback`) and the worst `duration_ms`. The count is
   approximate (a start that began before the window and was still being read is missed), which is enough to compare
   a run with its baseline. (c) Before the job is turned on in production, a rehearsal on the production disks (Rollout, step 3), read with that
   query. **Pass:** no late start during a run that the run without the job does not also have, and a worst
   `duration_ms` under 2,500. No test in the repository stands in for a slow disk; the job ships off, so the rehearsal
   gates turning it on, not the merge.
4. **Where it lives.** One unit is the facade's (`crates/memory-engine/src/engine/nightly.rs`): it needs both
   `me-cognitive` and `me-consolidate`, siblings that cannot call each other. The run (order, yield, schedule, route) is
   the server's (`crates/memory-engine-mcp/src/nightly.rs`): only it knows of session starts. `me-backend-postgres`
   implements neither port trait touched here.
5. **The one write.** A unit decides first, reading only, then commits once: the applied deltas, the `dream_cycle` marks
   of every memory it read, the marks of its finished segments and its report, in one transaction. A held proposal is
   therefore neither lost (it commits with the mark) nor made twice (a marked memory is not read again). The
   transaction refuses any delta that is not `AdjustScore` or `TagOutcome`. `AddFact`, which ADR §4 allows at night, is
   not on the list yet: no backend of this slice makes one and nothing checks its provenance. A unit that read nothing
   still commits its record: that is what marks its segments.
6. **Segments, Homes and the mark.** A segment's Homes are the scopes of its events and the current scopes of the active
   memories made from them (a `remember` at user level during project work gives a second Home). A late event whose key
   falls inside an ended segment's bounds counts as its own, as does the memory it made. A segment is marked in the
   commit of the last of its Homes to succeed in the run. A segment with a memory still waiting in the embedding queue
   is left unmarked and counted. A memory the embedder refused for good has no vector: no unit reads it and it holds no
   segment back; it is the `failed` count `status` already shows for the embedding queue. A Home whose latest kept unit
   was full or failed is taken again by the next run, besides the new segments. Limit, documented: a memory that
   arrives in a Home with no pending segment and no backlog (an import, a late event, a tool-only client) waits until
   a segment next ends there.
7. **Segments without a summary.** Among the segment's main-agent `prompt`, `tool_use`, `stop` and `compact` events
   (the payload's `kind`, not `event_type`), take the last by order key. None: not flagged. A completed stop with a
   non-empty message, or a compact (it stored a summary): not flagged. A stop with outcome `api_error`: flagged `error`.
   Anything else: flagged `went_on` (a crash is one). It reads the events, not `final_key`, which a late final message
   never updates and a `session_end` always exceeds.
8. **The operator route.** A second listener on `127.0.0.1:<port>`: the setting is a port, so no other address can be
   written. Production serves `/mcp` on `0.0.0.0` inside its container and a forwarder can present outside traffic as
   local, so a peer check on the shared listener would prove little. Two paths with no body, `POST /nightly/run` and
   `POST /nightly/dry-run` (a mistyped dry run is a 404, never a run). No token: the server keeps only token hashes, and
   whoever reaches the container's loopback can already open the database file. The route does write in this slice
   (rescorings, marks, reports): outside a container, any local process can start a run. A request that carries an `Origin`
   header is refused, so no web page can start a run. One run at a time: a second request gets 409, and a scheduled
   run that finds one in progress is skipped.
9. **The schedule.** `--nightly-at HH:MM` (`MEMORY_MCP_NIGHTLY_AT`), in UTC: one meaning all year. A night missed by a
   stop is not caught up; unmarked segments are the queue, so it is late, never lost. Flags and variables only, as
   `--listen` has: production sets no TOML file, and an older release would refuse an unknown TOML section.
10. **The way back.** One file, as today: `downgrade_v21_to_v19.sql` becomes `downgrade_v22_to_v19.sql`, takes a store
    at 20, 21 or 22 back to 19 (one at 19 is left as it is), and fails on any other version. It keeps the column, the
    table and the two new indexes: releases at 19 and 21 name their columns and ignore the rest, and dropping the
    reports would lose the held promotions for good, since their memories stay marked. A release at 21 then migrates
    the store forward at its start, as it does any store at 19: its backup, the index of step 20, the trigger of 21.
11. **`clippy.toml`.** No entry is removed. The server never calls the seven forbidden methods; it calls the facade's
    new `prepare_unit` and `commit_unit`, which are listed too and allowed in one function by `#[expect]`;
    `near_pairs_of` is listed and allowed nowhere.
12. **Dry run.** The same path with the commit skipped. Its reports go back in the answer and nothing is kept, the
    last-run value included, so slice 4 can never apply a dry run's proposal.

**Shared with slice 4.** It reuses, unchanged: the `nightly_units` rows and the `UnitRecord` type; a proposal's address,
`<unit id>/<position in held>`, stable because a row is never rewritten; the held `CycleDelta` itself, ready for
`apply_unit_report`'s checks; `before`, the importance before an applied rescoring, without which a clamped one cannot be
reverted; the listener, its router and the `nightly` command. Left to it: the decision on a proposal (its own table and
schema step), the readers behind `list` and `show`, and authentication, which it must settle before `apply` joins the route.

## Implementation sequence (one PR, `Fixes #1289`, `Refs #1123`)

- [ ] **1. Name what a night may apply by itself.** `crates/me-types/src/types/cycle_report.rs`, `crates/me-types/src/error.rs`.
  - Red: `only_a_score_and_an_outcome_tag_apply_unreviewed` builds all seven variants and expects `true` for two.
    `cargo test -p me-types --all-features applies_unreviewed`
  - Change: `CycleDelta::applies_unreviewed(&self) -> bool`, a `matches!` on `AdjustScore` and `TagOutcome`, so a new
    variant is refused until someone lists it; `CycleError::NeedsApproval`.
  - Green: same command. Commit: `feat(types): name the deltas a night may apply by itself`
- [ ] **2. A bounded unit that asks the queue and keeps what it refuses.** `crates/me-types/src/limits.rs`,
  `crates/me-storage/src/graph.rs`, `crates/me-backend-sqlite/src/{store/facts,sqlite/graph}.rs`,
  `crates/me-cognitive/src/unit.rs`, the port's other callers, `crates/me-test-support/src/graph.rs`.
  - Red: `a_unit_takes_at_most_its_bound_and_the_next_takes_the_rest`, `ended_memories_never_fill_a_units_share`,
    `a_refused_retirement_is_in_the_unit_report` (unit.rs); `a_memory_waiting_in_the_queue_is_held_back` (facts.rs: a
    queue row beside a real vector is not selected; one the embedder refused for good is not selected either, having
    no vector). `cargo test -p me-cognitive -p me-backend-sqlite --all-features unit`, then the same with `undreamt`.
  - Change: `list_undreamt_facts_in_period` gains `limit: Option<usize>`; the others pass `None`. Its SQL keeps
    `HAS_VECTOR`, which keeps an empty vector out of a cosine, and adds `NOT EXISTS (SELECT 1 FROM embed_queue q WHERE
    q.fact_id = facts.id AND q.failed_at IS NULL)`, which is what holds a waiting memory back. `UnitCtx` passes
    `Some(MAX_UNIT_FACTS)` and the window's end as both bounds, so SQL selects what is valid now and the Rust `retain`
    goes. `UnitReport` gains `refused() -> &[CycleDelta]` (what `keep_what_may_be_retired` only logs today; the log
    line goes) and `more() -> bool` (the bound was reached). The predicate is in the SQL every caller shares, so
    `run_dream_cycle` and the CLI's `consolidate` also leave out a memory that has a vector and a pending queue row:
    its vector is about to change. The order stays importance, then id: within one importance a Home is taken oldest
    first.
  - Green: same, and `cargo test -p memory-engine --all-features --test visibility_class_test`.
    Commit: `feat(cognitive): bound a unit, hold back what the embedding queue holds, keep what it refuses`
- [ ] **3. Schema 22 and its way back.** `crates/me-backend-sqlite/src/store/schema/{mod,ddl,migrations,tests}.rs`, its
  `snapshots/`, `downgrade_v21_to_v19.sql` renamed `downgrade_v22_to_v19.sql`.
  - Change, with no data moved (`ADD COLUMN` only when `pragma_table_info` lacks it, as `migrate_v17_to_v18` does):

    ```sql
    ALTER TABLE lifecycle_segments ADD COLUMN dreamt_at TEXT;
    CREATE TABLE IF NOT EXISTS nightly_units (
        id     INTEGER PRIMARY KEY,
        run    TEXT    NOT NULL,
        home   INTEGER NOT NULL,
        report TEXT    NOT NULL CHECK(json_valid(report))
    );
    CREATE INDEX IF NOT EXISTS idx_nightly_units_home ON nightly_units(home, id);
    CREATE INDEX IF NOT EXISTS idx_events_outcome ON events(event_type) WHERE event_type = 'OutcomeSignal';
    ```

    `run` and `home` repeat two values of the report, so that the last run's rows and each Home's latest row are found
    without parsing a report: the last run's rows are read from the highest id down, and the index gives each Home's
    latest row without reading the table.
  - The way back, two commits. First a defect this step would make reachable: run on a store it does not know (22,
    today), the file drops `idx_facts_home`, widens the trigger, leaves the version where it was and exits 0. It now
    fails, inside its transaction, unless `schema_version` is one it knows (19, where it changes nothing, 20 or 21).
    Then the rename: it knows 22 too, leaves the four new objects in place and says so in its header.
  - Red: `migrate_v21_to_v22_adds_the_mark_the_reports_and_the_index` (an ended segment written at 21 survives,
    unmarked); `fresh_vs_migrated_nightly_converge` (the altered table by `PRAGMA table_xinfo`);
    `the_outcome_count_reads_its_index` (`EXPLAIN QUERY PLAN` names `idx_events_outcome`);
    `the_way_back_refuses_a_schema_it_does_not_know` (nothing changed); `the_downgrade_gives_back_v19_and_migrates_again`
    extended (from 22, with a marked segment and a kept unit: after the file, a segment inserted with the v19 column
    list, then the migration: mark and report intact; its loop over 21, 20 and 19 stays). `all_nine_indexes_created`
    goes from 43 to 45.
    `cargo test -p me-backend-sqlite --all-features schema`
  - Green: same command, the DDL goldens reviewed. Commits: `fix(storage): the downgrade refuses a schema it does not
    know`, `feat(storage): add schema 22, the nightly job's segment mark and kept reports`
- [ ] **4. What an ended segment asks of the night.** New `crates/me-types/src/types/nightly.rs`;
  `crates/me-storage/src/lifecycle.rs`; `crates/me-backend-sqlite/src/{store,sqlite}/lifecycle.rs`;
  `crates/me-test-support/src/lifecycle.rs`.
  - Change: `Lifecycle::pending_segments() -> Result<Vec<i64>>` (ended, `dreamt_at IS NULL`, by id) and
    `Lifecycle::segment_work(id) -> Result<SegmentWork>`, with `SegmentWork { segment: i64, homes: Vec<i64>, waiting:
    bool, no_summary: Option<NoSummary> }` and `enum NoSummary { WentOn, Error }`. Both read through `block_read`, so
    they stop when dropped. A segment's events are its session's (`idx_events_session`; machine, kind and key are
    payload members, so the session's events are read and filtered in Rust) whose machine is the segment's and whose
    rebuilt `OrderKey` lies in `[start_key, last_key]`, as in `write_segment_uptake`. Its memories are the active facts
    whose `source_event_id` is one of them, or the call record one of them links in `lifecycle_receipts.call_event`
    (the indexed copy, which also holds the links older than the payload member). `waiting` is
    `embed_queue::waiting_among` over those memories. Decisions 6 and 7.
  - Red: `only_ended_unmarked_segments_are_pending`; `a_remember_at_user_level_gives_the_segment_two_homes`;
    `a_remember_linked_by_its_receipt_alone_is_found`; `a_segment_without_a_memory_keeps_its_events_home`;
    `a_queued_memory_makes_its_segment_wait` (released by its vector; not held by a refused one);
    `a_segment_without_a_summary` (a table: final message last; prompt after it; tool call after it; `api_error` last;
    an empty completed stop last; a compact last; a subagent's tool call after it; a session end after it; a late
    final message; only a session start). `cargo test -p me-backend-sqlite --all-features segment`
  - Green: same command. Commit: `feat(lifecycle): read what an ended segment asks of the nightly job`
- [ ] **5. The one write.** `crates/me-types/src/types/nightly.rs`, `crates/me-storage/src/consolidation.rs`,
  `crates/me-backend-sqlite/src/sqlite/consolidation.rs`, new `crates/me-backend-sqlite/src/store/nightly.rs`,
  `crates/me-test-support/src/atomic.rs`.
  - Types: `UnitRecord { run, home, backend, started_at, ended_at, failed: Option<String>, read: Vec<FactId>, more,
    segments: Vec<i64>, no_summary: Vec<(i64, NoSummary)>, applied, held, refused: Vec<ReportedDelta>, observed:
    Vec<Observation>, observed_total, pairs_complete }`; `ReportedDelta { delta: CycleDelta, ground: String, before:
    Option<f64> }`; `Observation { facts: Vec<FactId>, similarity: Option<f32>, ground: String }`. `failed` is an error
    class, never a message, which may quote a memory. Grounds are fixed phrases.
  - Change: `ConsolidationStore::commit_nightly_unit(class: VisibilityClass, record: &UnitRecord, embed_dim, registry)
    -> Result<i64>` owns the unit's single transaction. It refuses an applied delta that is not `applies_unreviewed`
    (`NeedsApproval`) or that names a memory outside `record.read`, checks each named memory as
    `apply_cycle_deltas_atomic` does (active, filed at the class's Home: `OutsideClass`), notes each `before`, applies
    `record.applied`, marks `record.read`, sets `dreamt_at` on each of
    `record.segments` (each update must change one ended, unmarked row) and inserts the row. `class` is not optional.
    It reuses the checks and the apply code of the two variants and `mark_dream_cycled`; if that needs a function
    moved out of `apply_cycle_deltas_atomic`, the move is its own commit and that method's behaviour does not change.
    It inherits none of the `AddFact`, `Promote` or retirement paths, writes neither `last_dream_cycle_at` nor
    `dream_cycle_history`, and notifies no index, since no vector changes.
    `ConsolidationStore::keep_failed_unit(&UnitRecord) -> Result<i64>` inserts the row alone: a unit can fail before
    it has a class. `ConsolidationStore::nightly_backlog() -> Result<Vec<i64>>`: the Homes whose latest row
    (`idx_nightly_units_home`) says `more` or `failed`.
  - Red, in `sqlite/consolidation.rs`: `a_night_refuses_what_needs_approval` (a `Quarantine` among `applied`:
    `NeedsApproval`, every table as it was); `a_delta_on_a_memory_the_unit_did_not_read_is_refused`;
    `a_unit_that_names_another_home_is_refused_whole`;
    `a_unit_whose_report_cannot_be_kept_applies_nothing` (a trigger aborts the insert: no score, no mark);
    `an_applied_score_keeps_its_value_before` (a clamped one); `a_unit_that_read_nothing_still_marks_its_segments`;
    `the_backlog_is_each_homes_latest_full_or_failed_unit`. `cargo test -p me-backend-sqlite --all-features nightly`
  - Green: same, and the unchanged `cargo test -p me-cognitive -p me-backend-sqlite --all-features apply`.
    Commits: `refactor(storage): share the checks of a score and an outcome tag` (only if a move is needed),
    `feat(storage): commit a nightly unit with its report and its segments' marks`
- [ ] **6. One unit in the facade.** New `crates/memory-engine/src/engine/nightly.rs`; `src/engine/{mod,consolidation}.rs`,
  `src/lib.rs`; `crates/me-consolidate/src/{lib.rs,pipeline/dedup.rs}`; new `tests/nightly_unit_test.rs`, registered
  under `[[test]]` in `crates/memory-engine/Cargo.toml`.
  - First, its own commit: `near_pairs_of(class, config, members: &[FactId]) -> Result<NearPairs>`, in `me-consolidate`
    and on the facade, lists only the pairs with a member in `members`. `compute_near_pairs` gains `members:
    Option<&HashSet<FactId>>`: with a set, its outer loop walks the members only and its inner loop every memory, and
    a pair of two members is taken once, by the member with the higher id. A memory is never paired with itself, and
    `older` and `newer` go by id, whichever loop found the pair. `near_pairs` passes `None` and stays what it is.
    Red: `only_the_members_are_walked` (dedup.rs: 3 members among 100 memories give at most 3 × 99 inner iterations,
    counted; a pair of two members is listed once; no memory is paired with itself; the older member has the lower id).
    `cargo test -p me-consolidate --all-features near_pairs`
  - Change: `prepare_unit(class, run: Timestamp) -> Result<PreparedUnit>` (private fields, no constructor; `record()`
    reads it) runs `run_unit_cycle` with `DefaultDreamCycle::with_defaults()`, then, only if something was read,
    `near_pairs_of` over the memories it read, with the default configuration. It reads the members of the listed
    pairs once (`get_facts`, filtered to the Home) for their text, kind, validity start and mark; a pair one of whose
    members that read no longer finds (moved or retired since the listing) is dropped. It sorts what the two calls
    gave, first match first:

    | Finding | Goes to | Ground |
    | --- | --- | --- |
    | a retirement the unit took out (`UnitReport::refused()`) | refused | it names a memory the user wrote |
    | `AdjustScore`, `TagOutcome` | applied | recorded outcomes |
    | `Promote` | held | the most important of N similar memories |
    | `Quarantine` | observed | 3 or more negative outcomes, no positive one; no accepted ground to retire |
    | a near pair of identical folded text | held as `Supersede { old_id: copy, new_id: kept }` | identical text |
    | any other near pair | observed, with its similarity | similar, not identical |

    Any other delta fails the unit: no backend of this slice makes one.
    A pair counts when one member was read by this unit and the other was read by it or already carries the mark, so
    a pair is reported once, by the unit that reads its later member. Folding: `split_whitespace`, joined by one
    space, lowercased. The copy kept is the one the user wrote, else the older (`t_valid`, then id); two copies the
    user wrote are observed, never held; one proposal per copy, naming the oldest kept. Of the observed pairs the 200
    most similar are kept, with the total.
    `commit_unit(&PreparedUnit, finished: &[(i64, Option<NoSummary>)]) -> Result<UnitRecord>` checks `ensure_writable`
    and hands the record to `commit_nightly_unit`, which owns the transaction. It does not go through `apply_gated`:
    that gate ends in a transaction of its own, which would apply the deltas a second time, and a record holds no
    text to scrub. `fail_unit(home, run, class_of_error: &'static str)` keeps the failure. `pending_segments`,
    `segment_work`, `nightly_backlog`, `keep_nightly_run(&NightlyRun)` (one `config` value, `nightly_last_run`) and
    `read_last_nightly(db) -> Result<Option<(NightlyRun, Vec<(i64, UnitRecord)>)>>` (read-only, as `read_quarantined`:
    the value, then the rows from the highest id down while `run` is that run's) are thin.
    `NightlyRun { run, trigger, ended_at: Option<Timestamp>, waiting }`.
  - Red, `cargo test -p memory-engine --all-features --test nightly_unit_test`:
    `a_night_expires_supersedes_and_pins_nothing` (a Home with a cluster, two identical texts, a copy with one number
    changed and a memory with three negative outcomes: every fact keeps its `t_expired`, `t_invalid`, `is_pinned` and
    text; the counts of facts, edges and lineage rows are equal); `the_same_text_is_held_and_a_changed_number_is_only_observed`;
    `the_users_own_copy_is_never_the_one_retired`; `a_third_copy_adds_one_proposal`; `a_second_unit_proposes_nothing_again`;
    `a_backlog_over_the_bound_is_taken_run_after_run`; `a_memory_moved_between_prepare_and_commit_fails_the_unit`
    (nothing written); `no_memory_text_reaches_a_kept_report` (every memory holds a sentinel; no cell of
    `nightly_units` and no `config` value does).
  - Green: both commands. Commits: `feat(consolidation): list the near pairs of some memories of a class`,
    `feat(engine): prepare and commit one unit of the nightly job`
- [ ] **7. The run in the server: session starts first, a unit fails alone, dry run.** New
  `crates/memory-engine-mcp/src/nightly.rs`; `src/{lib,context}.rs`, `src/context/flight.rs`, `clippy.toml`; new
  `tests/nightly.rs`, `tests/common/mod.rs`.
  - Guard first: list `prepare_unit`, `commit_unit` and `near_pairs_of` in `clippy.toml` ("ADR-0022: the job is
    `nightly.rs`'s; no tool and no machine route runs it") and reword its header. The one function that calls them carries
    `#[expect(clippy::disallowed_methods, reason = "…")]`: deleting an entry leaves the expectation unfulfilled,
    which `-D warnings` refuses. The expectation covers the first two only.
  - Change: `Shared` counts the starts being read in a `watch` channel: raised where `Claim::take` makes a claim (a
    repeated read makes none), lowered by its drop. `run_once(job, trigger, dry_run)`: list the pending segments;
    `segment_work` for each, skipping and counting those that wait; the set of Homes, theirs and `nightly_backlog()`'s,
    by scope id; per Home `visibility_class(home, user)`, `prepare_unit`, then `commit_unit` under `in_flight.read()`,
    held for the commit alone. A unit that read nothing still commits; a segment that waits is in no unit's `finished`. Each reading step runs in a spawned task that
    is aborted when a start arrives and begun again after `quiet()`; `quiet()` also comes before every step. An error
    or a panic becomes `fail_unit(.., error_class(&e))` and the run goes on; the unit's segments stay unmarked and its
    row says failed, so the next run takes its Home again. The last-run value is written at the start (`ended_at`
    null) and at the end.
  - Red, in `src/nightly.rs`, `cargo test -p memory-engine-mcp --all-features --lib nightly`:
    `no_step_begins_while_a_start_is_read` (a claim is held: no unit row; released: one);
    `a_repeated_read_does_not_hold_the_job` (the count is back at zero);
    `a_unit_that_errors_or_panics_fails_alone` (the other Home's unit is kept, the first has its error class, its
    segments stay unmarked and the next run takes them); `a_segment_of_two_homes_is_marked_when_both_ran`;
    `a_second_run_does_nothing_more` (also after a late event); `a_full_unit_puts_its_home_on_the_next_run`;
    `a_dry_run_changes_no_byte` (`store_bytes`), with the proposals a run then holds. In `tests/nightly.rs`,
    `cargo test -p memory-engine-mcp --all-features --test nightly`: `a_start_stops_the_nights_read` (one read
    connection, a Home whose scan outlasts the build deadline through `slow_vectors`: a start of another Home during
    the run answers `memory: OK`, and the run still ends with its unit).
  - Green: both commands and `cargo clippy -p memory-engine-mcp --all-targets --all-features -- -D warnings`.
    Commit: `feat(mcp): run the nightly units, giving way to session starts`
- [ ] **8. Turning it on: the setting, the schedule, the operator listener.** `crates/memory-engine-mcp/src/{main,http,nightly}.rs`,
  `tests/{nightly,server_process,http_shutdown}.rs`.
  - Change: `--nightly-at` turns the job on. `--operator-port` (`MEMORY_MCP_OPERATOR_PORT`, default 8098) requires
    it. Both are checked and the port is bound before the store opens, so a bad value migrates nothing.
    `http::serve` takes `nightly: Option<Nightly>` and, with one, spawns the schedule and the operator server in its
    `JoinSet`; `operator_router(job)` has the two routes and no other state; `router` is untouched. The schedule
    compares the wall clock with `next_run(now, at)` at least once a minute, so a suspended host does not shift it.
    A requested run is spawned, so a client that hangs up cancels nothing. With the job on, the start creates the
    owner's `user:` scope, which `visibility_class` needs.
  - Red: `next_run_is_the_next_utc_occurrence` (before, at and after the minute; over midnight);
    `a_time_off_the_grammar_is_refused` (`24:00`, `2:30`, `02:30Z`); `the_operator_listener_is_on_loopback_only`
    (lib). `the_machine_listener_never_serves_the_night` (401 without a token, 404 with one);
    `the_operator_listener_serves_nothing_else` (`/mcp` and the three other routes answer 404 there);
    `a_second_request_during_a_run_is_409`; `a_request_with_an_origin_is_403` (`--test nightly`).
    `without_the_setting_nothing_listens_and_nothing_runs` (with 8098 taken, a server without `--nightly-at` starts
    and serves; with it, the server exits and an older store stays unmigrated; `--operator-port` alone refuses to
    start) (`--test server_process`). `a_night_write_never_lands_after_the_stop` (`--test http_shutdown`).
    `cargo test -p memory-engine-mcp --all-features`
  - Green: same command. Commit: `feat(mcp): schedule the nightly job and serve its operator route on loopback`
- [ ] **9. The CLI: `nightly`, and the last run in `status`.** `crates/memory-engine-cli/{Cargo.toml,src/main.rs}`,
  `src/commands/{mod,nightly,status}.rs`, `tests/{nightly,status}.rs`, the root `Cargo.lock`.
  - Change: `memory-engine-cli nightly [--dry-run] [--operator-port <port>]`, the port read from the server's own
    variable, so `podman exec` needs no argument. Async `reqwest` 0.12 (already locked through
    `memory-engine-embed`), `.no_proxy()` so a proxy in the environment never carries the call off the host, no
    timeout. The address is always `127.0.0.1`. It opens no store and takes no lock. One function prints the command's
    answer and `status`' block (JSON adds a `nightly` object or null; plain adds `nightly.<key>=` lines):

    ```text
    nightly job: last run 2026-12-26T01:15:00Z (schedule), ended 01:16:40Z; 14 segments marked, 1 waiting; 2 units, 1 failed
      user:alice/project:p: 41 read, 0 applied, 2 held, 0 refused, 5 observed; more to read
        held 17/0: promote memory 812: the most important of 4 similar memories
        held 17/1: retire memory 77 for memory 45: identical text
        no summary: session 0b6c1f on laptop, segment 3: ended on an error
      unscoped:laptop: failed: storage
    ```

    Without a run: `nightly job: never ran`. A run with no `ended_at`: `did not finish`. Labels go through
    `escape_controls`. The counts come from the run's rows. `status` shows the last run only: earlier runs' held
    proposals stay in `nightly_units` and, until slice 4, are read with the query the documentation gives.
  - Red, `cargo test -p memory-engine-cli --all-features --test nightly --test status`:
    `nightly_runs_beside_a_held_store_lock` (a test holds the `StoreLock`; a `wiremock` server answers);
    `a_dry_run_asks_for_a_dry_run`; `a_proxy_in_the_environment_is_ignored`; `a_busy_and_an_absent_server_are_told_apart`
    (409 and a refused connection exit 1 with one line each); `status_shows_the_last_run_in_every_format`;
    `status_says_never_before_the_first_run`; `status_says_a_run_did_not_finish`.
  - Green: same command. Commit: `feat(cli): ask the server for a nightly run and show the last one`
- [ ] **10. Documentation**, as listed below. No executable behaviour; its check is the Sphinx build of Verification.
  Commit: `docs: the nightly job, its setting, its report and its way back`

Delivery, after item 10: the worktree exists (`.worktrees/feat-1289-nightly-derived-job`, locked); this plan is archived as
its plan issue before the first review bind; the branch is pushed as one PR; `/super-review` runs at the confirmed Full
gate (two makers); `/finish-pr` reports READY; the owner, or the orchestrator on his delegation, squash-merges.

## Left out on purpose

A TOML section and an `enabled` key; a proposals table and any decision state (slice 4); a retention rule for
`nightly_units`; the reports and the marks in the JSON export (as the recall log; after an `import` the segments are due
again and their memories stay marked, so undecided proposals are gone: the SQLite export and the backup keep them); a
tally of session starts in the run's value (the recall log has them); a cancel flag in the near-pair comparison; a cap
on segments per run (the first run reads every ended segment's events once, in yielding steps: 6,205 segments in
production on 2026-12-25).

## Documentation

- `docs/reference/mcp-server.md`: "Derived jobs: off in the server" becomes "The nightly job": the two settings, UTC, a
  missed night, what applies and what is held, the bound of 256 and the backlog, how it yields, the operator listener
  (never publish or proxy it; why it has no token), how to turn it off, the module list. First use: set the variable,
  restart, `nightly --dry-run`, read it, `nightly`, then leave the schedule on. That rescoring has no input yet, and
  that a memory the embedder refused is never read by a unit.
- `docs/reference/recall-log.sql`: the query of decision 3 (b), over a run's window.
- `docs/reference/cli-inspector.md`: `nightly` with the sample above, the `status` lines and JSON keys, `nightly` among
  the commands that take no lock, what `export` does not carry, and the query that lists the held proposals of earlier
  runs from `nightly_units`.
- `docs/design/schema-evolution-policy.md`: the v21→v22 paragraph, its oracles, the renamed downgrade file, what it
  keeps and why, and that an older release then migrates forward by itself.
- `docs/design/adr/0022-nightly-derived-job.md`: a dated "As built (#1289)" note: the two readings under Decisions and
  `AddFact` not yet applied, with a link to `mcp-server.md`. ADR-0020 §8 points to ADR-0022.
- `docs/advanced/dream-cycle.md` (the bound, `refused()`, a queued memory left out for every caller, the link to the
  renamed heading), `docs/reference/api.md` and
  `crate-layout.md` (new methods and modules), `docs/reference/redaction.md` (a report holds no memory text).
- Rustdoc with `# Errors` and `# Examples` on every new public item.

## Testing

Each test is named in the item that owns its code, written first and seen red. Unit and integration levels apply; there
is no end-to-end harness for a night beside real sessions, which the rehearsal covers. Time is never slept for in the
logic tests: the next run is a pure function and "a start is being read" is a claim the test holds.

| Acceptance line of #1289 | Proven by |
| --- | --- |
| Off by default | 8 `without_the_setting_nothing_listens_and_nothing_runs` |
| On a schedule; the mark; a late event; no redo | 8 `next_run_…`; 7 `a_second_run_does_nothing_more`, `a_segment_of_two_homes_…`; 5 `a_unit_that_read_nothing_…` |
| On demand without the lock; dry run | 9 `nightly_runs_beside_a_held_store_lock`; 7 `a_dry_run_changes_no_byte` |
| Deterministic, inside one class; nothing retired | 5 `a_night_refuses_what_needs_approval`, `a_unit_that_names_another_home_…`; 6, its first five tests |
| A kept report; `status` | 5 `a_unit_whose_report_cannot_be_kept_applies_nothing`; 9 `status_shows_the_last_run_in_every_format` |
| Sessions without a summary | 4 `a_segment_without_a_summary`; 9 |
| First vectors | 2 `a_memory_waiting_in_the_queue_is_held_back`; 4 `a_queued_memory_makes_its_segment_wait` |
| Session starts come first | 7 `no_step_begins_while_a_start_is_read`, `a_start_stops_the_nights_read`; the rehearsal |
| A unit fails alone | 7 `a_unit_that_errors_or_panics_fails_alone` |
| Schema step with its way back | 3 |
| Documented | 10 |

Mutants to run once by hand, each expected red, then reverted: pass no class to the commit's checks (5,
`another_home`); bind `Ipv4Addr::UNSPECIFIED` (8); put a memory's text in a ground (6, `no_memory_text…`); remove
`quiet()` (7).

## Verification

1. The whole matrix of `AGENTS.md` § Verify, unpiped, fuzz build included: the schema, the storage port and the facade's
   API change. `Cargo.lock` changes, so the image build and both `--version` runs apply too. Expected: every command
   exits 0, `cargo test --workspace --all-features` ends with 0 failed.
2. `cargo clippy --workspace --all-targets --all-features -- -D warnings`, then once with the `#[expect]` of
   `nightly.rs` removed: it must fail on `prepare_unit` and `commit_unit`.
3. By hand, a server with the setting on a scratch store: capture a session, end it, `nightly --dry-run`, `status`
   (never ran), `nightly`, `status` (the run), `nightly` again (no unit), in the three formats.
4. The downgrade file with the real `sqlite3 -bail` on a copy: 22 to 19, the previous release on it, then the new
   binary again. `PRAGMA integrity_check` says `ok` and the marks and reports are still there.

## Rollout (the job stays off until step 4)

1. **Ship.** The start migrates 19 to 22 after the usual backup and restore drill. No setting is present, so nothing
   else changes.
2. **Count, on a backup copy:** ended segments, and active memories per Home without `$.dream_cycle`.
3. **Rehearse on the production disks, in a window the owner opens:** this release beside the live service, on that
   copy, another port, page cache dropped. 30 session starts 10 s apart with no run (the baseline), then during
   `nightly --dry-run`, then during `nightly` (the first night, every segment due), then SIGTERM during a second first
   night on a fresh copy. Decision 3's numbers decide, and the stop must exit within the 30 s the container allows. On a miss the job
   causes: read a Home for its near pairs in pages by id, with the wait between pages, and rehearse again.
4. **Turn it on:** set `MEMORY_MCP_NIGHTLY_AT` in dutiona/infra, restart, `nightly --dry-run`, read it, let the night
   run, read `status` next morning.
5. **Turn it off:** remove the variable and restart. Marks, reports, held proposals and rescorings stay.
6. **Roll the image back:** stop the server, run `downgrade_v22_to_v19.sql`, start the older image. A release at 21
   migrates forward at its start (its backup, then the index of step 20 over every fact), and its read-only commands
   refuse the store until it has. Nothing captured since the upgrade is lost.

## Approving this plan also decides

1. **Negative outcomes.** A memory with three negative outcomes and no positive one is shown as an observation and
   never proposed for retirement (ADR §5 gives no ground). The other choice: accept that rule as a ground and hold it.
2. **Which identical copy stays.** His own, else the oldest: proposals then never chain when a third copy arrives. The
   other choice, the newest, keeps the date a session start ranks by. Nothing happens before slice 4's `apply`.
3. **Rescoring ships without input.** Nothing in the server records an outcome signal, and a memory is rescored and
   clustered once, on the first run that reads it. What records outcomes is decided separately.
4. **No token on the loopback operator route** in this slice, although a run it starts writes (rescorings, marks,
   reports). In production only a process inside the server's container reaches it. Slice 4 settles authentication
   before `apply` joins it.
5. **The hour** is his, set in dutiona/infra when he turns the job on: recommended 01:15 UTC, clear of the host's backups.
6. **The window** for the rehearsal of Rollout step 3, without which the job is not turned on.
7. **One way back.** Rolling back to the previous release goes through schema 19, so that release migrates again at its
   start (its backup and one index, minutes on the production disks). The other choice is a second file that only
   gives the version back from 22 to 21: an immediate rollback, and one more file and path to keep right.
