Reviewer: agy (gemini-4-hydrogen-medium) via agy-review-round.py, round 5

~~~~~~~~
Michaël, here is the Round 5 review of Decisions 9, 11, and 12 in `.review/plan.md`.

### Round 4 findings

- **Decision 11 (`BLOCKER` — fresh store with no `embedding_spaces` row causing infinite `Rejected` retry loop and invisible prompt vectors):** Settled. Decision 11 now decouples `prompts` from `embedding_spaces` and uses the provider's `EmbeddingFingerprint` digest directly, which both `drain::run` (`crates/memory-engine-mcp/src/drain.rs:58`) and `recall` (`crates/memory-engine-mcp/src/tools/recall.rs:281`) already hold. Refused prompts stamped with that digest are skipped on the same identity even on an unstamped store, and re-tried only when the provider identity changes.
- **Decision 9 (`HIGH` — `unforget` on a prompt unable to distinguish prompt-forget tombstones from erased-memory or `erase --prompt` tombstones):** Settled. Adding `prompt_event_id` (`REFERENCES prompts(event_id) ON DELETE SET NULL`, unique where set) to `fact_tombstones` gives `unforget(-event_id)` an exact lookup key; existing `fact_tombstones` readers and writers (`crates/me-backend-sqlite/src/store/tombstones.rs`, `erase.rs`, `crates/memory-engine/src/inspect/restore.rs`) use explicit column lists and `#[serde(default)]` keeps JSON snapshot compatibility intact.

[Antigravity Review] LGTM

REVIEW COMPLETE
~~~~~~~~

## Resolution

Reviewers: agy (`gemini-4-hydrogen-medium`) and Codex (`gpt-6.1-terra`, medium). Rounds 1 and 2 on the whole plan; in both Codex said that it had
not read the whole call graph. Round 3 on decisions 5, 6, 9, 11 and 12. Rounds 4 and 5, on 2026-12-28 with new sessions, on decisions 9, 11 and 12
as rewritten after round 3. agy's round 5 is LGTM. Codex's round 5 findings are answered below; one is not taken, and Codex read the fixes of the
others in a sixth, narrow pass: LGTM.

| Finding | By | Outcome |
|---|---|---|
| 1. Prompts as facts reach the ANN index, snapshot, consolidation, archive, statistics and direct reads; two filtered full-text indexes over one table cannot be rebuilt | both | Taken: a table of their own (5) |
| 1. The way back lost forgets and vectors | both | Taken: nothing is deleted (12) |
| 1. The first pass could duplicate, or bring back erased prompts; the CLI ignored the denylist | both | Taken (5, 9, slice 3) |
| 1. An open segment is not surely the calling session | both | Kept as a best effort, failure cases written (4) |
| 1. Step 0 compared unlike lists, on unlinked calls | both | Taken; its question is now rollout step 3 |
| 1. Slice for the plugin's entry point; LongMemEval run that decides nothing | agy | Both cut |
| 1. Audiences are not enforced | Codex | Not taken: none exists yet (10) |
| 2. A mark on the row cannot say which forget hid it, nor survive replay | both | Taken: tombstones, checked at read (9) |
| 2. An erased prompt can be delivered again | Codex | Taken: the event and its receipt stay, so a second delivery is a duplicate (9) |
| 2. A change of model leaves old vectors | both | Taken: each vector names the model that made it (11) |
| 2. Retry columns, trigger scope, negative numbers in the CLI, `fact_ids`, events used by a memory, quoted errors | agy | Taken (5, 6, 9, slice 1) |
| 2. `forget` through `project`; slice 1 before `forget` works on prompts | Codex | Taken: own project only; tombstones already work in slice 1 |
| 2. Prompts can wait long for vectors | Codex | Accepted on purpose (11) |
| 2. History limit undefined | Codex | Taken: all of it, no option |
| 3. A prompt's ID leads to no forget record; two forgets of one text | both | Taken: one tombstone per text, found by its hash (9) |
| 3. An erase could be undone by `unforget`; deleting the event touches other rows | Codex | Taken, by cutting: the event stays, the erase's tombstone has no record (9) |
| 3. A space's name can come to mean another model; a request in flight; old refusals | both | Taken: a digest of the identity (11) |
| 3. An older release's export lacks the table | Codex | Taken as a stated limit (12) |
| 3. A forget between the search and the answer | Codex | Taken as far as for memories: checked again when the texts are read (9) |
| 3. A cascade does not fire the delete trigger, so the text index would keep erased prompts | agy | Refused: tried on SQLite 3.55.0, events deleted, strict `integrity-check` passes. Slice 1 tests it on the bundled SQLite |
| 4. A prompt's forget tombstone has the shape of an erased forgotten memory's, so `unforget` by hash lifts the wrong block | both | Taken: the tombstone names its prompt (9) |
| 4. `erase --prompt` leaves the text in the event log | Codex | Taken as the stated contract, the one of `erase --fact` (9) |
| 4. No identity to compare with on a fresh store; a refused prompt taken again in a loop; a query and vectors of two models during a change | both | Taken: the running provider's identity at every step (11) |
| 4. Prompts' vectors can wait for ever behind memories | Codex | Accepted and stated (11) |
| 4. What an older release's export loses is not listed | Codex | Taken (12, slice 3) |
| 5. Going up again fails on the column left in place | Codex | Taken: added only where absent, with its test (12, slice 1) |
| 5. A prompt captured while its text was blocked stays absent after the memory's `unforget` | Codex | Taken: live capture always writes the row (9) |
| 5. The queue's selection lacks the identity; a file copied under WAL; the snapshot's field and the order of restore | Codex | Taken (11, 12, slice 1) |
| 5. A prompt's vector does not set the store's recorded identity | Codex | Not taken: each row names what made its vector and a search compares one identity only, so nothing can mix (11) |
