Reviewer: agy (gemini-4-hydrogen-medium) via agy-review-round.py, headless, round 3 of 3

~~~~~~
Michaël, here is the Round 3 review of the delta in `.review/plan-delta-r3.diff`.

Altitude report SHA-256: dca944b76ce4c6915177d2fba66adb6d461c7597ace1b0087155dcd073a4dcff

**Altitude and round-2 disposition:** The plan remains well-calibrated (121 lines, 5 items, no fenced code, no product files). All round-2 items are resolved:
- Codex [BLOCKER] / agy [MEDIUM] (`id` omitted from `listed`): settled in Item 3 (`listed` is kept unchanged and passed whole as `&listed`, while a separate `BTreeSet` tracks remaining IDs, peeking the first and removing returned segments plus `id` afterwards).
- Codex [MEDIUM] (`--lib` filter): settled in Item 4 (runs `cargo test -p memory-engine-mcp --all-features --lib` without a filter).
- Codex [MEDIUM] (start competing with a real fourth-attempt read): not adopted, and the stated reason is sound — after this change a read step is bounded to one session, the default read pool has 4 connections, no repository fixture slows a real SQL read on the fourth attempt, and `a_start_stops_the_nights_read` continues to cover a real dropped read on a single start.

[Antigravity Review] LGTM

REVIEW COMPLETE
~~~~~~

## Resolution

Three rounds, agy (`gemini-4-hydrogen-medium`) and Codex (`gpt-6.1-terra`, medium), both on every round; both wrote LGTM on the final
bytes. No degradation. One lens draft (risk-first), as the card argues for a small, settled fix whose Super tier is forced by the
public method it adds. Every finding, by round:

Round 1:
- Codex [HIGH] the pending snapshot could change between the listing and a session's read: `session_work(id, listed)` takes the run's
  one listing and returns the listed segments of that session alone (`a_session_read_takes_the_listed_segments_alone`).
- Codex [HIGH] the start key was not pinned: item 1's literal values include each `start`.
- Codex [MEDIUM] item 4's green command did not run the served test: it is named explicitly.
- Codex [MEDIUM] the interruption test uses a synthetic step: item 4 also shows a start taken and released during the fourth attempt;
  a start during a real long read is not tested, and Testing says so with the rule's limit. See round 3.
- agy [LOW] `an_ended_segment_is_pending_with_its_work` calls `segment_work`: item 3 moves it.

Round 2:
- Codex [BLOCKER] and agy [MEDIUM] the selected ID was left out of `listed`: the listing is kept whole and passed whole; a separate
  set says what is left.
- Codex [MEDIUM] the library command's filter missed the named tests: every library test of the crate runs.
- Codex, real-read interruption "not settled": see round 3.

Round 3: both LGTM. Not adopted, for the approver to arbitrate: a test of a session start served during a real read of the fourth
attempt. Reason: a read step is one session's events after this change, a start reads on another connection of the pool, and no fixture
makes a real read slow. Codex accepts the reason and notes that "seconds at most" is an estimate from one store, not a bound.
