Reviewer: Vibe mistral-5-0-flash via vibe-round.sh (resumed session)

~~~~~
# Round 3 review

Altitude report SHA-256: fba0707f34b0d7a00072c4af6c689d0a84d861ae90729945e3c4e85c30b42bb5

The r3 altitude report matches the delta (13765 bytes, up from 13531 — consistent with the three wording corrections; still 6 tasks, disposition proceed).

## Round 2 findings — all resolved

1. **[LOW] Item 6's kept test calls the removed function + stale doc sentence** — Resolved. Item 6 now states `t_created_outside_valid_time_window_is_not_pruned` "keeps pinning it through `search_archives`, without its assertion on the removed function", and that "the doc of `search_archives` loses its sentence on the prune". Both halves of the finding are named; the kept test's remaining assertions (`paks_scanned == 1`, fact 7 found despite `t_created` outside the period) are exactly what pins #387's behavior.
2. **[LOW] Trust-table row 5's inaccurate justification** — Resolved. The row now reads "Live search answers nothing to a blank text; without a search input the facade never searches the archive". Both clauses verified against the code: blank text takes the search path (`has_search()` is true for `Some("")`, memory_query.rs) where FTS5 maps the empty MATCH to no match (fts.rs, `fts_search_empty_query_returns_empty`); a no-input query fails `has_search()`, so the facade gate in `query_pending` (engine/query.rs) never reaches the archive.
3. **Note on item 3 (dimension table must test `admits` directly)** — Resolved. Item 2's red test is now "a table over `admits` itself", which also closes the match-all interaction concern from round 2: a direct-`admits` table cannot lean on the branch item 3 deletes.

The resolution file's "agy LOW" on item 6 is the same point as my finding 1, accepted identically.

## New problems in the delta

None. The delta is purely corrective wording across three hunks; no code path, test plan, or commit ordering changes. I re-verified each reworded claim against the source (citations above) and found them accurate. The match-all and `entry_is_prunable` removals remain safe per my round-2 enumeration (no unnamed reliant caller or test in the workspace; facade-unreachable via the `has_search()` gate; examples/benches/fuzz/CLI/MCP do not touch the archive path).

No findings this round; nothing above LOW remains.

LGTM

REVIEW COMPLETE
~~~~~

## Resolution

### Round 1: what became of every finding

agy: LGTM, no finding.

Vibe
1. MEDIUM, item 2, `ids` unspecified, and where the minimum importance comes from: accepted. Item 2 says `ids` is a membership test (an empty list admits nothing) and that the minimum importance stays on the query.
2. LOW, wrong parity attribution for the refused modes: accepted. Item 2 now says the refusal is on purpose stricter than the SQLite compiler, and why for each mode.
3. LOW, two reads of the clock: accepted, one line in item 1.
4. LOW, twin queries must carry a search term: accepted, said in item 2 (the written tests already do).
5. LOW, the unscoped case: accepted, in the first row of the table.
6. LOW, no `orderable` refusal: no change. As the finding says, the live read refuses such an instant first, and comparing instants in Rust cannot misorder.

Simplicity review (Claude Sonnet; the local reviewers were unreachable)
- Match-all branch: accepted, removed in item 3 with its test. Items 3 and 5 lose their caveat about it.
- Old type and metadata unit tests: accepted, the table replaces them.
- Subtree and missing-path cases of the scope test: accepted, removed.
- `entry_is_prunable`: accepted, item 6, its own commit.
- Builder doc edit, saturating arithmetic: accepted, gone.
- Carve history in comments: accepted, cut where a clause goes stale.
- Replace `QueryExecution` by an `Option<FactFilter>`: declined. The enum names the scope miss (#117), and replacing it is a wider change than carrying one field.
- Delete `scope_miss_suppresses_unscoped_archive_fallback`: declined. It pins #117's guard on its own path.
- Refuse `ids` instead of evaluating it: declined. The membership test is the same one line as for scopes.

### Round 2: what became of every finding

- agy LOW and Vibe LOW 1, item 6, the kept test asserts on the removed function, and the stale doc sentence: accepted, both named in item 6.
- Vibe LOW 2, the reason in the table's row on blank text: accepted, reworded.
- Vibe's note on item 3, the dimension table must test `admits` directly: accepted, said in item 2.

### Round 3

Both reviewers: LGTM on the final bytes, no finding.

Degradation: the simplicity review ran on Claude Sonnet, because no local model was reachable.
