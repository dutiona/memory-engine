# fix(nightly): read a session's events once for all its pending segments (#1397)

## Outcome
A nightly run reads the events of a session once for all of its pending segments: e rows for n segments, not n x e. Every segment gets
the answer `segment_work` gives today, and a report lists the same segments in the same order. A reading step that session starts keep
interrupting ends all the same. The reference says what a run reads before its units.

## Constraints
- "A session's events are read once for all of its pending segments: the cost is e for a session, whatever n."
- "The answers are the ones `segment_work` gives today, segment by segment (Homes, waiting, how it ended without a summary, start key)."
- "a test counts the event rows read and holds the count at e for n segments."
- "A read step of the job that keeps being interrupted by session starts ends all the same; a test shows it."
- "The reference says what a run reads before its units."
- Bug fix, one pull request, no schema change. No step begins while a start is being read; a writing step is never interrupted.

## Implementation sequence
Risks, worst first, and the item that retires each:
- **R1, an answer changes silently** (a late event, the same session ID on another machine). Item 1 pins literal answers on today's code.
- **R2, the report's order changes:** ID order today, session by session after. Item 1 pins it, item 3 sorts.
- **R3, a second n x table cost hides behind this one:** no test covers the receipts lookup of `SEGMENT_MEMORIES`. Items 1 and 3 check.
- **R4, a longer step starves.** The measured first run took 1,739 s, most of it on 28,990,595 payloads: about 60 us each. One read of
  all 760,000 events would be about 45 s in one step, the 69,299 of the largest session about 4 s. A step per session reads no more
  events than a step does today.
- **R5, the new rule blunts a test:** `no_read_begins_while_a_start_is_read` relies on a read that restarts for ever. Item 4 rewrites it.

- [ ] **1. Pin today's answers.** Files: `crates/me-test-support/src/{lifecycle,lib}.rs`, and the tests of
  `crates/memory-engine-mcp/src/nightly.rs` and `crates/me-backend-sqlite/src/store/lifecycle.rs`.
  - Contract `the_segments_of_a_session_keep_their_own_work`: `laptop`'s session `s` with segment A (prompts at 0 s and 600 s in Home `p`,
    one queued memory), C (an `api_error` stop at 7,200 s in `q`), D (a completed stop with a message at 14,400 s in `q`), and a prompt
    at 300 s in Home `late` delivered last; between A and C, a prompt of session `s` of `desktop` in Home `d`. End all as idle. Literal
    `SegmentWork` values, each with its literal `start` key (A's is the prompt at 0 s, unchanged by the late event): A `[p, late]`, waiting, `WentOn`; `desktop` `[d]`, `WentOn`; C `[q]`, `Error`; D `[q]`, `None`. One local
    helper `works(be)` fetches the work, today by a loop on `segment_work`.
  - Run test `a_report_lists_each_segment_once_in_id_order`: prompts of sessions `a` and `b` in P at 0 s, then of both at 7,200 s; the
    unit's `record.segments` equals `pending()`, four IDs from interleaved sessions.
  - `the_segment_memory_lookup_reads_the_source_event_index` also asserts `idx_lifecycle_receipts_event`. If that is red, the lookup
    scans the receipts once per segment: fix the query here, in a commit of its own.
  - No red: this is current behaviour. Prove each test bites: break one expected value, see it fail, restore it.
  - Green, all pass: `cargo test -p me-test-support --all-features the_segments_of_a_session`, `cargo test -p me-backend-sqlite
    --all-features the_segment_memory_lookup`, `cargo test -p memory-engine-mcp --lib a_report_lists_each_segment`.
    Commit: `test(storage): pin the work of a session's segments before its read changes (#1397)`
- [ ] **2. One pass per session.** Files: `crates/me-backend-sqlite/src/{store,sqlite}/lifecycle.rs`, `crates/me-storage/src/lifecycle.rs`,
  `crates/memory-engine/src/engine/nightly.rs`, `crates/me-test-support/src/lifecycle.rs`, `docs/reference/api.md`,
  `tests/redaction_write_paths.rs` (`EXEMPT`: `("session_work", "read")`).
  - Port and facade: `async fn session_work(&self, id: i64, listed: &[i64]) -> Result<Vec<SegmentWork>>`: the work of the segments of
    `listed` that belong to the session and machine of segment `id`, in ID order, whatever their mark is now; `NotFound` when no segment
    has this ID. `listed` is the run's one reading of `pending_segments`: as today, a run takes exactly the segments it listed, so one
    that ends after the listing is not read and one that is marked meanwhile still is.
  - Store: `session_work(conn, id)` is `session_work_by(conn, id, rebuilt_key)`; the last parameter, `impl FnMut(&rusqlite::Row<'_>) ->
    Result<OrderKey>`, is called once per event row: the seam of `near_pairs_by`.
  - Red: first write `session_work_by` as a loop that runs `SEGMENT_EVENTS` once per segment. The test
    `a_sessions_events_are_read_once_for_all_its_segments` has 5 ended segments of 4 events, a closure that counts, and
    `assert_eq!(read, 20)`: `cargo test -p me-backend-sqlite --all-features a_sessions_events_are_read_once` fails with 100.
  - Change: the session of `id` by `segment_bounds`; the segments of `listed` in that session by a new `SESSION_SEGMENTS` query
    (`machine`, `session_id` and `id IN (SELECT value FROM json_each(?3))`), each with its `segment_bounds`; one
    pass of `SEGMENT_EVENTS` that gives a row to every segment with `start <= key && key <= last`; then, per segment, `SEGMENT_MEMORIES`
    and `waiting_among`. `SEGMENT_EVENTS`, `SEGMENT_MEMORIES` and `no_summary` do not change.
  - `the_session_reads_use_their_indexes`: `EXPLAIN QUERY PLAN` of `SEGMENT_EVENTS` names `idx_events_session`, that of `SESSION_SEGMENTS`
    says `SEARCH lifecycle_segments`. The counter sees the rows SQL returns, not those it scans.
  - `a_session_read_takes_the_listed_segments_alone`: a session with three ended segments, the first two listed; the second is marked
    after the listing and the third ended after it: `session_work` returns the first two. `works(be)` now goes session by session; its expected values stay.
  - Green, all pass: the command above, item 1's, and `cargo test -p memory-engine --all-features --test api_doc_parity --test
    redaction_write_paths`. Commit: `fix(storage): read a session's events once for all its pending segments (#1397)`
- [ ] **3. Run by session, drop `segment_work`.** Files: item 2's, `crates/memory-engine-mcp/src/nightly.rs`, `tests/nightly_unit_test.rs`.
  - `run_once`: `listed` is the one reading of `pending_segments`, kept as it is; a `BTreeSet` of the same IDs says what is left. While
    the set has a first ID (read, not removed), one `self.read` of `session_work(id, &listed)`; the segments it returns leave the set
    and are counted as waiting or kept, as today; then `id` itself leaves the set too, so the loop ends whatever a read returns (a
    segment deleted meanwhile is `NotFound`, the run's error as today). Then `segments.sort_unstable_by_key(|s| s.segment)`.
  - Red: leave the sort out first; `cargo test -p memory-engine-mcp --lib a_report_lists_each_segment` fails on the order.
  - Delete `segment_work` from the store, backend, port, facade, `api.md` and `EXEMPT` (the tripwire never reports a stale name). The
    store tests' `work(h, segment)` picks its segment out of `session_work`; `a_segment_without_a_summary` first ends its session with
    `end_idle_segments`, since only ended segments are read; the `NotFound` assertions move to `session_work`, and the contract
    test `an_ended_segment_is_pending_with_its_work` (`crates/me-test-support/src/lifecycle.rs`) asks `session_work` too.
  - Green: `cargo test --workspace --all-features` passes; `git grep -nw segment_work -- crates tests docs/reference` prints nothing.
    Commit: `fix(mcp): take the nightly work session by session (#1397)`
- [ ] **4. An interrupted step ends.** File: `crates/memory-engine-mcp/src/nightly.rs`.
  - Red: `a_read_that_starts_keep_interrupting_still_ends` calls `store.job.read` with a step that counts its attempts, panics past the
    100th, takes a `Claim`, sleeps 50 ms holding it and returns its attempt number from 0. Expected `Ok(GIVES_WAY)`; today `cargo test
    -p memory-engine-mcp --lib a_read_that_starts` fails with `Err(Failed("panic"))` and does not hang.
  - Change: `const GIVES_WAY: u32 = 3`; `read` counts its cancelled attempts, and the arrival branch of its `select!` gets the
    precondition `if interrupted < GIVES_WAY`. Each attempt, the last included, still waits for `quiet()` and looks at the fence.
  - Rewrite `no_read_begins_while_a_start_is_read` on `read` itself: with a claim held, `timeout(Duration::ZERO, job.read(step))` errs
    and the step was never called; with it dropped, the read answers. Prove it bites: remove `quiet()` from `read`, see red, restore it.
  - The same test, while the fourth attempt sleeps: another task takes a `Claim` and drops it within the test's timeout. The job holds
    nothing a start waits for; it only shares the read pool with it.
  - Green: `cargo test -p memory-engine-mcp --all-features --lib` (every library test, these two included) and `cargo test -p memory-engine-mcp --all-features --test
    nightly a_start_stops_the_nights_read` (a served store, one start, a real read dropped) pass.
    Commit: `fix(mcp): end a reading step that session starts keep interrupting (#1397)`
- [ ] **5. The reference.** File: `docs/reference/mcp-server.md`, as below. Prose only: no failing test. Green: `uv run --locked sphinx-build
  -b html -W --keep-going -E docs docs/_build` exits 0. Commit: `docs(mcp): say what a nightly run reads before its units (#1397)`

## Documentation
- `mcp-server.md`, "What a run does", a new second paragraph: before its units a run reads the IDs of the ended segments it has not
  marked; for each session that has one, every event of that session on its machine, once whatever the number of its segments, and the
  active memories made from those segments' events; the backlog; then what orders the Homes, the recall log included.
- "Turning it on and off": the first run reads every event of each session with an ended segment, once (today's sentence is false).
- "Session starts come first": the step is "the read of one session". A reading step gives way to three starts; its fourth attempt begins
  when no start is being read and runs to its end. Only starts that overlap without a gap still hold the job off.
- "Limits": a segment with no Home makes each run read its session's events again; "a segment's work" becomes "a session's".
- `api.md`: the `session_work` row replaces `segment_work`'s. `crates/memory-engine-mcp/clippy.toml`: no entry. It lists what runs a
  derived job; `session_work` only reads, like `segment_work` and `pending_segments`, which are not listed.

## Testing
Answers: item 1's tests, same expectations across items 2 and 3. Cost: the counted test and the query plans, no timing assertion.
Interruption: item 4's two tests, and the served `a_start_stops_the_nights_read` for a single start. Not tested: a session start served
while a real, long SQL read of the job's fourth attempt runs; the reads are per session now (seconds at most), and the reference says that
the two then share the read pool. Starts that overlap without a gap still hold the job off: a limit of the rule, said in the reference.

## Verification
- The whole "Verify" block of `AGENTS.md`, unpiped, on the final commit: the port and the facade's API change. Skipped, their files being
  untouched: the image build and the plugin gate.
- Outside the repository, by the lane's orchestrator and before the job is switched on anywhere: a second dry run on a copy of a real
  store, with this change. The pull request gives its time beside the first one's (1,739 s) and no name from the store. If the run is
  not clearly shorter, it is profiled and this plan amended before the merge.

## Decisions
1. **One call per session,** keyed by any of its pending segments. One call for everything would be one step over the whole history, begun
   again at each start, then holding a read connection to its end. `pending_segments` keeps its signature.
2. **`segment_work(id)` goes.** The run is its only caller outside tests; kept, it is a second path to the quadratic read.
3. **Counted at the key reader,** once per event row. Another machine's rows under the same session ID are filtered in SQL, uncounted.
4. **Three interruptions, then to the end:** no clock, at most three attempts lost. Accepted: a start in the fourth shares the read pool.
5. **Segments are not assumed disjoint:** `step` keeps them so, a restored snapshot may not. Keys against bounds stay n x e, in memory.
