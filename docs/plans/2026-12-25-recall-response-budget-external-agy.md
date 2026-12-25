Reviewer: Gemini 4 Hydrogen (medium) via agy-review-round.py, round 3

~~~~~~text
Altitude/duplication assessment: `.review/altitude.md` matches the repository state (`crates/memory-engine-mcp/src/tools/recall.rs` is 448 lines; `crates/memory-engine-mcp/src/tools/mod.rs` is 285 lines). The plan is 113 lines across 3 tasks with 3 fenced lines of example JSON, no product code, and no duplication or over-engineering; proceeding without override.

Altitude report SHA-256: 18deb8bf5a712588c8e7ef6dcc660d6aba4fefdb39daab1dc72b8895421f9e40

Structural completeness: `.review/plan.md` includes `Documentation`, `Testing`, and `Verification` sections.

All round 2 findings are resolved in `.review/plan-delta-r3.diff` and `.review/resolution-r2.md` (FTS5 query-stem row, `offset`-ordered `fts5vocab` `instance`, length-mismatch fallback to the start, NUL-to-space 1-byte substitution for `highlight()`, and explicit `Args`/`read` error handling), and the round 3 changes introduce no new issues.

[Antigravity Review] LGTM

REVIEW COMPLETE
~~~~~~

## Resolution

### Round 1 resolution
- agy MEDIUM (stem without a guard): fixed by removal. The hand-written stemmer is gone; an in-memory FTS5 table with the index's tokenizer finds the hits. A query of function words alone now shows the start.
- agy MEDIUM (centring and clamping): fixed. The start moves up to a character, the end down; a word longer than the cap is cut; the test covers the start, the end, multi-byte text and an oversized word.
- agy MEDIUM (cost on a very large memory): fixed. No per-word allocation of ours; work runs off the async runtime and only for memories over 3,000 bytes; measured 3 ms for 94 KB, 1.5 s for 16 MB.
- agy note (a refused read is recorded, not `refuse`d): stated in item 1.
- Simplicity review: applied: FTS5 instead of a stemmer; the density test folded into the budget test; no fallback for a query of function words; `owned_fact` replaced rather than wrapped; `set_level::live` shared; `size` dropped from the records; rules in the ADR, examples in the reference. `floor` stays a small helper, since `context.rs` is not ours to edit.
- vibe: round 1 hit its time limit with no review; resumed in round 2.

### Round 2 resolution
- vibe HIGH (order of the stems): the prototype did order by `offset`; the plan did not say so. It does now (`fts5vocab` type `instance`, ordered by `offset`), and a test interleaves a repeated word with others.
- agy MEDIUM (a query word SQLite splits makes marks and stems differ in number): the two lists are compared; when their lengths differ the start is shown, with a test. The query's stems already come from the same FTS5 table (the query's words are its second row), never from raw words: now stated.
- vibe MEDIUM (MATCH and errors): words come from `words()` and are quoted by `fts_terms`; an SQLite error logs a warning and shows the start.
- vibe MEDIUM (cost evidence): worst case stated and accepted; figures re-measured on the bundled SQLite for the PR; a 1 MiB memory in the budget test.
- vibe LOW: unknown keys and a negative `from` refused, stated; the function-word limit documented; the refused record's wording fixed; a comment names the filter repeated; a middle piece shown and the tool description says where `truncated.recall` starts.
- Found while prototyping: `highlight()` stops at a NUL. A NUL is indexed as a space, with a test.

### Round 3 resolution
- vibe LOW (the table holds two rows, so both lists must be limited to the text's row): right, and what the prototype does (`rowid = 1`, `doc = 1`). The plan's bytes stay as reviewed; the implementation filters both, and the pairing test fails if it does not.
- vibe LOW (does the store's own tokenizer also split at a NUL?): yes for `unicode61`, the tokenizer of both tables: in the prototype `lock\0b` gave the token `lock`. `a_nul_does_not_shift_the_hits` also searches through the store, so the agreement is tested.
- agy: LGTM.

### Degradations and choices
- vibe: round 1 hit its time limit without a verdict; the session was resumed, and rounds 2 and 3 are complete reviews.
- Codex: no quota until 2026-12-29, so Full is agy and Vibe, two makers.
- Simplicity review: ran on Claude Sonnet; the local reviewer was not tried.
- One lens draft (risk-first): Super was forced by the public-tool floor on a small, settled change.
