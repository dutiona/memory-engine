# Implementation audit, pre-review

Plan SHA-256: 9d31c721120abed5f7f3bf39f301ab3fc440a2a665b77c56837f15bba6160ca7
Head audited: e6260f6

| Item | Class | Evidence |
| --- | --- | --- |
| 1. The rule | Implemented | 35a2485. Red first: the exact match was not among the ten. The two guard tests each failed on their mutant (no position test; "not in the vector list" for "no vector") |
| 2. The gate | Implemented | 35a2485, one commit with item 1. Red: P@5 0.2231, MRR 0.5898, nDCG 0.6211. Green: 0.2615, 1.0000, 0.9721. The plain gate prints the same means before and after |
| 3. The documents | Implemented | 6c60599 |
| 4. Stale comment | Implemented | 4010e28 |
| 5. Query examples | Implemented | e6260f6. It also corrects one comment that described `Inherited` as an exact scope |

Modified 0, dropped 0, added 0 of 5: divergence 0%. The wider use of the old synchronous API in the README and four guides is filed as #1299, not folded.
