# perf(storage): a stop reads the whole facts table to count the facts without a vector (#1323)

## Outcome

In a build without the `ann` feature, which is what the server and the CLI ship, a clean stop and an open that finds a
snapshot file no longer read the `facts` table to count the facts without a vector. Their snapshot does not need that
number. A build with `ann` keeps today's exact count. The schema, the snapshot format and every answer stay as they are.

**Why the number is not needed.** The count is the last value of the fingerprint. It tells whether a vector was filled in
since the snapshot was written. That matters for one part of the snapshot, the HNSW index, because it holds vectors. The
graph and the scope tree, the other two parts, hold none. `write_engine_snapshot` writes the index only under
`#[cfg(feature = "ann")]`; no `Cargo.toml` of the workspace turns `ann` on by default, and `Containerfile` builds
`memory-engine-mcp` and `memory-engine-cli` with default features.

**Measured** with SQLite 3.53.1 on a synthetic store of 100,001 facts (1,500 characters and a 4 KB vector each, 615 MB,
everything in memory, so the best case): the count takes 82 ms (`SCAN facts`). Without it, nothing is read.

## Constraints

- In a build without `ann`, the query plan of the fingerprint does not scan `facts`, checked by a test.
- A snapshot that no longer matches the store is never accepted because of this change, also when a store was repaired by
  hand, is old, or was restored; checked by a test.
- The schema (22) and the snapshot format (`FORMAT_VERSION` 2) do not change.

## Rejected

| Design | Why not |
|---|---|
| A partial index on the facts without a vector (first proposal of the issue) | As fast, but it needs a schema step, a way back and a write on every store. |
| Counting the rows of `embed_queue` | Needs no schema step, but it relies on the queue and the vectors agreeing. A vector written by hand for a fact with no row would go unnoticed with `ann`, where today it is noticed. |

## When is a snapshot refused?

`vectorless_fact_count` stays in the header. A build without `ann` writes and expects 0.

| Snapshot written by | Opened by | Facts without a vector when it was written, and now | Result |
|---|---|---|---|
| this version, without `ann` | the same | any | Read, if the other six values match. It holds no vector, so none can be outdated. |
| the previous version, without `ann` | this version, without `ann` | 0 when written | Read. |
| the previous version, without `ann` | this version, without `ann` | more than 0 when written | Refused, rebuilt once. |
| this version, without `ann` | the previous version, or a build with `ann` | 0 now | Read. It holds no index, so an `ann` build makes one from the store. |
| this version, without `ann` | the previous version, or a build with `ann` | more than 0 now | Refused, rebuilt once. |
| any build with `ann` | a build with `ann` | any | As today: the exact count of `facts` decides. |
| any build with `ann` | this version, without `ann` | 0 when written | Read. Its index is ignored. |
| any build with `ann` | this version, without `ann` | more than 0 when written | Refused, rebuilt once. |

**A missing number is never taken for "no fact waits".** What decides about the index is the payload, not the number:
`hnsw` is `Some` only when an `ann` build wrote an index, and `with_open_config` builds the index from the store when it is
`None`. So a snapshot written without `ann` while facts waited, whose facts have their vectors by now, is accepted by an
`ann` build with 0 on both sides, and its index is still made from the store, with those vectors in it. The other way
round, a build without `ann` never reads the index. Item 1 has one test for each way.

So a store repaired by hand, a store from before the queue, and a dump restored from an older version need no special
case: with `ann` the count still reads the facts themselves, and without `ann` nothing in the snapshot depends on it.
Nothing relies on the queue, so no rule between the queue and the vectors has to be held by a new test.

## Implementation sequence

- [ ] **1. Count the facts without a vector only where the snapshot holds vectors.**
  `crates/me-backend-sqlite/src/snapshot.rs`: the SQL of `read_fingerprint` moves to `pub fn fingerprint_sql() -> String`
  (`#[doc(hidden)]`), which the function itself uses. Its last column is
  `(SELECT COUNT(*) FROM facts WHERE length(embedding) = 0)` under `ann` and `0` without. The doc of
  `DbFingerprint::vectorless_fact_count` (`crates/me-types/src/types/snapshot.rs`) says so.
  - Red first, `#[cfg(not(feature = "ann"))]`, in `crates/memory-engine/src/engine/tests.rs` (`snapshot_integration`),
    because `cargo test -p memory-engine` is the matrix line that runs tests without `ann`:
    `the_fingerprint_never_scans_the_facts` runs `EXPLAIN QUERY PLAN` on `fingerprint_sql()` against a real store and
    refuses a `SCAN` of `facts` that uses no covering index.
  - `filling_a_fact_without_a_vector_changes_the_fingerprint` in `snapshot.rs` fills by hand, by `UPDATE`. It gets
    `#[cfg(feature = "ann")]`, and a third fact with no `embed_queue` row: the row is deleted first, then the fingerprint
    is read, then the vector is written, and the two fingerprints must differ. It passes today and must still pass; a count
    through the queue would give 0 both times and fail.
  - `an_ann_build_makes_the_index_a_snapshot_lacks` (`ann`, `snapshot_integration`): the snapshot is the one a build
    without `ann` writes, `vectorless_fact_count: 0` and `hnsw: None`, taken while a fact waits. The fact then gets its vector
    through the drain. `try_load_snapshot` must return `Some` with `hnsw: None`, so the file is accepted, not refused. A
    `SqliteBackend` is then opened on the store with `with_open_config(Some(SearchConfig { ann_threshold: 0 }),
    HnswOpenSource::Snapshot(None))`. Two checks, since neither is enough alone: `hnsw_snapshot()` is `Some`, so an index is
    active (it lists the store's vectors, not the index's), and a vector query finds the fact, so the index is not empty (an
    empty one answers nothing, with no fallback).
  - `a_build_without_ann_ignores_the_number_and_the_index` (without `ann`, same module), red first on both halves: the store
    holds one waiting fact. A snapshot with the number 0 and an `hnsw` payload is accepted by `try_load_snapshot`; the count
    of today, 1, would refuse it. The same snapshot with the number 1 is refused; today it would be accepted.
  - Commit: `perf(storage): count the facts without a vector only for an ann snapshot`.
- [ ] **2. A promotion removes the snapshot file.** Found while checking what else could leave an outdated snapshot
  accepted; it exists today and only with `ann`. A same-dimension reconstruction replaces every vector and changes no value
  of the fingerprint. If the process dies before its next clean stop, the next open takes the index of the old model from the
  snapshot, although the documentation of `reconstruct` promises a rebuild.
  - `store::fact_vectors::promote_space` opens and commits its own transaction, so it gains a parameter
    `sidecar: Option<&Path>` and removes that file just before its commit. The removal, which accepts a file that does not
    exist, moves out of `erase` (`crates/me-backend-sqlite/src/sqlite/retraction.rs`) to `snapshot::remove(path)`, and both
    use it. `SqliteBackend::promote_space` (`sqlite/schema.rs`) passes the path of its pool; the unit tests pass `None`.
    The file is removed in every build: a reconstruction by a build without `ann` would otherwise leave behind the old
    index that an `ann` build wrote. The cost is one rebuild of the graph after a reconstruction, which is rare.
  - Red first, `ann` only, in `crates/memory-engine/src/engine/reconstruct.rs`:
    `a_reconstruction_cut_short_leaves_no_old_index`: a store of several facts with distinct vectors writes its snapshot,
    is reconstructed with an embedder that gives other vectors, and is dropped without a stop. The test asserts that the
    file exists before the reconstruction and is gone after it.
  - Red first, in `sqlite/schema.rs`: `a_promotion_that_cannot_remove_the_snapshot_changes_nothing`: with a directory at the
    snapshot's path the removal fails, `promote_space` returns the error, and the old space is still the active one with its
    vectors. It fails if the removal comes after the commit.
  - Commit: `fix(reconstruct): remove the snapshot of the replaced vectors`.

## Other reads of the same kind

| Read | Decision |
|---|---|
| `FactStore::any_without_vector`, once per consolidation | Left: its answer holds back the deduplication watermark, so it must be exact, and the pass reads every active vector next. |
| `count_active_with_vector`, `list_active_with_vector`, per consolidation | Left: the same pass needs every active vector. |
| `count_unbackfilled` and the list of facts left without a vector, in `promote_space` | Left: a promotion rewrites every vector. |
| `existing_fact_ids`, at an open with a snapshot | Left: it needs every id to check the graph. |
| `to_snapshot` and the count, at a stop with `ann` | Left: the stop writes every vector into the snapshot anyway. |

## Documentation

- `docs/design/schema-evolution-policy.md`, where it says that the fingerprint counts the facts without a vector: only in a
  build with `ann`.
- The doc comments of `vectorless_fact_count`, `read_fingerprint` and `promote_space`, and of the two new public items of the
  backend crate: `fingerprint_sql` says why its last column is `0` without `ann`, and `snapshot::remove` has its `# Errors`.
  No public API of the facade changes, so no sample changes.
- The PR says that the scan is gone from builds without `ann` only, and names the defect of item 2.

## Testing

- Item 1 is tested in both builds: without `ann` through the facade, with `ann` in the backend crate and the facade. Item 2 is tested with
  `ann` at engine level and in the backend for the order of removal and commit.
- A snapshot of the previous version has the same format. That a differing number refuses it is checked by
  `a_build_without_ann_ignores_the_number_and_the_index`.
- No benchmark is added: the query plan guards the cause, and a time would vary with the machine.

## Verification

- The matrix of `AGENTS.md`, unfiltered, on the final head. The two fuzz lines run, because `fuzz/` uses `snapshot`. The
  image build runs only if the diff touches what it covers; the PR names what was skipped and why.

## Resolution

Six rounds by agy (gemini-4-hydrogen-medium) and OpenCode (deepseek-v4.1-flash). Round 1 read a design that counted through
`embed_queue`; its findings are why this design replaced it.

1. **Blocker, a count through the queue misses a vector written by hand for a fact with no row.** Accepted: the queue is no
   longer used, and the case is a test under `ann` (item 1).
2. **High, the removal of the snapshot named a place without a transaction.** Accepted: `fact_vectors::promote_space` gets the
   path and removes the file before its own commit, and a test proves the order (item 2).
3. **Medium, the plan test could miss `any_without_vector`.** Moot: that read is left as it is, with the reason.
4. **Medium, the existing fingerprint test already fills by hand.** Accepted: the plan says so and extends it.
5. **Medium, the constraints conflicted.** Accepted: the new design meets both without a schema step.
6. **Low, a wrong function name and an incomplete table of write paths.** Moot: the table is gone, since nothing relies on it.
7. **Low, the answer of `any_without_vector` would change.** Moot: it does not change.
8. **Medium (round 2), the third fact did not say when the fingerprint is read.** Accepted: after the row is deleted and
   before the vector is written.
9. **Low (round 2), the reconstruction test could pass with no snapshot written.** Accepted: it asserts the file first.
10. **Low (round 2), the removal also happens without `ann`.** Kept on purpose, with the reason in item 2.
11. **Low (round 2), a snapshot written with `ann` and opened without was missing.** Accepted: two rows and two tests.
12. **Low (round 2), the new public items were missing from the documentation.** Accepted.
13. **Medium (round 3), the `ann` test could pass on an empty index or a refused snapshot.** Accepted: it checks that the file
    is accepted, and looks into the index with `ann_threshold: 0`.
14. **Low (round 3), the test without `ann` passed on today's code.** Accepted: a waiting fact makes both halves red first.
15. **Low (round 3), two sentences of the testing section no longer matched.** Accepted.
16. **Low (round 4), a query does not prove that the index exists.** Accepted, with the correction of
    round 5: `hnsw_snapshot()` shows that an index is active, the query that it is not empty. The test makes both checks.
17. **From the orchestrator: a missing number must never be taken for "no fact waits".** Accepted: the paragraph below the
    table, and one test each way.
