# fix(context): a session start carries its memories on a cold or loaded store (#1228, #1249)

## Outcome

A session start reads about a dozen database pages before it has something to serve, instead of 53,900, so it is served
after idle hours, under load and in a burst. Its answer no longer waits for the store's write lock. A keep-warm task makes the full
answer, not just the fallback, likely after a quiet period. When the server gives no usable answer, the plugin shows this
project's last good block, dated, at most 24 hours old. Acceptance: at least 95% of production starts served.

## Constraints

- PR 1 (server): one covering index; the seed and the full-text query rewritten onto it; keep-warm in the server; answer
  before the log row, with the ADR-0020 amendment; #1249 folded in.
- PR 2 (plugin): this project's last good block when the server gives no usable answer; always dated, never older than 24 hours.
- Not decided, so not planned: any warming timer on the dutiona host.
- Keep-warm never takes the one query-embed slot. The hook never parses JSON. Budgets stay 2,500 / 3,000 / 2,000 ms.
- rc.13 refuses a schema above 19, so a rollback must bring the store back to 19 without losing rows.

## Evidence the plan rests on (2026-12-25)

- The seed scans every active fact: 53,884 page reads, 15.7 s from disk and 0.14 s from memory on production.
- **Correction to the diagnosis: a cold file is not the only cost of an idle server.** A start at 14:59:18Z timed out with no `seed`
  mark, yet 100 seconds later the same scan needed no disk read. At 15:04Z the server had 105 MB of its 132 MB of private memory in
  swap, and the disks were 100% busy with a backup (70 ms a request). Swapped-out server memory is the likely second cause; it is not
  proven. Both costs grow with the pages a read touches, and in that same start the two small reads (`held`, `queue`) ended in
  34 and 96 ms. So the index is the fix under either cause; keep-warm has to run inside the server, not beside it.
- Bundled SQLite 3.54.1, the build production runs (same source id), on a synthetic store of 34,177 facts with the index of
  item 1: the seed 131 VM steps instead of 774,845; full text returns the same ids in the same order, and also does so when `facts` is
  replaced by an empty table, so it reads no fact row; an empty Home's listing 37 steps instead of 683,579.
- Full text with a real 123 to 128-word seed: about 3,100 pages, 0.21 to 0.35 s of CPU in memory. `diagnosis.md` said 421: it used 8 words.
- 12-22, a start every few minutes: 824 of 826 served, across the day's four backups. Since 12-23 15:46Z, starts mostly an hour or more apart: none served.

## Answers

1. **Promise after idle without keep-warm: the seed only.** The seed is about 13 pages. Full text is about 3,100 pages plus the rows it
   returns: 1.5 s at the scan rate measured from disk, 26 s at the rate of small scattered reads. It cannot be promised in 2.5 s. Such a start says
   `degraded (context lexical fallback)` and shows up to three memories. It counts as served.
2. **Keep-warm.** Every 5 minutes, the 8 Homes with the newest work, one read at a time. In memory: about 0.4 s of CPU a Home and no
   disk read. From disk, worst case: the 8 Homes' rows, at most the whole `facts` table (54,000 pages, 210 MB) plus the full-text pages: about
   30 s at the scan rate, several minutes when the disks are busy. After an eviction, the next cycle reads them again; until it ends, a start
   gets its seed. Whether a backup evicts them varies: they survived today's. Choosing the Homes reads the Home index alone, about 750 pages.
3. **Migration 19 to 20** builds one index (1 s in memory, about 30 s from disk) after the existing pre-migration copy (`VACUUM INTO`, 2.8 GB),
   which dominates: production's 6-hourly backup makes the same copy, checks it and uploads it in 6 to 9 minutes. The unit allows 30.
   The restore drill measures it before the deploy. **Rollback:** stop the unit, run the downgrade of item 1, start rc.13. No row is lost.
   `memory.db.v19.bak` stays the fallback, and loses what came after it.
4. **#1250 stays out, as its own PR (schema 21) before the same release tag.** One start-up runs both steps behind one copy, so
   staying out costs no extra downtime. Its trigger decides whether full text stays in step with `facts`, and a mistake there is silent and
   outlives a rollback, while an index can be dropped. It is worth doing: 5,000 embedding writes took 0.36 s instead of 2.11 s on the synthetic store.
5. **A forget.** Committed before the check: never served. Between the check and the answer: served once, the delivery window
   ADR-0020 already accepts, now without a commit inside it. In the client's block: on this machine a forget deletes every stored block. A
   forget made on another machine, or by `memory-engine-cli erase`, cannot reach it: that memory can still show for up to 24 hours, only when the
   server gives no answer, under a line that dates it and says it may have been forgotten since. The same holds if Claude Code dies between the forget and its hook.

## Implementation sequence: PR 1, server (`Refs #1228`, `Closes #1249`)

- [ ] **1. Schema 20: the Home index.** `crates/me-backend-sqlite/src/store/schema/{ddl,migrations,mod,tests}.rs` and snapshots, new
  `store/schema/downgrade_v20_to_v19.sql`, `docs/design/schema-evolution-policy.md`.
  ```sql
  CREATE INDEX IF NOT EXISTS idx_facts_home ON facts(scope_id, min(coalesce(t_valid, t_created), t_created) DESC,
    fact_type, json_extract(metadata, '$."capture"')) WHERE t_expired IS NULL;
  ```
  - Red: `migrate_v19_to_v20_adds_the_home_index`, `fresh_vs_migrated_home_index_converge`, `the_v20_downgrade_gives_back_v19_and_migrates_again`
    (runs the `.sql` file, compares the schema with v19's, keeps every row, migrates again).
    `cargo test -p me-backend-sqlite --all-features schema`.
  - Downgrade: one transaction, drop the index, set `schema_version` to 19 only where it is 20.
  - `malformed_metadata_under_a_valid_query_is_a_storage_error` drops the index first: the index now refuses the bad JSON it plants.
  - Commit: `feat(storage): index each Home's active facts by when the work happened`
- [ ] **2. Scoped searches and listings read the Home index.** `search/{filter_sql,fts,vector}.rs`, `sqlite/convert.rs`, `store/facts.rs`
  (`list_by_importance_filter`) in `crates/me-backend-sqlite/src`; `crates/memory-engine-mcp/tests/common/mod.rs` (`slow_scans`).
  - Red, in `sqlite/search_index.rs`, through the backend's own methods: `a_home_full_text_search_reads_no_fact_row` (same ids once `facts` points at an empty
    table's root page; tried on the bundled SQLite; the plan text cannot show it); `every_filter_shape_answers_as_without_the_index` (temporal variants, scopes none/empty/one/two, `ids`, `pinned`,
    metadata, type, a minimum score, excluded ids, tied scores; ordered results; full text, vector, listing). `cargo test -p me-backend-sqlite --all-features search_index`.
  - `FilterSql.by_home`: true only with a scope list (the `IN (json_each)` both renderers write), `TemporalFilter::Active` or `AsOf`, and no `ids`. Any other shape keeps today's SQL,
    because `INDEXED BY` a partial index that cannot apply is an error, not a slow query. Exactly three queries read the flag: `fts_search_filtered`, `vector_search_filtered` and
    `list_by_importance_filter`. `get_many` and `fts_count_expired` (which wants expired rows) never do.
  - Full text: `SELECT facts_fts.rowid, ... WHERE facts_fts MATCH ? AND +facts_fts.rowid IN (SELECT f.id FROM facts AS f INDEXED BY idx_facts_home WHERE {filter})`. The `+`
    carries a comment: without it the same query took 12 s. Vector and listing: `INDEXED BY idx_facts_home`.
  - Ties: today the scan's row order, the fact id, breaks them silently, and another index would change that. All three now sort by score, then id ascending, which is that order.
  - `push_metadata`, `KeyNotEquals`: `json_extract(metadata, '<path>') IS NOT ?`, the path a literal only for a key of `[A-Za-z0-9_]+`, else bound. The no-row-read test fails if
    that literal ever stops matching the index's.
  - `slow_scans` calibrates on the new query, or the burst tests stop being slow.
  - Commit: `perf(retrieval): filter scoped searches on the Home index`
- [ ] **3. The seed: one Home, newest work first (#1249).** `crates/me-storage/src/graph.rs`, `crates/me-backend-sqlite/src/{sqlite/graph,store/facts}.rs`,
  `crates/memory-engine/src/engine/{mod,activity,resume,tests}.rs`, `crates/me-test-support/src/graph.rs`.
  - Red: `newest_facts_rank_by_when_the_work_happened` (a late delivery ranks at its event time; a future `t_valid` ranks at its `t_created`);
    `the_seed_reads_the_home_index_without_a_sort`. `cargo test --workspace --all-features newest_facts`.
  - New port method `list_newest_facts_in_home(scope_id, limit, metadata)`: `scope_id = ?` (an `IN` list gets no gain), ordered by the index
    expression. `newest_facts_where` calls it. `list_facts_by_scopes_recent` keeps its order for `resume` and `load_context` and loses its unused `metadata`.
  - Commit: `fix(retrieval): seed a session start by when the work happened`
- [ ] **4. Answer, then log.** `crates/memory-engine-mcp/src/context.rs`, `crates/me-storage/src/lifecycle.rs`,
  `crates/me-backend-sqlite/src/{store,sqlite}/lifecycle.rs`, `crates/memory-engine/src/engine/lifecycle.rs`,
  `crates/me-test-support/src/{lib,lifecycle,read_only}.rs`, `tests/redaction_write_paths.rs`, ADR-0020, `docs/reference/{mcp-server,api}.md`.
  - Red: `a_locked_store_still_serves_its_block` (today `context timed out`); `a_forget_after_the_answer_keeps_the_row_it_served`;
    `a_reply_nobody_waits_for_logs_the_timed_out_row`; `a_failed_check_never_serves_a_block` (the check's read fails after retrieval: a status, no block); `a_stop_waits_for_the_row_of_an_answered_start` (`http_shutdown.rs`).
    `a_fact_forgotten_after_publication_makes_the_read_abstain` and `a_joiner_never_serves_a_fact_forgotten_during_the_flight` stay unchanged. The tests that read the log right
    after an answer, `a_completed_stop_names_the_injection_when_its_segment_ends` included, now wait for the row.
    `cargo test -p memory-engine-mcp --all-features --test session_start --test http_shutdown`.
  - `injection_standing(machine, event_id, facts) -> { held, stale }`: one `SELECT`, so one snapshot; it replaces `injection_held`, asked with no fact. In order: build the block; standing; `held` answers the
    status line and writes nothing; stale, or a clock past the budget, answers and logs the timed-out row; else send the block, then write its row. An error from the check answers its status: never an unchecked block.
  - The reply channel is the decision: a send that succeeds means the served row, one that fails (the handler closed it at its deadline) the
    timed-out row. The handler closes, then looks once more, so a block sent in time is never dropped and the row always matches the answer. A handler that a loaded host wakes late still answers that
    block: the client waits 4 s, and dropping it would lose ready memories to keep a number. That relaxes #1266's clock rule, and the ADR says so.
  - The task keeps the shutdown fence and the event's claim until the row is written: a stop waits for it, and a repeat still gets the status line alone. A failed write is
    one error log line, no retry. A row that another read of the event already wrote is kept and logged. After a crash before the write, the row is lost and a repeat is served again.
  - Deleted: `Otherwise`, `record_injection_or`, `injection_held`, `stale_facts`, `claim`, `in_budget`, the `SERVED`/`ANSWERED_LATE` atomics and their tests. `ended_ms.answered` replaces `ended_ms.lock`.
  - ADR-0020 amendment, same commit: the check, not the commit, is the linearization point; a row can hold a memory forgotten between the two; a served block's row can be missing after a crash; an
    uptake row names no injection when its segment ended before the start's row landed (repairing it would scan under the write lock); a late block's last bound is the client's own timeout.
  - Commit: `fix(mcp): answer a session start before its recall-log row is written`
- [ ] **5. The block a client may keep.** `crates/memory-engine-mcp/src/{context,adapters/claude_code}.rs`, `tests/session_start.rs`, ADR-0020 §3, `docs/reference/mcp-server.md`.
  Server half of PR 2, here so that production needs one server release.
  - Red: `a_client_that_asks_gets_a_block_to_keep`, `an_answer_without_the_header_is_unchanged` (byte for byte).
    `cargo test -p memory-engine-mcp --all-features --test session_start a_client_that_asks`.
  - On `ME-Keep-Block: 1` a second line follows the JSON object. Memories served: `,"hookSpecificOutput":{...}}`, the rest of a hook output, its status line replaced by `memory: the
    server gave no usable answer to this start. These memories were recalled at <UTC time>; some may have been corrected or forgotten since.` A timed-out read: `last`. A finished read with nothing to
    offer: `none`. A repeated read: no second line. `docs/reference/mcp-server.md` holds these bytes as the contract between the two releases.
  - Commit: `feat(mcp): give a client that asks the block to show when the server cannot answer`
- [ ] **6. Keep-warm.** New `crates/memory-engine-mcp/src/context/warm.rs`, `context.rs`, `http.rs`, `docs/reference/{mcp-server,api}.md`; `recent_homes(n)` through `me-storage`, `me-backend-sqlite` and the facade.
  - Red: `a_warm_cycle_reads_the_newest_homes_and_calls_no_embedder` (no embedder request, no log row, at most 8 Homes, newest first).
    `cargo test -p memory-engine-mcp --all-features --lib warm`.
  - `recent_homes` groups the Home index by scope, so it needs no list of past starts and works right after a restart, when everything is cold. For each Home in turn: the seed, the general search as full text with the seed's real words, then as a vector search with a
    constant vector. First cycle at start, then every 5 minutes, delayed when missed. One read connection at a time, so three stay free for starts.
  - Spawned on the `JoinSet` of `http::serve`, with no fence (it writes nothing): a stop aborts it. One `info` line a cycle: Homes, milliseconds.
  - Commit: `feat(mcp): keep the recent Homes' retrieval warm`

## Implementation sequence: PR 2, plugin (`Refs #1228`, after the server release is live)

Files: `plugins/memory-engine/libexec/me-hook`, `hooks/hooks.json`, `tests/run.sh`, `README.md`. Red and green: `sh plugins/memory-engine/tests/run.sh` under dash and macOS `/bin/sh`.

- [ ] **7. Keep the last good block, drop it when asked, show it when needed.** One commit, so that no version shows a block it cannot remove.
  - Stored: `t_kept_block_stored`, `t_kept_block_old_server` (one line: today's output, nothing stored). One 0600 file per project root under `~/.local/state/memory-engine/blocks/`, named by
    `git hash-object --stdin` of the root, written by rename: the start's epoch and UTC time, the server URL and project fact lines without the branch, then line 2 as sent. Without git nothing is stored. At use the fact lines must match, so
    another project at the same path never sees it. The branch is left out because a Home spans branches. No project directory: nothing stored.
  - Removed: `t_kept_block_none_clears`, `t_kept_block_forget`, `t_kept_block_forget_race`, `t_kept_block_rejected_token`, `t_kept_block_pruned`, `t_registration`. By `none`; by a 401 or 403 (all projects); by age over 24 hours, in
    `prune`, which every flush runs; by `me-hook forgot`, registered on `PostToolUse` and `PostToolUseFailure` for this plugin's `forget` tool (all projects). `forgot` also records its epoch: a block whose start is not later is
    neither stored nor shown, which covers a start in flight.
  - Shown: `t_kept_block_shown` (no answer, 503, a 200 of another type, `last`; quotes, backslashes, `%` and non-ASCII unchanged; each output one valid JSON object), `t_kept_block_never_shown` (24 h and 1 s old whether or not `prune` ran, a date in the future,
    another root, remote or server, no token, 401). The output is `{"systemMessage":"memory: <state>, showing memories of <UTC time>[; outbox ...]"`, then the stored text spliced after it, unparsed.
  - Commit: `feat(plugin): show the project's last good block when the server gives none`
- [ ] **8. Release 0.5.0.** `ME_VERSION`, `.claude-plugin/plugin.json`, README (state directory, server first), ADR-0020 §10 and §12. No behaviour beyond `t_version`.
  - Commit: `chore(plugin): release 0.5.0`

## Left out on purpose

- Making `idx_facts_expired` partial: it would also stop the store-wide scans elsewhere, but it changes every query plan at once.
- A read connection reserved for starts: under rc.13 the pool's wait never passed 507 ms in 1,052 starts, and `a_burst_on_a_saturated_read_pool_answers_every_start` already covers sixteen starts on one connection. Keep-warm adds one reader: `ended_ms.held` and `queue` are compared before and after the deploy.
- Rotating the read connections, and barring the server's memory from swap (`MemorySwapMax=0` on its unit, an infra change): both only help if swap is the second cause. `ended_ms` and the warm cycle's time after the deploy decide it.
- Stopping a warm cycle when a start arrives: it would leave the pages cold.
- Changing `resume` and `load_context` to the new order: nobody asked for it.

## Documentation

Each document is named in the item that changes it and lands with it. `docs/reference/mcp-server.md` gets an example of the request header and both lines; the plugin README one of the status line with a stored block.

## Testing

Unit and integration tests are named in each item; the plugin has its shell suite. End to end: `real-claude.sh` for PR 2, whose `forget` call also proves the matcher. Not automated: page eviction and swap,
which need the real host; they are measured below.

## Verification

- PR 1: the whole AGENTS.md matrix, unpiped, one build at a time under the lane's lock; the fuzz build included (the facade loses `record_injection_or`). PR 2: `claude plugin validate --strict` twice, `run.sh` in both shells, `latency.py`, `real-claude.sh`.
- The synthetic measurement behind the Evidence section, kept outside the repository, is run again on the final SQL.
- Before the deploy: the restore drill with the new image, for the migration's time and for rc.13, server and CLI, opening the downgraded store. Above 15 minutes, half the unit's limit: stop and report. The downgrade runs with the image's own `sqlite3`
  while the server is stopped; its steps go into the infra runbook with the deploy, beside the CLI rule already there (the CLI comes from the image that serves).
- After it, starts counted from the event log, so that a lost row counts against the target, split by `mode` and by the time since the previous start:
  ```sql
  SELECT count(*) AS starts, sum(i.event_id IS NULL) AS no_row,
         avg(i.event_id IS NOT NULL AND json_extract(i.settings, '$.mode') <> 'timed out') AS served,
         avg(i.event_id IS NOT NULL AND json_extract(i.settings, '$.mode') <> 'timed out'
             AND json_extract(i.settings, '$.degraded') IS NOT 'context lexical fallback') AS in_full
  FROM lifecycle_receipts r JOIN events e ON e.id = r.event_row
  LEFT JOIN recall_injections i ON i.machine = r.machine AND i.event_id = r.event_id
  WHERE e.source = 'lifecycle' AND json_extract(e.payload, '$.kind') = 'session_start' AND r.received_at >= :deploy;
  ```
  Two numbers, over a span with an idle night, a backup and a burst: at least 95% served, and the share served in full, `in_full`: the cause `context lexical fallback` marks both fallbacks. If most starts after a quiet hour are `seed only`, keep-warm does not work: #1228 stays open.
