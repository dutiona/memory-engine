# Implementation audit (pre-review)

- Approved plan SHA-256: 581e3d95e8cbd1ff6653050a4cf8c7cb22bb302cbfd87bf2abd16353070f72d8
- Implementation head: cf5779c (the merge of main before this file)

| Item | Status | Commit | Note |
| --- | --- | --- | --- |
| 1. `FactFilter` carries the minimum importance | Implemented | 55d40cd | `should_use_hnsw` refused the new field until item 3 let HNSW apply it |
| 2. A Home's full-text search tests what its index lacks on the facts it ranks | Implemented | 3c864dd | |
| 3. HNSW applies the filter it is given | Implemented | aaf3cb3, 48d72f9 | `vector_search`, the active-only wrapper, is now built for tests alone: both live paths take a filter |
| 4. Both channels run under the query's whole filter | Implemented | 4a7ef4c | |
| 5. The docs say what the channels do | Implemented | 7af6e7e | One more page: `docs/advanced/extensibility.md` shows the trait whose signature item 3 changes, and its parity test caught it |

Implemented 5, Modified 0, Dropped 0, Incomplete 0, Added 0: divergence 0%.
Every named test was seen failing for the reason the plan gives, then passing. The plan's count on production is settled: 0 active facts are not valid now, in every Home
(read by the orchestrator at 23:17Z).
