Reviewer: Vibe mistral-5-0-flash via vibe-round.sh (resumed session, round 4)

~~~~
# Round 4 review: nightly derived job (delta r3→r4)

Altitude report SHA-256: e1dc09297f8a0bc448c56e4eba10893544e3374df1aed3cf5cc1b52d763be0d0

The altitude report matches the delta (457 lines, +2; fenced bodies unchanged at 15 lines). Accepted without override. Documentation, Testing and Verification sections untouched and present.

## Round-3 findings: both resolved

- **[MEDIUM] self-pair trap in the pinned loop** — resolved. Item 6 now states "A memory is never paired with itself, and `older` and `newer` go by id, whichever loop found the pair", and `only_the_members_are_walked` gains both cases ("no memory is paired with itself; the older member has the lower id"). Verified against the code this constrains: in `None` mode the current loop (`dedup.rs:72-89`, facts sorted `Reverse(id)`, inner slice `&facts[i+1..]`) already excludes self and assigns older/newer by id, so the sentence changes nothing for `near_pairs`; in members mode it closes exactly the gap I flagged — `near(m, m)` would have been cosine 1.0 ≥ 0.90 and sorted into a held `Supersede { old_id: A, new_id: A }`.
- **[LOW] pair member missing from the `get_facts` read** — resolved. "A pair one of whose members that read no longer finds (moved or retired since the listing) is dropped." The reasoning is sound and fail-closed: a moved member means the pair now crosses visibility classes, which ADR-0022 §3 forbids comparing; a retired member is no longer active. Dropping (rather than failing the unit) is the right choice and is now stated.

## New problems in this delta

None. The delta is two sentences in item 6; both are consistent with the existing `None`-mode behavior (so `near_pairs` and its tests are untouched), close the two round-3 gaps exactly, and introduce no new unstated case I can find — the dropped-pair rule composes correctly with the pair-count rule (a dropped pair is simply not reported this run; the surviving member's mark means it is not re-read, which is acceptable for a pair whose other end moved class or retired).

No finding above LOW remains.

LGTM

REVIEW COMPLETE
~~~~

## Resolution

#### Round 1: what became of every finding

agy (gemini-4-hydrogen-medium)
- LOW, decision 3 (b) and item 7, a claim's drop knows neither the duration nor "late": resolved by removal. The run keeps no tally; a query over the recall log reads the starts of a run's window (decision 3 (b), `docs/reference/recall-log.sql`). The second half (a `fly` task can outlive its claim by the time it takes to unwind) is kept as it is: the start is already answered then, and the job's next step only competes with a read that is ending.
- LOW, item 2, the order with a limit (importance, then id): kept, and stated in item 2. A Home is taken oldest first within one importance; more than 256 new memories of a higher importance per run in one Home, every run, is what it would take to starve the others, and the Home stays due while its unit is full.

Vibe (mistral-5-0-flash)
1. HIGH, decision 2 does not bound `near_pairs`, and "halve the bound" cannot help: accepted. Decision 2 now says the near-pair read is the long step, bounded by the Home (50,000), and that it is what the rehearsal watches. The comparison is now bounded: `near_pairs_of` compares only pairs with a member the unit read (item 6, its own commit); the job threw the other pairs away. Rollout step 3's fallback is now to page that read by id; "halve the bound" is gone.
2. MEDIUM, aborted steps pile up comparisons: accepted through the same change. A leftover comparison is now at most 256 memories against their Home (decision 1).
3. MEDIUM, the claim counter can leak on a repeated read: accepted. The count is raised where a claim is made and lowered by its drop (decision 1, item 7), with `a_repeated_read_does_not_hold_the_job`.
4. LOW, the new reads must go through `block_read`: accepted, item 4 says so. That `a_start_stops_the_nights_read` proves the SQL path only is now said in decision 3.
5. HIGH, items 5 and 6 contradicted each other on the commit path: accepted. `commit_unit` no longer goes through `apply_gated`; it hands the record to `commit_nightly_unit`, which owns the single transaction and applies exactly `record.applied` (items 5 and 6).
6. MEDIUM, sharing the body of `apply_cycle_deltas_atomic`: accepted. The commit reuses only the checks and apply code of the two variants and `mark_dream_cycled`; "with no test changed" is gone; item 5 lists what it must not inherit (the `AddFact`, `Promote` and retirement paths, the store-wide window and history, the index notify).
7. MEDIUM, the path from a segment to its memories: (a) accepted, item 4 says the session's events are read and filtered in Rust; (b) accepted, the call link is read from `lifecycle_receipts.call_event`, with a test for a link the payload does not hold; (c) accepted as intended and stated in decision 6.
8. LOW, the no-summary rule: accepted. The rule reads the payload's `kind`, a completed stop needs a non-empty message, and a compact counts as a summary; the test table has the three cases (decision 7, item 4).
9. MEDIUM, a memory the embedder refused for good is never read and shows nowhere: accepted as a stated rule, not a new field. Decision 6 says it, the documentation says it, and it is the `failed` count `status` already shows for the embedding queue.
10. MEDIUM, the empty-unit rule: accepted. A unit that read nothing still commits its record, which marks its segments (decision 5, items 5 and 7, a test). A CLI `consolidate` cannot mark the service's store: #1285 made that command refuse it.
11. MEDIUM, the new predicate changes the other callers: accepted, stated in item 2 and in the documentation. It is in the SQL every caller shares, so the store-level test covers them.
12. LOW, a JSON export drops the marks too: accepted, "Left out on purpose" and the documentation say so.
13. MEDIUM, the route without a token writes in this slice: accepted. Decision 8 and "Approving this plan also decides" 4 now say that a run it starts writes.
14. LOW, slice 4 inherits the address and `before`: kept. Both are things slice 4 cannot rebuild later, and a kept row is never rewritten.
15. LOW, earlier runs' held proposals are readable only by SQL: accepted as a stated consequence, with a documented query (item 9, Documentation).
Departures noted, not reopened: `Quarantine` as an observation stays the owner's first decision; `AddFact` stays out of the allowlist.

Simplicity review (Claude Sonnet; the local model gateway was down)
- The start tallies and three fields of the run's value: accepted, removed (the recall log has them).
- `marked`, `units`, `failed` in the run's value: accepted, counted from the run's rows.
- The stored backlog and its carry-over: accepted. The backlog is each Home whose latest row says `more` or `failed` (`nightly_backlog`).
- Two downgrade files and the guard commit: accepted in part. One file, renamed `downgrade_v22_to_v19.sql`; an older release migrates forward by itself. The check for a version it does not know stays, as its own commit: it is the defect both reviewers confirmed.
- `commit_nightly_unit`'s `report` and `finished`: accepted, the record carries them.
- `keep_failed_unit`: kept. A unit can fail before it has a class, and the commit's class stays required.
- `commit_unit` through `apply_gated`: accepted, removed (it was also Vibe's finding 5).
- The `run` column: kept, and `home` added beside it. With them the last run's rows and each Home's latest row are found without parsing a report, which is what made the stored backlog removable.
- The "any other delta, refused" row: accepted. Such a delta fails the unit.
- `a_late_event_leaves_the_mark` in item 5: accepted, removed. `a_night_refuses_what_needs_approval`: one `Quarantine` case.
- Three mutants: accepted, removed.
- The ADR note: accepted, shortened.

#### Round 2: what became of every finding

agy (gemini-4-hydrogen-medium): LGTM, no finding.

Vibe (mistral-5-0-flash): the fifteen findings of round 1 are resolved or kept without a new argument. New in round 2:
- NEW-1, MEDIUM, the loop of `near_pairs_of` was not pinned: accepted. `compute_near_pairs` takes an optional set of members; with one, the outer loop walks the members only and the inner loop every memory, and a pair of two members is taken once, by the member with the higher id. `near_pairs` passes none and stays what it is. The red test counts inner iterations (item 6, decision 2).
- NEW-2, LOW, the mark of the member the unit did not read needs a read: accepted. `prepare_unit` reads the members of the listed pairs once, for their text, kind, validity start and mark (item 6).
- NEW-3, LOW, `nightly_backlog` over a table without an index: accepted. `idx_nightly_units_home (home, id)` gives each Home's latest row (items 3 and 5); the index count goes to 45. A retention rule stays out.
- NEW-4, LOW, the existing downgrade test loops over 21, 20 and 19: accepted. The file knows 19 too and changes nothing there, so the loop stays (decision 10, item 3).
- NEW-5, LOW, the older release migrates at its start after the one-file way back: accepted as stated. Decision 10 and Rollout step 6 say what that start does and that read-only commands refuse the store until then. The choice between that and a second, version-only file is now the owner's seventh decision, with the one file recommended.
- NEW-6, LOW, the recall-log query is approximate: accepted, decision 3 (b) says so.
- NEW-7, LOW, nothing checked that an applied delta names a memory the unit read: accepted. The commit refuses it, with a test (item 5).
- NEW-8, LOW, a late memory can wait: accepted. The documented limit now covers any memory that arrives in a Home with no pending segment and no backlog (decision 6).
- Unnumbered, a waiting segment must be in no unit's `finished`: accepted, item 7 says so.
- Trivial, the CLI's refusal cites #1277 in code where the resolution said #1285: #1285 is the pull request that closed #1277.

#### Round 3: what became of every finding

agy (gemini-4-hydrogen-medium): LGTM, no finding.

Vibe (mistral-5-0-flash): every finding of round 2 is resolved. New in round 3:
- MEDIUM, the pinned loop did not exclude a member from itself: accepted. Item 6 now says that a memory is never paired with itself and that `older` and `newer` go by id whichever loop found the pair; `only_the_members_are_walked` has both cases.
- LOW, a pair whose member the later read no longer finds: accepted. The pair is dropped (item 6): the memory moved or was retired since the listing, so the pair is no longer one of this Home.

#### Round 4: the final plan bytes

agy (gemini-4-hydrogen-medium): LGTM, no finding. Vibe (mistral-5-0-flash): LGTM, both findings of round 3 resolved, nothing new.

#### Roster and degradations

Gate Full, two makers: agy on gemini-4-hydrogen-medium and Vibe on mistral-5-0-flash, four rounds each, both at the final plan bytes. Codex was not asked (no quota until 2026-12-29). Degraded: the advisory simplicity review ran on Claude Sonnet (`code-reviewer`), because the local model gateway did not answer.
