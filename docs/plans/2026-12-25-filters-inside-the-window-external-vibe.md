Reviewer: Vibe mistral-5-0-flash via vibe-round.sh (resumed session, round 3)

~~~~
Altitude report SHA-256: 7a9e71b66944aecb6eb6fd0df3d55ed1d6e71abcfe4bcd4dc2d3dd19f8d0efec

## Round-2 findings: disposition

- **[MEDIUM] decision 3 vs the quoted constraint — resolved.** The plan now quotes the issue sentence and states its reading explicitly: no refused fact is returned (verified: `fetch_candidate_embeddings` applies the whole rendered clause, ann.rs), and a limit is never left short while an eligible fact exists (verified: when the widening underfills, ann.rs falls back to `vector_search_filtered` under the same filter, which returns min(limit, #eligible)). The residual approximation — *which* eligible facts are found first — is now disclosed in the decision text itself ("It stays approximate in which eligible facts it finds first"). That is the disclosure I asked for; I have no new argument against the stated reading, and no deployed build has `ann`.
- **[LOW] row test re-reads metadata — resolved, and the new claim checks out.** "Cannot fail where the subquery did not: `json_valid` is a constraint of the table" — verified against ddl.rs (`metadata TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(metadata))`). The walk only runs on `by_home` filters, which say `INDEXED BY idx_facts_home`; in every state where that index exists, metadata writes maintained its `json_extract` expression column, so the row's JSON is valid. The claim holds for all reachable states.
- **[LOW] `home` copy must clear row-only fields — resolved** (comment specified in item 2).
- **[LOW] id-set comparison in the HNSW shape test — not taken, with a code-verified reason.** I checked the claim: `homes()` ties most scores (two texts, two vectors), `HnswStrategy::search`'s final sort (ann.rs) is `partial_cmp` on score only — no id tiebreak, stable over neighbor order — while `vector_search_filtered` (vector.rs) explicitly breaks ties by `fact_id` asc ("Ties go to the older fact"). So at a tie boundary the two paths can legitimately return different sets; count parity + `get_facts` admission is the correct assertion strength. The refusal is justified.
- **[LOW] stale `BruteForce` comments — resolved.** Verified both named sites do name it: me-query/src/hybrid.rs's test-module comment ("the deleted twin's explicit `&BruteForce`") and the facade's search/mod.rs ("`HnswStrategy` vs `BruteForce`"); strategy.rs's own contrary doc goes away with the type.

## New problems introduced by the delta

None. The delta is text-only; I verified each new factual claim against the code (constraint reading vs ann.rs fallback; `json_valid` CHECK vs ddl.rs; tie-order claim vs ann.rs/vector.rs sorts; comment sites). One forward note, pre-existing and out of this plan's scope: the tie-order divergence the delta now documents (HNSW breaks score ties by neighbor order, the exact scan by id) means an `ann` build can return a different tied fact than brute force at a limit boundary — today already true for unfiltered searches. Worth a line in the #1240 ranking ticket rather than a change here.

Nothing above LOW remains.

LGTM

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
