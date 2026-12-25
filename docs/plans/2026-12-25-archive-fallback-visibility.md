# fix(archive): archived facts obey the query's scope and valid time, and follow the live results (#1244)

Lens: security-first. The guard lands before the change of ranking.

## Outcome

An archived fact reaches a caller only through the filter `me-query` built from the scope ids it resolved for the live
search: the same scope set, fact type, pinned flag, valid time and metadata, plus the minimum importance. The filter
runs before scoring and before the top-k heap. Live results keep their order; archived hits follow, only in the room the
limit leaves. A filter the archive cannot evaluate is an error, never more facts.

**Urgency: none today.** Production cannot reach this path. The image builds `memory-engine-mcp` and `memory-engine-cli`
with default features (`Containerfile`), `cargo tree` finds no `me-archive` in their graph, and neither crate names
`archive` or `include_archives`. The fix must land before a deployment enables the feature.

**Reproduced on `e7de5b1`** with four facade tests, all red for the reason the issue gives: a query on project A returned
B's archived fact; ended and future-dated archived facts were returned "now"; with a limit of 2 and three live matches,
both results were archived; an explicit `Fts` query returned an archived vector match.

## Trust boundaries

| What gets in | What it reaches today | Guard, and how it closes |
| --- | --- | --- |
| A query on a known scope | every scope's archived facts: `search_archives` checks type and metadata only | Item 2: `admits`, on a filter the facade cannot build itself. `Some([])` admits nothing. An unscoped library query keeps reading every scope in both tiers; the day the live one is closed, this one closes with it, since both read one filter |
| The default "now" query | superseded facts (`t_invalid` passed) and future-dated ones | Item 2: the valid-time half of the filter |
| A default `FactFilter`, or a future temporal mode | would list everything if the evaluator skipped it | Item 2: an error; the facade logs it and returns the live results alone |
| A future `FactFilter` field | would be ignored silently | Item 2: exhaustive destructuring, so the build breaks |
| `text("")` or blank text, or no search input at all | every archived fact (`contains("")` is true, and a match-all branch). Live search answers nothing to a blank text; without a search input the facade never searches the archive | Item 3: neither matches anything |
| An archived text match (score 1.0) | displaces live hits and reverses the BM25 order | Item 4: two tiers |

Accepted, unchanged:

- A tampered pak can claim any `scope_id`: `read_pak` does not compare the manifest hash, `verify_archives` does. Writing the archive directory takes the same access as writing the database beside it.
- A pak from before scopes reads as root (`scope_id` defaults to 1), as its live row did.
- `erase` does not reach paks (documented in `docs/reference/cli-inspector.md`), so an erased fact also held by a pak stays findable inside its scope.

## Constraints

- "Two-existing-scopes test: no cross-scope archive hit."
- "Mixed-score test: live lexical order preserved, archive hits after."
- "Both under the `archive` feature in the matrix gate."
- "Keep hot and cold results in explicit tiers (live first, archive appended, each in its own order)"; "recompute diagnostics after merging".
- ADR-0021 §5: "Filtering after top-k is forbidden." §6: "An empty scope resolves to nothing, never to everything".
- System time cannot apply: `t_expired` is what makes a fact archivable. Decay and dedup set only `t_expired` (`FactStore::expire`), conflict resolution also sets `t_invalid` (`expire_and_invalidate`). So a decayed fact stays findable now, and a superseded one is found only at an earlier `valid_at` or period.
- No edit to `me-backend-sqlite`, the consolidation crates, or `me-types` `facts.rs` and `scope.rs` (#1250, #1277). No schema or pak format change.

## Implementation sequence

- [ ] **1. `me-query` hands out the visibility filter with the answer.** No behaviour change.
  - Files: `crates/me-query/src/execute.rs`, `crates/memory-engine/src/engine/query.rs`.
  - Change: private `fn visible_filter(query: &MemoryQuery, scope_ids: Option<Vec<i64>>, valid_time: ValidTime) -> FactFilter`, moved out of `execute_store_path`, which calls it. `QueryExecution::Executed` becomes `Executed { response: QueryResponse, visible: FactFilter }`; `visible` is built after the live answer from the ids already resolved, so `ValidTime::Now` is read after any embedding wait, as hydration does. That is a second read of the clock: a fact whose validity starts or ends between the two reads may differ between the tiers, as a write between two reads already may. The facade matches `Executed { response, .. }` for now.
  - No new test: the existing store-path tests pin the function. Green: `cargo test -p me-query` and `cargo test -p memory-engine --all-features --lib execute_query` pass before and after.
  - Commit: `refactor(query): hand the query's visibility filter out with its answer`
- [ ] **2. An archived fact passes the filter before it is scored.**
  - Files: `crates/me-archive/src/{search,manage,lib}.rs`, `crates/memory-engine/src/engine/{archive,query}.rs`; comments in `crates/me-query/src/{execute,hybrid}.rs` and `crates/me-storage/src/filter.rs`.
  - Red, facade (`engine/archive.rs`, through `archive()` on a file store): `a_scoped_query_leaves_out_another_projects_archived_facts` (scopes `project-a` and `project-b`; exact on each, and unscoped as the control); `an_archived_fact_passes_the_filters_its_live_twin_passes` (plain, ended, planned and weighty facts, each live and archived; now, two `valid_at`, two periods, importance, type, each beside the same text, because the archive is searched only for a query with a search input: both tiers give the same names). `cargo test -p memory-engine --all-features --lib engine::archive` fails on both.
  - Red, `search.rs` (with the parameter added and unused): `hidden_facts_never_take_a_visible_facts_place` (limit 1, five scope-2 facts matching text and vector, one scope-1 fact matching text only, scope ids `[1]`: the scope-1 fact; it fails if the filter ever moves behind the heap); `each_dimension_admits_only_what_it_names` (a table over `admits` itself: scope ids and ids with `None`, `[1]`, `[]`; type; pinned; metadata; `t_valid == at` admitted, `t_invalid == at` hidden, `t_valid == end` hidden, `t_invalid == start` hidden, reversed period nothing); `a_filter_without_a_valid_time_is_refused` (`Active`, `ValidDue`, `IncludeExpired`: `MemoryError::Internal`). `cargo test -p me-archive --lib`.
  - Change: `search_archives` and both `search_archives_fallback` take a required `visible: &FactFilter`; the facade passes the one from `Executed`. Private `fn admits(visible: &FactFilter, fact: &Fact) -> Result<bool>` destructures `FactFilter` with no `..`. `scope_ids` and `ids`: absent, or the list holds the value, so an empty list admits nothing. Type, pinned and metadata (`MetadataPredicate::holds`, which the SQLite crate already tests against its SQL) as in the live filter. `AsOf(t)`: `t_valid` absent or `<= t`, `t_invalid` absent or `> t`. `InPeriod`: `start < end`, `t_valid` absent or `< end`, `t_invalid` absent or `> start`. Any other mode is `MemoryError::Internal`, on purpose stricter than the SQLite compiler, which renders `Active`, `ValidDue` and `IncludeExpired`: here `Active` would hide every archived fact, `IncludeExpired` would drop the valid time, and `Active` is the default, so a forgotten valid time must fail. The loop skips a fact unless `admits` holds and its `importance_score` reaches `query.min_importance_score`, which `FactFilter` does not carry. `search_archives` no longer reads `query.fact_type` or `query.metadata`.
  - Existing unit tests pass a helper filter `AsOf(now)`; the two period tests pass the matching `InPeriod`. The old type and metadata tests go: the table is their one home.
  - Comments that stop being true are cut, not patched: the carve history around "itself unscoped" (`query.rs`, `execute.rs`, the doc of `scope_miss_suppresses_unscoped_archive_fallback`), "never a Rust copy" (`hybrid.rs`), "nothing but `me-types`" (`me-archive/src/lib.rs`), the consumers of `FactFilter` (`filter.rs`).
  - Green: both commands pass. Commit: `fix(archive): admit an archived fact only through the query's visibility filter`
- [ ] **3. A query without a usable search input matches no archived fact.**
  - File: `crates/me-archive/src/search.rs`. Red: `a_blank_text_matches_nothing` (`""` and `"  "` against `"two  words"`: no result; with an embedding, the vector match alone). `cargo test -p me-archive --lib a_blank_text`.
  - Change: the text channel runs only when `text.trim()` is not empty. The match-all branch goes, with its test `no_query_matches_all_facts`: the facade never reaches it (`has_search()`), and it lists every admitted fact. The three tests that leaned on it (`missing_pak_file_is_skipped`, `limit_zero_returns_empty`, `path_traversal_entry_is_skipped`) get a text.
  - Green: the same command passes. Commit: `fix(archive): match no archived fact without a usable search input`
- [ ] **4. Live results first, archived hits in the room left.**
  - Files: `crates/memory-engine/src/engine/{query,archive}.rs`, `crates/me-types/src/types/{memory_query,search}.rs`, `docs/reference/api.md`.
  - Red: `archived_hits_follow_the_live_ranking_and_never_displace_it` (`Fts`, three live matches, two archived, limits 2, 3, 4 and 50: the live prefix equals the archive-less answer, the archived hits fill only the rest, `results_returned` counts both; and `archive_paks_scanned` is 0 at limit 3, 1 at limit 4). `cargo test -p memory-engine --all-features --lib archived_hits_follow`.
  - Change: the condition gains `response.results.len() < limit`, and the archive is searched with `limit - response.results.len()` as its limit; its hits are appended and `results_returned` is recounted. The merged sort and the truncation go.
  - Green: the same command, and `cargo test -p memory-engine --all-features --test archive_test --test all_features_store`. Commit: `fix(archive): list archived hits after the live ones, within the limit`
- [ ] **5. An explicit search mode leaves its other channel out.**
  - Files: `crates/me-archive/src/search.rs`, `crates/memory-engine/src/engine/{archive,query}.rs` (test, doc).
  - Red: `an_explicit_mode_leaves_its_other_channel_out_of_the_archive_search` (`Fts` and `Vector` over one text match and one vector match). `cargo test -p memory-engine --all-features --lib an_explicit_mode`.
  - Change: `Vector` drops the text channel, `Fts` drops the embedding, for scoring and for `paks_unscored`, as `execute_search_path` does for the live channels.
  - Green: the same command passes. Commit: `fix(archive): score only the channels an explicit search mode keeps`

- [ ] **6. Drop the manifest prune that never prunes.**
  - File: `crates/me-archive/src/search.rs`. `entry_is_prunable` returns `false` for every input. It goes, with `no_entry_is_pruned_without_a_sound_filter`; the reason (#387: `t_created` bounds say nothing about valid time) stays as one comment at the loop, and `t_created_outside_valid_time_window_is_not_pruned` keeps pinning it through `search_archives`, without its assertion on the removed function. The doc of `search_archives` loses its sentence on the prune.
  - No behaviour change, no new test. Green: `cargo test -p me-archive --lib`. Commit: `refactor(archive): drop the manifest prune that never prunes`

Items 3, 5 and 6 are small defects and dead code met on the way, folded as their own commits.

Delivery: this locked worktree and branch; one plan issue; one PR that closes #1244; `/super-review` (Full: agy and Vibe);
`/finish-pr`; the orchestrator merges.

## Documentation

Each text changes in the commit that makes it wrong.

- Item 4: `MemoryQuery::include_archives` (the field; the builder's text stays true) and `api.md`: "merged and re-ranked by score" becomes "archived facts pass the query's own filters and follow the live results, only when those leave room under the limit". `api.md` also gains `Archive` in the list of match types, whose scores have their own scale. `QueryDiagnostics`: `archive_paks_scanned` is also 0 when the live results fill the limit; `candidates_before_filter` counts live candidates only.
- Item 2: the same field doc says which archived facts a query finds: a superseded one only at a time when it was valid.
- No change to ADR-0021 (it already requires this) or `docs/advanced/reconstruction.md` (still true).

## Testing

- Unit tests in `me-archive` for the predicate and the heap; facade tests on a real file store for the two acceptance criteria. No end-to-end test: no binary reaches the path.
- Drift between the SQL filter and `admits` is held by the live and archived twins; exact boundary instants by the unit table.
- Not tested: a tampered pak (accepted above), the archive on Postgres (its fallback has no Postgres path).

## Verification

Each cargo command runs under the lane's build lock, unpiped, with its exit code read.

1. After each item: its green command, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`.
2. After items 1 and 2: `cargo check -p memory-engine` and the same with `--no-default-features --features backend-sqlite` print no warning: the archive-off build must not leave `visible` unused.
3. Before the PR: the whole matrix of `AGENTS.md`, "Verify", in its order. Skipped: the image build (no `Containerfile` or lock change) and the plugin gate (no plugin change).
4. `git diff origin/main --stat` names no file the constraints exclude.
