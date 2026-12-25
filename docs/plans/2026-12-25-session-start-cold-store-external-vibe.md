Reviewer: vibe mistral-5-0-flash via vibe-round.sh (resumed session)

~~~~
# Round 4 review

Altitude report SHA-256: eb6912c344ef5e8d5e36806655c199c30b80d396dc5d66ec2f158e3c51d8eb76

The altitude report is consistent with the delta (fenced code now 9 lines, +2 for the new SQL; 175 lines total). One hunk, one purpose.

## Round 3 finding — resolved

The [MEDIUM] (second acceptance number prose-only, NULL trap) is resolved exactly as recommended. I verified the new SQL against the code and SQLite semantics:

```sql
avg(i.event_id IS NOT NULL AND json_extract(i.settings, '$.mode') <> 'timed out'
    AND json_extract(i.settings, '$.degraded') IS NOT 'context lexical fallback') AS in_full
```

- **Null-safety**: `settings_log` (tools/recall.rs) stores `"degraded": null` for clean rows; `json_extract` returns SQL NULL for JSON null, and `NULL IS NOT 'context lexical fallback'` is **true** in SQLite — so clean `hybrid` rows are correctly counted, which was the trap. `IS NOT` binds tighter than `AND`, so the parse is as intended.
- **No NULLs leak into `avg`**: when the LEFT JOIN misses, `i.event_id IS NOT NULL` is false and `0 AND NULL` = 0 in SQLite, so the expression is never NULL.
- **Definition matches the code**: `settle` (context.rs) marks both deadline fallbacks (full-text-at-deadline and seed-only) with cause `context lexical fallback` and the nothing-ready path with mode `timed out`; `Retrieval::find` never emits that cause, so complete answers (`hybrid`, `vector only`, embedder-degraded `full-text only`, `listing`) are included and both fallbacks excluded — exactly the definition I validated in round 3.
- The resolution reports the query was run read-only against production rows of 2026-12-22 and returned a value for every column; I cannot re-run it, but the SQL is sound by inspection and the column structure mirrors the already-accepted `served` expression.

## New problems

None. The delta is additive to the verification query only; no plan behavior, item, or settled decision is touched, and I have no new code evidence against any kept decision.

Nothing above LOW remains.

LGTM

REVIEW COMPLETE
~~~~

## Resolution

### Findings of round 1 and their resolution

Accepted and changed in the plan:
- Uptake link lost when a stop precedes the row (agy MEDIUM, vibe HIGH): documented in item 4's ADR amendment, with the reason it is not repaired. An uptake row is written when its segment ENDS, not at the stop
  (`write_segment_uptake`), so the whole session must finish before the start's row lands. The test that assumed the row is there now waits for it.
- Ties in full text and listings (vibe HIGH): item 2 now sorts all three queries by score, then id, and the shape test compares ordered results with tied scores.
- Combined SQL shapes (vibe MEDIUM): the red test goes through the backend's own methods, with a minimum score and excluded ids; the plan names the only three queries that read `by_home`.
- `fts_count_expired` and IN lists (vibe MEDIUM): named; an IN list is the scope form that qualifies.
- The semaphore (agy LOW, vibe MEDIUM x2, simplicity review): the item is deleted. Its cause was refuted by the measurements; "Left out" gives them.
- Rotating read connections (vibe MEDIUM, simplicity): deleted until measurements show swap is the cause.
- `recent_homes` cost (vibe MEDIUM): stated, about 750 index pages. It is an index-only scan, not the 53,884 pages of the facts table.
- Repeat after a crash and a row that already exists (vibe MEDIUM): behaviour defined in item 4.
- Forget window and what a row can hold (vibe MEDIUM): in the ADR amendment.
- CLI pairing and the downgrade's tool (vibe MEDIUM): in Verification.
- Wire format (vibe MEDIUM): `mcp-server.md` is the contract; item 7 says the text is spliced, unparsed.
- Forget hook not reached (vibe MEDIUM): added to Answer 5. The 24-hour limit is also enforced at use, whether or not `prune` ran.
- Outer SELECT uses `facts_fts.rowid` (agy LOW); the fuzz sentence names `record_injection_or` (vibe LOW).
- Simplicity review: `injection_held` folds into `injection_standing`; one prune; `git hash-object` names the file; items 8 and 9 merged; one redundant test and the in-repository measurement dropped.

Kept, with the reason:
- `in_budget` stays deleted (vibe HIGH). A block sent inside the budget is answered even when a loaded host wakes the handler late: the client waits 4 s, and turning ready memories into a status line is the failure #1228 is about.
  The plan now says this relaxes #1266's rule and that the ADR records it.
- DDL literal (vibe MEDIUM): the plan's DDL is `'$."capture"'`, with no backslash. A mismatch would make item 2's no-row-read test fail.
- Branches (vibe MEDIUM): a project's Home does not depend on the branch (`crates/memory-engine-mcp/src/project.rs`: "provenance only"), so the server serves the same memories on both branches.
- `recent_homes` stays a store read rather than a list in `Shared` (vibe, simplicity): a restart is when every page is cold.
- The new port method for the seed stays (simplicity): reusing the old one would change `resume` and `load_context`, which nobody asked for.
### Findings of round 2 and their resolution

agy: LGTM. Vibe: all round 1 findings resolved or accepted; six new ones, all changed in the plan:
- MEDIUM, no test for a failing check: `a_failed_check_never_serves_a_block` added to item 4.
- MEDIUM, "full" misdefined as `hybrid`: now neither `timed out` nor the cause `context lexical fallback`, which marks both fallbacks; `full-text only` with an embedder cause and `listing` count as full.
- LOW, tie direction: id ascending.
- LOW, pool wait measured without keep-warm: `held` and `queue` marks are compared before and after the deploy.
- LOW, no git: nothing is stored. Two projects at one root overwrite each other's file: accepted, availability only.
- LOW, uptake wording: "segment", and the client's own timeout bounds a late block.
### Finding of round 3 and its resolution

agy: LGTM. Vibe: MEDIUM, the second acceptance number had no SQL and a plain `<>` would read NULL as false. The query now computes both numbers, with the null-safe `IS NOT` on `$.degraded`.
It was run read-only on production's rows of 2026-12-22 and returned a value for every column.

### Round 4

Both reviewers: LGTM on the final plan and altitude report.

### Who ran

Full gate, Default severity: agy (Gemini 4 Hydrogen) and Vibe (Mistral 5 Flash), two makers. Codex has no quota until 2026-12-29. Advisory simplicity review: a Claude Sonnet
code-reviewer, because the local models were unreachable. Degradation: Vibe's round 1 reached its time limit without an answer; the same session was resumed and finished it. Rounds 2 to 4 ran normally.
