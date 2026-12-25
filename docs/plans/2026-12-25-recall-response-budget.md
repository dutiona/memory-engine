# fix(mcp): a bounded recall answer, and one memory in full by its id (#1245)

## Outcome

A `recall` search shows at most 3,000 bytes of each memory, so at most 30,000 bytes of memory text in one answer (JSON escaping and the other
fields come on top). A longer memory shows the passage that matched, where it sits, its full size and the arguments of the call that reads it.
`recall` with an `id` instead of a `query` returns any memory a search could return, and no other, up to 30,000 bytes a call. A memory of 3,000
bytes or less is answered as today, byte for byte. On production one recall returned 115,825 bytes; 3.4% of recent memories are over 3,000.

## Constraints

Michaël, 2026-12-25:
- Each memory in a recall answer is cut at 3,000 bytes, showing the passage that matched and saying clearly that it was cut, with its full size.
- A session can ask for one memory in full by its id, through `recall`, not a fifth tool: exactly one of `query` and `id`; with `id`, an optional
  `from` byte offset; the answer holds the text from there up to a fixed size, with the offset to ask for next.
- The visibility rules of a search apply. An id the session may not read gets the same refusal as a missing one. A forgotten memory is refused.
- The read is logged like any recall. Text is cut on a character boundary. The cut result names the exact call that reads the rest.
- Four tools and no limit argument, still. Both parts in one PR.

Limits of the PR:
- In ADR-0020, section 8 only. No change to `context.rs`, the SQLite search, `store/facts.rs` (all #1228's) or the plugin (its text follows with #1228's release).
- The lighter database read that the issue also asks for waits for #1228, so the PR says `Refs #1245` and the issue stays open for it.
- MSRV 1.89: no `str::floor_char_boundary`. The Claude API refuses `oneOf` at the top of a tool's schema, so the server checks "exactly one".

## The answer

A cut search result, then a middle and the last piece of a read (the fields before `truncated` left out). `recall` holds the arguments of the call
that reads on, `project` included when this call named one: the whole memory from its start after a search, the next piece after a read. The last
piece has no `recall`. A memory shown whole has no `truncated`. A read has no `search` key.

```json
{"results":[{"content":"...","date":"...","id":412,"kind":"remembered","machine":"laptop","scope":"user","truncated":{"from":41200,"recall":{"id":412},"size":89426,"to":44198}}],"search":"hybrid"}
{"results":[{"truncated":{"from":30000,"recall":{"from":60000,"id":412},"size":89426,"to":60000}}]}
{"results":[{"truncated":{"from":60000,"size":89426,"to":89426}}]}
```

## Implementation sequence

Paths are under `crates/memory-engine-mcp/` unless they start with `docs/`.

- [ ] **1. Read one memory by its id, with a search's visibility.** `src/tools/{mod,recall,set_level}.rs`, new `src/tools/passage.rs`, new
  `tests/recall_budget.rs`, `tests/{lean_surface,recall_log}.rs`, `docs/reference/recall-log.sql`.
  - Red, `cargo test -p memory-engine-mcp --all-features --test recall_budget` (today: ``missing field `query` ``):
    - `a_read_refuses_what_a_search_would_not_return`: a missing id, a negative one, a root fact, another machine's bucket, another project, a forgotten, an
      ended and a not yet valid memory, each with and without `from: 1000000`. Each answers `not found`, and its record has `fact_ids: []`.
      With `project` naming the other project its memory is readable and the session's own project's is not. An unknown project gets a search's error.
    - `an_id_reads_the_whole_memory_in_pieces`: 89,426 bytes with an `é` across byte 30,000. Following `truncated.recall` until it is absent takes 3
      calls of at most 30,000 bytes, and the pieces joined equal the memory. A short memory comes whole, without `truncated`.
    - `query_and_id_are_exclusive`: neither, both, and `from` with `query` are errors that say what to send. For a readable memory, `from` at or past its
      size is an error that names the size; `from` inside a character starts at that character.
  - Red, `--test recall_log`: `a_read_by_id_is_not_a_model_initiated_recall`: a linked read leaves the documented query's rows unchanged.
  - `tools_list_is_exactly_the_model_tools`: recall's `required` is now absent.
  - `mod.rs`: `owned_fact` becomes `fact_in(ctx, id, homes: [Home; 2])`. `set_level`, its one caller, passes its own Home and `User` as before, so it gains no reach.
  - `recall.rs`: `Args { query, id, from: Option<usize>, project }`, all optional, unknown keys and a negative `from` still refused. `context_home(ctx, project)` is the `project` match of `search`, now shared with `read`.
    `read` goes in this order: the Home; `fact_in(ctx, id, [context, User])`; valid now, as a search's filter has it (`set_level::live`, and `t_valid`
    absent or past, which `live` leaves out on purpose; a comment names the filter it repeats); else the answer `not found`, as `forget` and `set_level`
    give it: an ordinary answer with its record, not an error.
    Only then does it look at `from`, so no error reveals a hidden memory or its size.
  - `passage.rs`: `floor(text, at)`, the character boundary at or below `at`. `READ_BYTES = 30_000`: the largest compaction summary seen (28,856 bytes) takes one call.
  - Record: `read: {id, from, to}`, `project_arg`, `scope`, `fact_ids: [id]`; refused: `read: {id, from}`, `fact_ids: []`. `recall-log.sql` leaves out
    records that have `read`: they are not searches, and would raise the ratio that decides on per-prompt recall.
  - Commit: `feat(mcp): read one memory in full by its id through recall`
- [ ] **2. Cut each search result to the passage that matched.** `src/tools/{passage,recall}.rs`, `tests/{recall_budget,recall_log}.rs`.
  - Red, `cargo test -p memory-engine-mcp --all-features --lib passage`, against a stub that returns the start: `the_hits_are_the_full_text_indexes` (a query of
    `ete store` finds `Été`, `stored` and `storing`, not `story`); `a_stray_function_word_does_not_win` ("what does" once at the start, "kestrel" from
    byte 40,000); `more_distinct_words_beat_more_repeats` (one word repeated and interleaved with others at distant places, so a stem given to the
    wrong hit fails it); `a_query_word_the_index_splits_shows_the_start`; `a_nul_does_not_shift_the_hits`; `no_word_found_shows_the_start`; `every_cut_falls_on_a_character_within_the_cap` (multi-byte text
    shifted a byte at a time, a hit at the very start and end, one word longer than the cap).
  - Red, `--test recall_budget`: `large_memories_answer_within_the_budget`: nine 89 KB memories and one of 1 MiB, each with one planted sentence at its start, middle or end. Each
    result is at most 3,000 bytes and holds its sentence, with the full `size` and a `recall` that, sent as it is, reads from byte 0, under `project` too. It prints
    the sentences found per 1,000 tokens (bytes / 4) in the full texts and in the answer, for the PR: the measure the issue asks for.
    `a_memory_of_3000_bytes_is_unchanged`: equal to today's six fields; 3,001 bytes is cut.
  - Red, `--test recall_log`: `a_cut_result_is_logged_with_the_bytes_shown`: `cut: [{id, from, to}]`, absent when nothing was cut, and
    `settings.caps.item_bytes`. The passage shown cannot be recomputed once the rule changes, so the log keeps it. `results_log` is shared with the
    session start and stays as it is.
  - `passage(text, query, max) -> rusqlite::Result<Range<usize>>`. SQLite finds the hits, with the index's own tokenizer: the text and the query's words go into
    an in-memory FTS5 table declared `porter unicode61` as the store's is. `highlight()` marks where each hit starts and ends (the two marks are
    characters the text does not hold; a NUL, where it would stop, is indexed as a space). An `fts5vocab` table of type `instance` gives the stem of each hit,
    restricted to the query's stems and ordered by `offset`, so both lists are in text order and pair one to one. They differ in length only when SQLite
    splits a query word in two (one holding U+0345, say): then the start is shown. No stemmer of ours to keep in step, and accents fold as in the index.
  - The query's words come from `words()` and are quoted by `fts_terms`, so none is FTS5 syntax. A short list of English function words is left out first.
    The span of at most `max` bytes with the most distinct stems wins, then the earliest: two pointers over the hits. The window is centred on the span,
    its start moved up to a character and its end down, so it never passes `max`; a word longer than `max` is cut. No hit: the start.
  - An SQLite error is logged as a warning and the start is shown: a search that worked still answers.
  - Only memories over 3,000 bytes pay for it, off the async runtime (`spawn_blocking`). A prototype on SQLite 3.55.0 took 3 ms for 94 KB, 27 ms for 1 MB and 1.5 s for
    16 MB. Accepted worst case: ten captures at the 16 MiB limit cost about 15 s; the largest memory met on production is 89 KB. The PR gives the same three
    figures on the bundled SQLite, from an ignored test, and `large_memories_answer_within_the_budget` includes one memory of 1 MiB, `remember`'s limit.
  - Known limits, documented: a memory found only by meaning, or only by a function word, shows its start. #1084's per-chunk vectors are the later, better source.
  - Tool description: `query` or `id`, not both; a memory over 3,000 bytes is cut to the passage with the most of the query's words, or its start; a
    result with `truncated` is a part, and `truncated.recall` holds the arguments that read it: from its start after a search, the next piece after a read. The sentences on visibility, `project`, claims and the query's limit stay.
  - Commit: `fix(mcp): cut a long recall result to the passage that matched`
- [ ] **3. Write the contract down.** `docs/design/adr/0020-harness-neutral-lifecycle-api.md`, section 8, holds the rules: the two forms of `recall`, the two sizes,
  `truncated`, the refusal; still four tools and no limit argument; the call record's `read` and `cut`, and that a read by id is not a model-initiated recall.
  `docs/reference/mcp-server.md` holds what a caller looks up: both answers above as examples, the Homes table, the record fields, `passage` in the module tree.
  No executable behaviour. Commit: `docs(adr): give recall a response budget and a read by id`

## Documentation

Item 3. Two follow-ups for #1228's release, named in the PR: the plugin's `SKILL.md` can mention reading by id, and ADR-0020 section 9 ("Model recall") does not
know `read` and `cut`.

## Testing

Integration tests over HTTP for the contract, unit tests for the passage rule. No end-to-end run of the plugin: it is unchanged. Only one existing assertion changes
(`required`); any other failure is a regression, not a test to adapt.

## Verification

Every command of "Verify" in `AGENTS.md` on the final commit, unpiped, at most 6 jobs, plus `cargo +1.89 build --workspace --tests --examples`. Not run: the image
build (no `Containerfile`, `.containerignore` or `Cargo.lock` change) and the plugin's gate (plugin untouched).

Operations: worktree and branch `fix/1245-recall-response-budget`; plan issue published before approval; PR; `/super-review` (Full: agy and Vibe); `/finish-pr`; the
orchestrator squash-merges.
