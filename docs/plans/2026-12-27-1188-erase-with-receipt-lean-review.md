Reviewer: agy (gemini-4-hydrogen-medium) via agy-review-round.py run; the local review-tree prefix of its links is removed, the raw output is kept off the repository

~~~~
Michaël — I validated [.review/plan.md](.review/plan.md) read-only against the codebase across all seven checks:

- **(a)** `prepare_memory` ([backfill.rs](crates/memory-engine/src/engine/backfill.rs#L866-L876)) sets `session_id: None` for both `memory-file` and `claude-mem` memory imports, whereas all `CaptureWrite` paths (`transcript`, `claude-memory`, live capture) require a non-empty `session_id`. `step_segments` ([lifecycle.rs](crates/me-backend-sqlite/src/store/lifecycle.rs#L840-L873)) increments `counts` and `main_turns` on `Step::Join`, so re-uploading a transcript fact's event while its segment is open would indeed double-count it.
- **(b)** In [ddl.rs](crates/me-backend-sqlite/src/store/schema/ddl.rs#L179-L190), `lifecycle_receipts.event_row` references `events(id)` without `ON DELETE`, and the plan deletes `lifecycle_receipts` before `events` while keeping any event still named by a surviving fact. No other table or job (`recall_injections`, `recall_uptake`, `nightly_units`, `fact_tombstones`) holds a live reference to an imported memory's event or receipt.
- **(c)** `tombstones::blocks` is checked up front, `memory_event` neither steps segments nor checks `yields` overlap, and `preview_digest` recomputes cleanly once the receipt is gone (an active twin in the same Home would be reinforced by `queue_or_reinforce`).
- **(d)** Missing IDs are skipped during `select`, so retrying the exact command printed after a failed `VACUUM` still purges and exits 1 with `fact <id> not found; purged`.
- **(e)** `EraseTarget` ([retraction.rs](crates/me-types/src/types/retraction.rs#L56-L63)) is matched exhaustively only in [erase.rs](crates/me-backend-sqlite/src/store/erase.rs) and is serialized into the maintenance record as JSON without being deserialized back.
- **(f) & (g)** The named red-first tests fail for the expected reasons before the change, all failure modes and edge cases are covered, Documentation/Testing/Verification sections are present, and nothing in the plan is extraneous.

[Antigravity Review] LGTM
REVIEW COMPLETE
~~~~
