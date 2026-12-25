# Implementation audit (pre-review)

Plan SHA-256: 532828d9128cbf2e27909c30e50305ed8fbc6ddc9f8e21d18c5708fb30299e54
Implementation head: e02e491701984b4a4dbefec228743507004e10fd

| Item | Status | Commits | Note |
| --- | --- | --- | --- |
| 1. Fixtures, red on main | Implemented | 475b135 | 8 of 8 failed before any change |
| 2. The class | Implemented | 98985d3 | |
| 3. What may be retired | Implemented | feea7b6 | The memory-file kind was already pinned by `a_native_auto_memory_file_imports_correctly`; the two plugin stores are pinned end to end in `plugin_stores.rs`, on what is stored, rather than in the adapters' unit tests |
| 4. The apply guard | Implemented | f29b852, e02e491 | Two battery tests instead of one |
| 5. The unit run | Implemented | 4093e84 | The class is passed by value: it is two integers |
| 6. Pass 1 as a finder | Implemented | 613b163 | |
| 7. The CLI refuses the service's store | Implemented | 12b501b | |
| 8. Documentation | Implemented | 3f220de | |

Modified 0, Dropped 0, Incomplete 0, Added 0. Divergence 0%.
One boy-scout fix has its own commit: bcbd334, a doc comment that said "root scope" of a read over every scope.
