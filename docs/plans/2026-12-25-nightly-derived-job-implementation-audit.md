# Implementation audit, pre-review: the nightly derived job (#1289)

Plan: `docs/plans/2026-12-25-nightly-derived-job.md`, SHA-256
`3451cfde7667f3e298a9d0e1fe2c281749f263423f753bc5c905f8e1ac907c66` (approved, archived as #1291).
Implementation head audited: `2299d6377ce638528ef6ff4fd4e8c14cc0b141b4`. Scope: pre-review.

## Items

| # | Plan item | Status | Commits | Note |
| --- | --- | --- | --- | --- |
| 1 | Name what a night may apply by itself | Implemented | 450a5f1 | |
| 2 | A bounded unit that asks the queue and keeps what it refuses | Implemented | 5f78527 | |
| 3 | Schema 22 and its way back | Implemented | d377f2a, 17b6e3b | Two commits, as planned |
| 4 | What an ended segment asks of the night | Implemented | 553df4a, b20a79f | `SegmentWork` also carries the segment's machine, session and number |
| 5 | The one write | Implemented | 9101116, c5af8e1 | The commit returns the kept record with its id |
| 6 | One unit in the facade | Implemented | 211e1b3, 34166f1 | Adds `PreparedUnit::finishing` and `failed_unit` |
| 7 | The run in the server | Implemented | 6782d9a | |
| 8 | The setting, the schedule, the operator listener | Implemented | dbbe7f8 | `serve` takes `Option<Scheduled>` |
| 9 | The CLI: `nightly`, and the last run in `status` | Implemented | 8d4b475, b20a79f | The report names Homes and sessions beside the records |
| 10 | Documentation | Implemented | 87e7177 | |

Counts: 10 Implemented, 0 Modified, 0 Dropped, 0 Incomplete, 0 Added. Divergence: 0 of 10 items (0%).

## Variations that keep the approved intent

- **Signatures.** `commit_nightly_unit` and `commit_unit` return the kept record with its row id (the plan: the id, and the
  record), because the run's answer addresses a held proposal as `<unit id>/<position>` and needs the importance each
  rescoring replaced. `fail_unit` returns the same pair. `read_last_nightly` returns one `RunReport`, the shape the operator
  route answers with, so one printer serves the command and `status`.
- **A dry run's report.** `PreparedUnit::finishing` gives the record a commit would keep, so a dry run names the segments
  it would finish and those without a summary. `MemoryEngine::failed_unit` builds the record of a failed unit without
  writing it, for a dry run.
- **Names beside the records.** The plan's sample prints a Home by its path and a segment without a summary by its session
  and machine, and the plan's record holds ids only. `RunReport.names` carries those names; no kept row holds a path, a
  machine or a session (`no_memory_text_reaches_a_kept_report` checks it). `MemoryEngine::scope_path` is new.
- **The server's types.** Item 7 named the job `Nightly`, so `http::serve` takes `Option<Scheduled>` (the job, its time and
  the bound loopback listener). `OperatorListener::bind(port)` is the listener's only constructor.
- **Stricter than the plan.** An applied outcome tag must name an active memory; `apply_cycle_deltas_atomic` does not
  require it. Every write of a run, not the commit alone, waits for quiet and holds the shutdown fence.
- **The query on session starts** is `docs/reference/nightly-starts.sql`, not a second statement of `recall-log.sql`: a
  test prepares that file as one statement.
- **Test names and filters.** The plan's `slow_vectors` did not exist: `a_start_stops_the_nights_read` slows the unit's
  first read with a helper of its own. Three of the plan's command filters select fewer tests than it says (item 1
  `applies_unreviewed`, item 4 `segment`, item 5 `nightly`); the tests exist and run under the filters the PR body gives.

## Outside the plan's items, in this PR

- `ffef99a`, a fix found on the way: the range check of an `AdjustScore` overflowed on `i16::MIN`.
- `098b22d`, a one-word rustdoc correction.
- `d938027` and `5a519ff`: the CLI says when near pairs were not all listed, why a run failed, and that a dry run marks
  nothing.
- `a67dca5`: an import leaves the job's last-run value out, since a snapshot carries no unit.
- `2299d63`: the lookup of a memory's twin reads the hash index; it read every fact of the scope.

## Mutants run once by hand, each seen red, then reverted

The four the plan lists (no class passed to the commit's checks; `Ipv4Addr::UNSPECIFIED`; a memory's text in a ground;
`quiet()` removed), and beyond them: the `#[expect]` removed (clippy fails on `prepare_unit` and `commit_unit`), the
abort of a reading step removed (`a_start_stops_the_nights_read` answers `memory: degraded (context timed out)`), and each
guard of the storage commit removed in turn (22 removals, each caught by a named test).
