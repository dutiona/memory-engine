Reviewer: agy gemini-4-hydrogen-medium via agy-review-round.py (resumed conversation)

~~~~
Altitude report SHA-256: fe45499c05b83999f1dc78a5a2656cc80f819b0b10421227b4798907278f6dcf

Round 3 status: LGTM (no open findings from Round 3).

Delta review:
- Item 5 (`UnitCtx` validity-ended filter): **Sound** — filtering `t_invalid <= now` after `list_undreamt_facts_in_period` accurately accounts for the port's `[start, end)` overlap semantics without modifying `facts.rs`.
- Item 7 (service-store / capture API refusal): **Sound** — the stated break for direct `record_lifecycle_event` / `import_backfill` callers is explicit, `idx_events_mcp_call` is named, and the schema ≤ 17 fallback to `mcp` events is consistent.

[Antigravity Review] LGTM

REVIEW COMPLETE
~~~~

## Resolution

#### Round 1: what became of every finding

agy
- HIGH, item 6, the listing returns facts without a vector and orders by importance: accepted. The item now says the finder drops them and sorts by id, reads cap + 1 rows, and compares nothing over the cap. A test covers it.
- MEDIUM, item 7, embedded stores with `user:` labels: accepted. `--across-homes` runs the command as before.

Vibe
1. MEDIUM, row 1 is shape, not authority: accepted, reworded.
2. MEDIUM, decision 3 against items 4 and 5: accepted, reworded. `apply_unit_report` applies all of a report; holding proposals is the job slice's.
3. MEDIUM, item 7 label test: accepted, same fix as agy's. No benchmark in the repository calls the command. The external one is not checked; the flag covers it.
4. LOW, item 5 file list, where `UnitReport` lives: accepted.
5. LOW, `MalformedReport` check for a unit: not needed any more. A unit now keeps no window watermark, so a fact left unmarked is simply selected again: nothing is lost and no guard waits on it.
6. LOW, withheld deltas are ephemeral: the field is gone (see the simplicity review). The report of a conflict belongs to the job slice's reports; here it is a log line.
7. LOW, a fact moved into the Home after the run: kept. A report can name such a fact only if the cycle made its id up, and the fact is in the unit's Home when the report applies, so no boundary is crossed.
8. LOW, an embedded caller can set the marker: accepted, in the doc.
9. LOW, importer asymmetry: accepted, in item 3.
10. LOW, cap + 1: accepted.
11. LOW, the port doc for a backend with concurrent writers: accepted.

Simplicity review (Claude Sonnet, the local reviewers were unreachable)
- One home for "what the user wrote": accepted. `MemoryKind` moves to `me-types`; `is_captured` is gone.
- No per-class window watermark or cycle history: accepted. ADR-0022 §1 keeps them for the job; the unit is correct without them. The window opens at the beginning because the `dream_cycle` mark leaves out processed facts.
- `UnitReport::withheld()`: accepted, removed.
- One test per importer: half accepted. No new tests; the importers' existing tests gain one assertion, because ADR-0022 §5 asks this slice to pin them.
- Merge two fixtures: accepted (8 fixtures instead of 9).
- A promoted copy keeps its source's capture marker: the text now says "a derived memory that carries no capture marker".

#### Round 2: what became of every finding

agy
- MEDIUM, item 6, the cap must be checked on the raw count: accepted, before facts without a vector are dropped.

Vibe
1. HIGH, `--across-homes` reopens the forbidden case: accepted, the flag is gone and so is the label test. The command now refuses a store the memory service has written: an event of source `mcp` (crates/memory-engine-mcp/src/tools/mod.rs, `record`) or a row in `lifecycle_receipts`. An embedded store has neither, whatever its labels, so the false positive that led to the flag is gone too.
2. MEDIUM, the mark in class mode is not pinned: accepted. Item 4 states it and why; `a_second_run_selects_nothing` pins it.
3. LOW, facts whose validity ended: accepted, left out of the window, as in the finder, with a test.
4. LOW, one home for the policy: accepted, `MemoryKind::is_captured()`. The session-start block already uses `MemoryKind` (context/select.rs).
5. LOW, Testing wording: accepted.

#### Round 3: what became of every finding

agy: LGTM.

Vibe
1. HIGH, a program that writes through the public capture API is refused too: kept and now stated in item 7, as an accepted break. It is not the r2 false positive. `record_lifecycle_event` and `import_backfill` file every delivery under a Home (`home` is a mandatory field of the delivery, ADR-0020 §7), so such a store holds visibility classes and is the case the refusal exists for. The r2 false positive was a store with similar labels and no Homes, and that one still runs. "Which API wrote the store" is therefore the right line: it is what tells Homes from ordinary scopes, for which ADR-0007's semantics stay (ADR-0021, "Scope of the decision"). A flag would reopen the forbidden case, as you showed in round 2.
2. MEDIUM, old stores without the table: refuted. The capture route and `lifecycle_receipts` came in one commit (486979f, #1115, schema 18), so a store without the table has no captured event. The item now says so.
3. LOW, no index on the source: refuted. `idx_events_mcp_call` is a partial index `WHERE source = 'mcp'` (crates/me-backend-sqlite/src/store/schema/ddl.rs, line 313); SQLite's plan for the EXISTS query is `SCAN events USING COVERING INDEX`. The item now names it.
4. LOW, where the validity exclusion lives: accepted, in `UnitCtx`, after the read.

#### Round 4

agy: LGTM. Vibe: LGTM, with one LOW: item 7 says a program using the capture API "files under Homes", while the library takes any scope path from it. Kept: the break is stated, and the CLI's error and doc will say "a store written through the
capture API". The plan's bytes stay the ones both reviewers read.

Degradations: Vibe's round 1 hit its time limit and was resumed to finish. The simplicity review ran on Claude Sonnet, because the local models were unreachable. One lens draft (security-first) instead of three: the design is ADR-0022's.
