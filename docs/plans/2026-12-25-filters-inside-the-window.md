# Search filters apply inside both channels, before their top-k (#1243)

## Outcome

A search returns the eligible facts of its scopes however many ineligible ones outrank them. Valid time (now, `valid_at`, period),
pinned and minimum importance are applied inside the full-text and vector channels, before each keeps its best k. After that cut only a
concurrent write or the clock can drop a fact (decision 4). A session start reads the fact rows it reads today, plus one per ineligible fact that outranks an
answer. With the `ann` feature, HNSW keeps serving. No schema change, no change to fusion or to the 3x depth.

Reproduced on main (f363075), a throwaway test, each query with one eligible fact: `pinned_only` behind 3 unpinned facts, a minimum importance
behind 3 lesser facts, a plain text search at limit 10 behind 40 facts whose valid time has ended, and a period search at limit 4 behind
the same 40, all answer 0 results. `hybrid_search_present_survives_overfetch_attrition` with the issue's longer text fails too.
#1278 and #1288 did not change this: the store listing and the archives apply the whole filter, the two channels do not.

## Constraints

- "eligible facts are returned whenever they exist within the scoped store" (issue). ADR-0021 §5: "Filtering after top-k is forbidden."
- "Push the supported predicates into both channel queries [...] extend `FactFilter` for period overlap and minimum importance." Period
  overlap is there already (`TemporalFilter::InPeriod`).
- "Residual predicates (anything a backend cannot express): iterative refill with an explicit exhaustion diagnostic." SQLite can express
  every predicate, so nothing is residual: no refill and no diagnostic.
- "Keep the brute-force vector fallback for ANN filters until ANN honours the same contract."
- "The extended `FactFilter` is covered by the storage conformance suite, or the backend that cannot honour it says so." Postgres
  implements no `SearchIndex`, and its crate doc says so.
- A session start stays within 2.5 s on slow disks (`BUILD_DEADLINE`, `memory-engine-mcp/src/context.rs`): a pushed predicate reads no
  fact row the Home index spares today, but for an ineligible fact that outranks an answer.
- Out of scope: the 3x depth, RRF and any other ranking change (#1240), schema changes, the Postgres search.

**Order with #1240:** this one first. #1240 compares fusions on the gate of #1238; its baseline must be recorded on channel lists that hold
only eligible facts, because the ranks RRF reads change here for a store that has ineligible ones.

## Decisions

1. **A scoped full-text search tests valid time, pinned and importance on the ranked facts, one at a time, best first, and stops at k.**
   `idx_facts_home` holds none of these columns, so putting them in today's `IN (SELECT ... INDEXED BY idx_facts_home)` reads every fact of
   the Home. Pages read on a synthetic store (10,000 facts in the Home, 4 KB vectors, 5% ended, 5,982 matches, k = 180), channel then
   channel plus hydration: today 190 and 561; the predicate in the subquery 5,533 and 5,713; the walk 428 and 608. The walk and the
   subquery give the same answer. Hydration (`fuse_and_fetch`) reads the rows of all k candidates anyway, so the walk adds only the rejected.
   - Rejected: more columns in the index (a migration of the live store, for rows hydration reads anyway); refill rounds from
     `me-query` (BM25 again each round, and a window still); one statement over an ordered subquery (SQL does not guarantee its order).
2. **Minimum importance has one home, `FactFilter`.** `list_filtered_facts_by_importance` loses its `min_score` argument and the archive its
   separate test. Both types are re-exported by the facade, so a caller that builds `FactFilter` without `..Default::default()` or implements
   the storage port must adapt; the only ones known are in this repository.
3. **HNSW applies the whole filter to its candidates, so it serves every filter over active facts.** Every search will name a valid time, and
   `should_use_hnsw` accepts only `Active` with no pinned, metadata or ids today: unchanged, an `ann` build would keep an index that no search
   reads. Its candidates are already checked in one SQL statement; given the rendered filter, that statement honours the same contract, and
   when the widening does not fill the limit the exact scan answers. Only `IncludeExpired` is refused: the index holds no expired fact. The
   issue keeps the exact scan "until ANN honours the same contract"; this plan reads the contract as: no refused fact is returned, and a limit is
   never left short while an eligible fact exists. HNSW then meets it. It stays approximate in which eligible facts it finds first, for a
   metadata or pinned search too, where the scan is exact today. No deployed build has `ann`.
4. **"Now" is read when the channels start, and again at hydration.** A fact that ends during the embedding wait is still not served. One that
   starts during it is missed by that search, where today it can be served; accepted and documented.
5. **Accepted costs.** The walk's ranking sorts all of a Home's matches instead of keeping k. A pinned or importance search by text can read
   every match of its Homes when few pass; only the CLI and library callers send one.

## Implementation sequence

Items 1 to 3 change no search result of the engine. They land first, so that no commit reads a whole Home or idles HNSW.

- [ ] **1. `FactFilter` carries the minimum importance.**
  - Files: `crates/me-storage/src/{filter,graph}.rs`, `crates/me-backend-sqlite/src/sqlite/{convert,graph,search_index}.rs`,
    `crates/me-archive/src/search.rs`, `crates/me-query/src/execute.rs`, `crates/me-consolidate/src/lib.rs`, `crates/me-test-support/src/{search,graph,lib}.rs`.
  - Failing test: conformance body `search::channels_fill_k_with_admitted_facts`, registered in `all_behaviors_into!`. Each case seeds four
    refused facts, then one admitted, all with one text and one vector; `lexical_search` and `vector_search` at k = 1, and `get_facts` over
    all ids, each return exactly the admitted id, unscoped and with `scope_ids([1])`. Cases: `AsOf(t)` (refused: ended at `t`, or starting
    after it), `InPeriod` (refused: ended at its start, or starting at its end), `pinned(true)`, `min_importance(0.5)` (refused 0.4, admitted 0.5).
  - Red: `cargo test -p me-test-support --features test-util channels_fill_k` does not compile without the field; with the field not yet
    rendered, the importance case returns a refused fact.
  - Change: `pub min_importance: Option<f64>` and `pub const fn min_importance(self, min: f64) -> Self`; rule `importance_score >= min`, rendered by
    `build_filter_sql`. `list_filtered_facts_by_importance(&self, filter, limit)`; `FactStore::list_by_importance_filter` loses its own floor;
    `list_by_importance_score` adds the predicate to its `FilterSql`. `visible_filter` sets the field. `admits` destructures and tests it; `search_archives` drops its test.
  - Tests to extend: `each_dimension_admits_only_what_it_names` (at the floor, below it);
    `filtered_by_importance_applies_its_filter_before_the_limit` (floor in the filter); `every_filter_shape_answers_as_without_the_index`,
    whose fixture proves too little today: `homes()` gives a valid time to scope 1 alone, which no scoped shape reads. Spread `t_valid`
    and `t_invalid`, past and future, and importance 0.2 and 0.8, over every scope, and cross a 0.5 floor into
    `filter_shapes`, which replaces the test's own `floor` loop.
  - Green: the red command, then `cargo test -p me-backend-sqlite -p me-archive -p me-query -p me-consolidate --all-features`.
  - Commit: `refactor(storage): carry the minimum importance in FactFilter`

- [ ] **2. A Home's full-text search tests what its index lacks on the facts it ranks, and on no other.**
  - Files: `crates/me-backend-sqlite/src/search/{fts,filter_sql}.rs`, `crates/me-backend-sqlite/src/sqlite/{convert,search_index}.rs`.
  - Failing tests:
    - `a_home_full_text_search_reads_no_fact_row` also searches with `AsOf(now)`, `pinned(true)` and `min_importance(0.1)`: matches before `facts`
      points at the empty table, `Ok([])` after. Today SQLite answers "database disk image is malformed" (checked on a copy of the shape).
    - `every_filter_shape_answers_as_without_the_index` counts the non-empty period among the shapes the Home index serves.
    - `fts::tests::the_row_test_stops_at_the_limit` calls `fts_search_filtered` itself, with two hand-written fragments: a filter
      `f.t_expired IS NULL` with `by_home: false`, and a row test that reads the metadata. The second-ranked fact has malformed metadata, made as in
      `malformed_metadata_under_a_valid_query_is_a_storage_error` (which drops the Home index; this filter does not name it). Limit 0 answers nothing,
      limit 1 the first fact, limit 2 a storage error: no row past the k-th admitted is read, and a row test's failure is reported as a fault.
    - `lexical_malformed_query_is_empty_not_error` also runs scoped under `AsOf` (green before; it guards the walk's error path).
  - Red: `cargo test -p me-backend-sqlite --all-features search_index::tests` fails the first two; the third does not compile before the new parameter.
  - Change:
    - `lexical_search` renders the whole filter. When that is `by_home`, it also takes `home`, a copy with `Active`, no pinned and no minimum importance:
      what the channels send today, metadata included, so that part keeps its reads and its errors. If `home` differs from the filter, `home` ranks and
      the whole filter is the row test: nothing is split, so a field added later is tested without a change here. A comment on `home` says that it must
      clear every field the Home index does not hold, or a session start reads its Homes' facts. The metadata read again on the row cannot fail where
      the subquery did not: `json_valid` is a constraint of the table.
    - `fts_search_filtered(conn, query, limit, filter, row_test: Option<&FilterSql>)`. `None`: today's SQL. `Some`: the same ranking statement without its
      `LIMIT`, walked in order while fewer than `limit` are kept; a fact is kept when the prepared `SELECT 1 FROM facts AS f WHERE f.id = ? AND (<row test>)`
      finds it. Both statements run on one connection, the first still open, so they read one snapshot. Errors of both go through `no_match_or_fault`:
      it reads an error as no match only when the query string fails alone, so a row test's failure stays a fault.
    - `build_filter_sql` sets `by_home` for a period with `start < end` too, so a scoped period search still reads only its Homes' vectors; a scoped period
      listing then uses the Home index as an `AsOf` one does, with the same answer. An empty period renders `0`, which `INDEXED BY` a partial index
      refuses: it keeps the join.
  - Green: `cargo test -p me-backend-sqlite --all-features`.
  - Commit: `perf(storage): test a Home search's row-only predicates in rank order`

- [ ] **3. HNSW applies the filter it is given.**
  - Files: `crates/me-backend-sqlite/src/search/{ann,strategy}.rs`, `crates/me-backend-sqlite/src/sqlite/{mod,search_index}.rs`.
  - Failing test: `hnsw_tests::hnsw_serves_a_search_that_names_a_valid_time`, threshold 0. The index holds a nearest fact whose valid time has ended and a
    current one; a nearer current fact is then inserted with `FactStore`, behind the index's back. Under `AsOf(now)` and under a period, limit 1
    returns the indexed current fact: only HNSW, filtering, can answer that. Limit 2 exhausts the widening, and the exact scan returns the two
    current facts, never the ended one.
  - Second test, `hnsw_answers_every_filter_shape_in_full`: over `filter_shapes`, as many ids as the exact scan, each admitted by `get_facts`. Not
    the same ids: most scores of that fixture tie, and HNSW does not order ties by id.
  - Red: `cargo test -p me-backend-sqlite --all-features hnsw_serves_a_search` returns the fact the index does not know.
  - Change: `VectorSearchStrategy::search(&self, conn, query_embedding, embed_dim, limit, filter: &FilterSql)`. `fetch_candidate_embeddings` renders
    `{HAS_VECTOR} AND ({clause}) AND id IN (json_each)`, and the exact fallback is `vector_search_filtered` under the same filter. The widening loop
    does not change. In `should_use_hnsw`, the list of refused dimensions becomes `temporal != IncludeExpired`. `rich_filter_falls_through_to_brute_force`
    keeps its assertion and loses its name. `BruteForce`, which only its own tests still use, goes first, in its own commit:
    `refactor(storage): drop the BruteForce strategy no search uses`, with the comments that still name it (`hybrid.rs` in `me-query`,
    `search/mod.rs` in the facade).
  - Green: `cargo test -p me-backend-sqlite --all-features` and `cargo test -p memory-engine --all-features --test ann_recall_test`.
  - Commit: `perf(storage): let HNSW apply a search's whole filter`

- [ ] **4. Both channels run under the query's whole filter, and the compensations go.**
  - Files: `crates/me-query/src/{hybrid,execute}.rs`, `crates/memory-engine/src/engine/tests.rs`,
    `tests/eval/conformance/temporal_consistency.rs`, `crates/me-types/src/types/search.rs` (rustdoc).
  - Failing tests:
    - `hybrid_search_present_survives_overfetch_attrition`: the eligible fact is `"present rust fact plus two words"`, in `Fts`, `Vector` and `Hybrid` modes
      (equal vectors go to the older fact, so it is last there too).
    - `execute_query_filters_search_results_before_limiting`: the issue's case, three stronger unpinned facts of importance 0.1 and one pinned at 0.9;
      `pinned_only()` and, separately, `min_importance_score(0.5)`, limit 1. Three are enough: the nine candidates hold the fourth, but the
      results are cut to three before the post-filter (run on main: 0 results for both).
    - `period_search_survives_out_of_period_attrition`: twelve facts outside the period instead of five, more than today's window of nine.
  - Red: `cargo test -p me-query present_survives`, `cargo test -p memory-engine --all-features --lib filters_search_results_before_limiting` and
    `cargo test -p memory-engine --all-features --test eval out_of_period_attrition` each find an empty list.
  - Change:
    - `channel_bounds` becomes `channel_depth(&SearchQuery) -> usize`, same formula; the caller gives the filter: `visible_filter(query, scope_ids, valid_time)`
      in `execute_search_path`; type, scopes, metadata and `valid_time.temporal()` in `port_hybrid_search`.
    - Remove `rerank_depth = 3 x limit`, the copies of text, type, scope and metadata onto `search_query` (only its mode and limit are read after this), both
      `retain`s, and the second truncation. What is left of `post_filter` is the expired probe: rename it so.
    - `fuse_and_fetch` still hydrates under the channels' filter with "now" read again: the check for a fact moved, forgotten, unpinned or ended since.
      SQLite reads those rows by id under the longer filter too (with `is_pinned = ?` through `idx_facts_pinned (is_pinned=? AND rowid=?)`).
  - Green: the three tests, then `cargo test --workspace --all-features`; the assertions of `mod hydration` and of
    `valid_time_is_judged_at_hydration_not_before_the_embedding_wait` do not change.
  - Commit: `fix(query): filter inside both channels, before their top-k`

- [ ] **5. The docs say what the channels do.** No executable behaviour, so no failing test.
  - Files: those of the next section.
  - Green: `uv run --locked sphinx-build -b html -W --keep-going -E docs docs/_build` ends without a warning.
  - Commit: `docs: describe filtering inside the search channels`

## Documentation

- `docs/advanced/hybrid-search.md`: the introduction, Overfetch Strategy (3x serves fusion and races, no longer attrition), SQL-Level Filters, the
  hydration filter, `rerank_depth` ("beyond temporal 3x"), Two-Phase Search and the widening loop (HNSW applies the whole filter).
- `docs/advanced/bi-temporal-semantics.md`: the channels apply valid time; the attrition paragraph goes; decision 4's limit comes.
- `docs/usage/querying-memory.md`, Temporal filtering: "This is a post-filter applied after FTS/vector scoring" and its 3x sentence go.
- Rustdoc, in the item that changes the code: `FactFilter` (its note keeping `min_importance` out), `FilterSql::by_home`, `FactGraph::get_facts`,
  `port_hybrid_search`, `Channels::filter`, `execute_search_path`, `visible_filter`, `should_use_hnsw`, `search_archives`,
  `QueryDiagnostics::candidates_before_filter` (it now counts admitted candidates; the serialized name stays), `ChannelScore::rank` (a rank among eligible facts).

## Testing

- Port contract: the conformance case of item 1, true for any ranker. Correctness of the split: every filter shape against the plain join, order,
  scores and ties included. Row reads: the empty-table and stop-at-the-limit tests, which count rows and never clock them.
- `cargo test -p memory-engine-mcp --all-features --test session_start` keeps the session start's deadline behaviour.
- Not tested: a real slow disk (see the count below), and the accepted costs of decision 5.

## Verification

- The storage port and a shared type change, so the whole `Verify` block of `AGENTS.md` runs, unpiped, fuzz lines included. Skipped: the image build (no
  change to `Containerfile`, `.containerignore` or `Cargo.lock`) and the plugin gate (`plugins/` untouched).
- Before the merge, one read-only count on the live store or a restored copy, which bounds the rows a session start can read more than today:
  `SELECT scope_id, count(*) FROM facts WHERE t_expired IS NULL AND (t_valid > :now OR t_invalid <= :now) GROUP BY scope_id;` with `:now` in the
  store's RFC 3339 form. Conflict resolution and forgetting also set `t_expired`, so few are expected; not checked. If a Home holds more than
  180, the candidates one channel of a session start asks for, stop and decide before merging.
- After the deployment, not a condition of the merge: compare the `full_text` mark in `recall_injections.settings` before and after.
