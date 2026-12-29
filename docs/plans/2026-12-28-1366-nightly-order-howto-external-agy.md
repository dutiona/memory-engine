Reviewer: agy (gemini-4-hydrogen-medium) via agy-review-round.py, one clean-slate reading

~~~~~~~~
Michaël, here is the review of `.review/plan-slice2-order-howto.md`:

[Antigravity Review] [BLOCKER] Item 2 (`crates/memory-engine-mcp/src/nightly.rs:101-155`, `crates/me-backend-sqlite/src/store/nightly.rs`): `memory-engine-mcp` depends only on `memory-engine` (`crates/memory-engine-mcp/Cargo.toml:29`), not `me-backend-sqlite` or `me-storage`, so `run_once` has no `rusqlite::Connection` and cannot call `store::nightly::order(conn, homes)` directly. Smallest fix: add an async `order_nightly_homes` (or similar) method to `me_storage::Lifecycle` (`crates/me-storage/src/lifecycle.rs`), implement it in `crates/me-backend-sqlite/src/sqlite/lifecycle.rs` by delegating to `store::nightly::order`, expose it on `MemoryEngine` in `crates/memory-engine/src/engine/nightly.rs`, and call it via `self.read(...)` in `run_once`.

[Antigravity Review] [HIGH] Item 2 (`crates/me-backend-sqlite/src/store/nightly.rs`, `crates/me-backend-sqlite/src/store/schema/ddl.rs:212-227`): Key (b) ("the oldest `received_at` among the Home's waiting segments, oldest first") has two gaps: (1) `lifecycle_segments` has no `home` or `scope_id` column and `order(conn, homes)` takes only `homes`, forcing SQLite to recompute the segment-to-Home mapping (and leaving undefined whether segments held by `embed_queue` count as "waiting segments"), whereas `run_once` (`crates/memory-engine-mcp/src/nightly.rs:117-135`) already has the filtered `segments: Vec<SegmentWork>`; (2) a Home from `nightly_backlog()` (`crates/me-backend-sqlite/src/store/nightly.rs:120-134`) can have zero waiting segments, making `MIN(received_at)` `NULL`, which sorts first in SQLite `ASC` unless explicitly placed last. Smallest fix: either pass the non-waiting segments (or per-Home oldest `received_at`) from `run_once`, or specify the SQL segment-to-Home join, `embed_queue` exclusion, and `NULLS LAST` for Homes with no waiting segments.

[Antigravity Review] [MEDIUM] Item 2 (`crates/me-backend-sqlite/src/store/nightly.rs`): Key (c) ("whether the Home holds an active memory with a how-to tag") does not state the sort direction (tagged Homes first) or whether already-dream-cycled active how-to memories still boost the Home. Smallest fix: state explicitly that Homes holding an active (`t_expired IS NULL`) how-to memory sort first, and whether `dream_cycle`-marked ones still count.

[Antigravity Review] [MEDIUM] Item 1 (`crates/me-cognitive/src/default_impl.rs:95-120,146-184`, `crates/memory-engine/src/engine/nightly.rs:148-154`): Two details are left for the implementer to guess: (1) `PromotionProvenance` (`crates/me-types/src/types/provenance.rs:20-28`) has no kind field and `cluster_provenance` yields `confidence = 0.0` when `source_count == 1`, so the plan should state what `confidence`/`method_version` a how-to promotion sets and how `crates/memory-engine/src/engine/nightly.rs:148-154` distinguishes it from a cluster `Promote` (e.g., `provenance.source_count == 1`); (2) "skipped by the cluster rule" does not say whether the tagged fact is excluded from `bucket`/`points` before DBSCAN (which can drop a 3-fact cluster below `MIN_PTS = 3`) or only skipped if chosen as `medoid`. Smallest fix: name `source_count == 1` (and the `confidence`/`method_version` values) as the discriminant in `nightly.rs`, and state whether how-to facts are filtered out before DBSCAN or only skipped at emit time.

REVIEW COMPLETE
~~~~~~~~

## Resolution

Reviewer: agy (`gemini-4-hydrogen-medium`), one clean-slate reading, 2026-12-28.

1. **Blocker, the server crate has no connection to call the store with.** Accepted: the order's inputs come through `Lifecycle::nightly_signals` and the engine, and `run_once` sorts.
2. **High, the age key had no rule: segments carry no Home, "waiting" was the wrong word, a Home with no segment sorted first.** Accepted: the key is the smallest ID among the run's own segments of the Home, which `run_once` already holds; a Home here only for its backlog sorts last on that key.
3. **Medium, the how-to key had no direction and did not say whether a memory already read counts.** Accepted: true first, and only an active memory with no `dream_cycle` mark counts.
4. **Medium, the promotion's provenance and the cluster rule were left to guess.** Accepted: the provenance is spelled out, `method_version` tells the two promotions apart, the fact stays in the clustering and is proposed once.

Second reviewer: Codex (`gpt-6.1-terra`, medium), one clean-slate reading of the text above the first Resolution, 2026-12-28.

5. **High, a segment's ID is no age.** Accepted: the ID is given at insertion, so the sort uses the segment's start key, carried by `SegmentWork`, with two segments inserted in the reverse of their start order.
6. **High, a failed Home under the new order has no test.** Accepted: the marking test fails each Home in turn.
7. **Medium, the test command could pass without the new test.** Accepted: the test lives in `store/nightly.rs` and the command filters on that module.
8. **Medium, how a served item names its memory.** Accepted: the key `fact`, integers only, `candidates` never read, with the three cases tested.
9. **Medium, the shared list has no importer test.** Accepted: the importer's tests name all three tags, and their command is in item 1.
10. **Low, four sort tests duplicate coverage.** Accepted: one table-driven test.
