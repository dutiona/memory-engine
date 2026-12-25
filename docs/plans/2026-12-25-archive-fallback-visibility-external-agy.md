Reviewer: Antigravity gemini-4-hydrogen-medium via agy-review-round.py (resumed conversation)

~~~~~
Michaël, I reviewed Round 3 ([altitude.md](file:///Users/michael-roynard/.local/state/super-plan/tmp/2026-12-25-archive-fallback-visibility.65896a94/.review/altitude.md), [resolution-r2.md](file:///Users/michael-roynard/.local/state/super-plan/tmp/2026-12-25-archive-fallback-visibility.65896a94/.review/resolution-r2.md), and [plan-delta-r3.diff](file:///Users/michael-roynard/.local/state/super-plan/tmp/2026-12-25-archive-fallback-visibility.65896a94/.review/plan-delta-r3.diff)) read-only.

Altitude report SHA-256: fba0707f34b0d7a00072c4af6c689d0a84d861ae90729945e3c4e85c30b42bb5

- **Round 2 finding:** Resolved. Item 6 now drops the `entry_is_prunable` assertion from `t_created_outside_valid_time_window_is_not_pruned` and removes the stale prune sentence from `search_archives`'s doc comment.
- **New problems:** None in the delta.

[Antigravity Review] LGTM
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
