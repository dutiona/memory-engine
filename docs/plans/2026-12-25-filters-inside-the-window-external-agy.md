Reviewer: agy gemini-4-hydrogen-medium via agy-review-round.py (resumed conversation, round 3)

~~~~
### Altitude & Duplication
The delta is 4 small, text-only clarifications (179 lines total); altitude and duplication remain clean.

Altitude report SHA-256: 7a9e71b66944aecb6eb6fd0df3d55ed1d6e71abcfe4bcd4dc2d3dd19f8d0efec

### Round 2 & Delta Assessment
- Round 2 had no findings from me (`LGTM`).
- The kept decision on `hnsw_answers_every_filter_shape_in_full` (checking count parity and `get_facts` admission rather than exact id-set equality) is justified: `vector_search_filtered` (`crates/me-backend-sqlite/src/search/vector.rs`) breaks ties by `fact_id`, whereas `HnswStrategy::search` (`crates/me-backend-sqlite/src/search/ann.rs`) sorts by score alone over HNSW neighbor order.
- The remaining clarifications in Decision 3, Item 2 (`home` comment + `json_valid`), and Item 3 (removing stale `BruteForce` comments) introduce no new issues.

[Antigravity Review] LGTM

REVIEW COMPLETE
~~~~

## Resolution

#### Round 1

agy:
- MEDIUM, item 4, three stronger facts would not be red on main: refuted by a run. On main f363075 the pinned and the minimum-importance query, each behind
  three facts at limit 1, answer 0 results. The nine candidates do hold the fourth fact, but `assemble_results` cuts to the effective limit, 3, before
  `post_filter`. The plan now says so.

Vibe:
- HIGH, item 2, the test against the split: the test calls `fts_search_filtered` with two hand-written fragments and `by_home: false`, so neither the split nor the
  dropped index is involved. The plan now says so. Metadata stays where it is today, in the Home subquery, so its reads and its errors do not change; stated.
- MEDIUM, item 3, the exact fallback under the filter is not exercised: added (limit 2 in the same test), and a second test over every filter shape.
- MEDIUM, Outcome, "only a concurrent write": now "a concurrent write or the clock".
- LOW, `by_home` for a period also changes the listing's plan: stated.
- LOW, limit 0 and the error route of the row test: stated, and both are in the test.
- LOW, census: no action, a missed caller does not compile.

Simplicity review (Claude Sonnet, advisory; the local model gateway was down):
- Drop the split's second half, use the whole filter as the row test: taken. `split_by_home` is gone.
- Drop HNSW's list of refused dimensions once its SQL takes the whole filter: taken. Only `IncludeExpired` is refused. This changes decision 3.
- Drop `BruteForce`: taken, in its own commit.
- `list_by_importance_filter` keeps a second floor: taken, it goes. The test's floor loop goes. The dead copies onto `search_query` go. The grep gate goes.
- Drop item 3 altogether: not taken. After item 4 every search names a valid time, and an `ann` build would maintain an index that no search reads.

#### Round 2

agy: LGTM.

Vibe:
- MEDIUM, decision 3 against the quoted constraint: decision 3 now quotes the sentence and states the reading: no refused fact is returned, and a limit is never left
  short while an eligible fact exists. It also says that a metadata or pinned search, exact today, becomes approximate in an `ann` build.
- LOW, the row test reads metadata again: one sentence, `json_valid` is a constraint of the table.
- LOW, the `home` copy must clear row-only fields: a comment on it, stated in item 2.
- LOW, compare id sets in the HNSW shape test: not taken. Most scores of the `homes()` fixture tie and `HnswStrategy::search` does not order ties by id, so
  the two sets can differ at the limit with both right. Stated in the plan.
- LOW, stale comments naming `BruteForce`: they go in the same commit.

#### Round 3

agy: LGTM. Vibe: LGTM, no new finding. Its note that HNSW does not order ties by id, true today for every search of an `ann` build, belongs to the ranking
work (#1240) and changes nothing here.
