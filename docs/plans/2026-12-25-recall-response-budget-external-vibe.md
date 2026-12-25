Reviewer: Mistral 5 Flash via vibe-round.sh, round 3

~~~~~~text
## Round 3 review

**Altitude and duplication.** The r3 altitude report (113 lines, 3 tasks, 3 fenced example lines) still justifies "proceed": the plan remains shorter than the code it describes, states the passage rule as a rule, and copies nothing. The plan is accreting mechanism detail (offset ordering, NUL handling, row layout of the in-memory table), but each addition is a load-bearing semantic that burned a previous round, so the specificity is justified rather than altitude drift. No duplication introduced.

Altitude report SHA-256: 18deb8bf5a712588c8e7ef6dcc660d6aba4fefdb39daab1dc72b8895421f9e40

**Round-2 findings — all resolved, verified against the delta and the codebase:**

- **[HIGH] mark/stem order**: resolved. The plan now states `fts5vocab` type `instance`, "ordered by `offset`, so both lists are in text order and pair one to one", and `more_distinct_words_beat_more_repeats` now interleaves a repeated word at distant places "so a stem given to the wrong hit fails it". The residual ambiguity this creates is a new point, below.
- **[MEDIUM] query word split in two**: resolved — the two lists' lengths are compared, divergence shows the start, pinned by `a_query_word_the_index_splits_shows_the_start`. The U+0345 example matches a real known divergence (tests/lean_surface.rs `worst_case_queries_at_the_cap_are_answered`: "U+0345 is alphanumeric to Rust and a separator to unicode61").
- **[MEDIUM] MATCH construction and error path**: resolved — "The query's words come from `words()` and are quoted by `fts_terms`, so none is FTS5 syntax" (recall.rs `words` yields alphanumeric runs only, so the quoting in `fts_terms` cannot be broken out of), and "An SQLite error is logged as a warning and the start is shown", matching the store's own no-match precedent (me-backend-sqlite/src/search/fts.rs `no_match_or_fault`).
- **[MEDIUM] cost evidence**: resolved — worst case stated and accepted (ten 16 MiB captures ≈ 15 s), figures to be re-measured on the bundled SQLite (rusqlite 0.43 `bundled`, both Cargo.tomls) from an ignored test for the PR, and the budget test now includes a 1 MiB memory, which matches `remember`'s real cap (me-types/src/limits.rs `MAX_PAYLOAD_BYTES` = 1 MiB via `check_str_size`).
- **All five [LOW]s**: resolved — `from: Option<usize>` with "unknown keys and a negative `from` still refused" (serde refuses `-1` into `usize` before any visibility-dependent code runs, so no leak); function-word limit documented; refused-record wording now correctly describes the answer form; "a comment names the filter it repeats" addresses the hand-composed temporal check; the middle read piece is now shown (`{"from":30000,"recall":{"from":60000,"id":412},"to":60000}`) and the tool description states where `truncated.recall` starts. The middle-piece arithmetic is consistent with `an_id_reads_the_whole_memory_in_pieces` (é across byte 30,000 floors to 29,999; three calls; joined pieces equal the memory).

**Focus questions 1, 2, 4, 5**: unchanged by the delta and still sound per my round-2 verification (visibility equivalence via `fact_in` + `live` + `t_valid` against `TemporalFilter::AsOf`; record consumers limited to recall-log.sql, its test, and the owner-deferred ADR §9; only the `required` assertion changes; `truncated.recall` arguments are all known fields and chain on boundary `to` values).

**New findings created by the r3 changes:**

1. **[LOW] The two-row in-memory table needs an unstated row filter.** The r3 design puts "the text and the query's words" into one FTS5 table, so both `highlight()` and `fts5vocab instance` span two rows: the query row matches its own terms and contributes one vocab instance per query word. The plan says the vocab is "restricted to the query's stems" — applied literally, that filter keeps the query row's own instances and breaks the one-to-one pairing the plan pins ("differ in length only when SQLite splits a query word in two" would be false). The stated invariants and the length guard make a wrong implementation fail loudly (start shown, tests red), so this is wording, not a design flaw — but the plan should say the lists are restricted to the text row (rowid/doc), for `highlight()` as well as `fts5vocab`.

2. **[LOW] The NUL→space substitution is asserted equivalent to the store's index, not verified against it.** The plan's premise is "the index's own tokenizer… as the store's is", but the store indexes raw content verbatim (me-backend-sqlite/src/store/schema/ddl.rs `TRIGGERS_DDL`: `INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content)`), while the in-memory copy substitutes a space for NUL because "`highlight()` stops at a NUL". If unicode61 treats NUL as a separator in the store's index (likely, and consistent with the substitution), the two agree; the plan prototyped the highlight side but does not state a check that the store's `facts_fts` also matches past a NUL. NUL-containing content is reachable (JSON strings via `remember` and lifecycle captures), so one conformance assertion against the store's index would close this.

**Structural completeness**: Documentation, Testing and Verification sections all present and unchanged. No [HIGH] on completeness.

**Owner constraints**: not reopened; the ADR §9 and plugin deferrals remain acknowledged, documented overrides that work as described.

No BLOCKER, HIGH or MEDIUM findings remain. Two LOWs, both created by the r3 changes and both wording/verification gaps rather than design flaws.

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
