# Let `erase --fact` also drop an imported memory's receipt (#1188)

## Outcome

`memory-engine-cli erase --fact <id> --with-receipt` erases an imported memory together with the event and the receipt its upload left, so the next upload of the same file creates it again. Without the flag nothing changes: the receipt stays and the resend is all duplicates.

## Constraints

- "The default can stay as it is: keeping the receipt guards against re-importing a memory that was erased on purpose."
- The flag "also deletes the receipt (and the event, when no other fact names it), so the next upload stores it again".
- "`docs/backfill.md` should say which behaviour the operator gets."
- No schema change, no new port or facade method, no new server route: `erase` stays a maintenance command run with the server stopped.
- Same transaction, same purge, same record and same report kinds as today. `Err` still means that the store is unchanged.

## What is refused

The whole run is refused before anything is deleted, `--dry-run` included, and the error names the ids, never a text:

- **A fact with no import receipt**: a `remember`, an `add-fact`, a live capture, a derived memory. There is nothing to drop, and a flag that silently did nothing would mislead.
- **A fact that came from a session** (a final message or a compaction summary of a transcript or of a `claude-memory` conversation). Its event is also counted in its session's segment (`counts`, `main_turns`, `final_key`); dropping it and sending the file again would count that turn twice while the segment is open. An imported memory (a memory file, a `claude-mem` observation or summary) steps no segment. The two differ in the store by the event's `session_id`, which every capture has and no imported memory has.
- **A fact whose text a forget blocks.** The block outlives the erasure, so the upload would store its event and still create no memory; `unforget` comes first.
- `--with-receipt` with `--machine`, which takes every receipt of the machine already (clap, exit 2).

An id that names no fact stays what it is today: the others are erased, the run exits 1 and names it. So the command a failed purge prints still works a second time.

## Implementation sequence

- [ ] **Erase with receipts in the store.** Files: `crates/me-types/src/types/retraction.rs`, `crates/me-backend-sqlite/src/store/erase.rs`, `crates/me-storage/src/retraction.rs` and `crates/memory-engine/src/engine/retraction.rs` (rustdoc), `crates/me-test-support/src/{retraction.rs,lib.rs}`, `crates/memory-engine-mcp/tests/backfill_upload.rs`.
  - Red first: `an_erased_memory_comes_back_only_when_its_receipt_went_too` in `backfill_upload.rs` (built server on a file store). It uploads one memory file, stops the server, erases with `EraseTarget::Facts`, starts it again and sends the file: 0 stored, 1 duplicate, no fact. On a second store it erases with `EraseTarget::FactsWithReceipts`: 1 stored, 1 fact `created`, and the store holds it once. It does not compile before the variant exists; the first half alone passes on `main`, as the ticket says.
  - Change: a new variant `EraseTarget::FactsWithReceipts(Vec<i64>)`, so that no signature moves. `select` reads, for each asked fact that exists, the receipt whose `event_row` is its `source_event_id` and whose event has no `session_id`; a fact without one, or whose content `tombstones::blocks`, gives `Conflict(PolicyParameter)`. `Selection` gains `imported: Vec<i64>`, those events. `delete` removes `lifecycle_receipts WHERE event_row IN imported`, counted under `receipts`; `events` holds the imported events that no surviving fact names, and goes last, as for a machine. An event another fact names stays and stays in the record's `linked`.
  - Conformance tests: the receipt and the event go, another key's stay, and the counts are `events=1 receipts=1`; a second fact naming the event keeps the event and loses the receipt; each refused kind (no receipt, a capture's fact, a forgotten text) leaves `state` unchanged, alone and beside an accepted fact; the dry run reports what the erasure deletes and keeps it; a missing id beside a known one is skipped.
  - Green: `cargo test -p memory-engine-mcp --all-features --test backfill_upload`, `cargo test -p me-backend-sqlite --all-features`.
  - `feat(storage): erase an imported memory with its receipt`
- [ ] **The flag.** Files: `crates/memory-engine-cli/src/commands/erase.rs`, `crates/memory-engine-cli/tests/erase.rs`.
  - Red first: `erase_with_receipt_takes_the_event_and_the_receipt` (unknown argument today), on a store whose fact has an import event and receipt; `with_receipt_refuses_a_remembered_fact` (exit 1, the fact is still there, no `erased` line); `with_receipt_needs_a_fact` (`--machine laptop --with-receipt` exits 2).
  - Change: `#[arg(long, requires = "fact")] with_receipt: bool`, which maps the asked ids to the new variant, one id included. The output is unchanged: `events=1` and `receipts=1` already have their place in it.
  - Green: `cargo test -p memory-engine-cli --all-features --test erase`.
  - `feat(cli): add erase --with-receipt`
- [ ] **Say it in the documentation** (below). `docs(backfill): say what erase --fact keeps and how to import again`

## Documentation

- `docs/backfill.md` § Undo: what `erase --fact` keeps; then the way to undo and import again: stop the server, `erase --dry-run --fact <id> --with-receipt`, the same without `--dry-run`, start it, a new dry run and write of the file. It says what does not come back or is refused: a session's memory, a forgotten text; that only the upload that created the memory is freed, not another one that reinforced it; and that the memory gets a new id and a fresh history. A memory already erased without the flag cannot be freed this way.
- `docs/reference/cli-inspector.md` § `erase`: the flag, its refusals, an example. `docs/reference/mcp-server.md` (the sentence on `erase --fact`) and `docs/reference/api.md` (the `erase` row): one clause each.
- Rustdoc of the variant, of `EraseReport::deleted` (today it says that `receipts` is zero for a fact) and of the port's contract.

## Testing

Unit: N/A, the change is SQL and one argument, covered by the conformance tests on a real store. Integration: the conformance tests, the CLI tests and the upload, erase, upload test of the ticket, through the built server. PostgreSQL: N/A, it implements neither `erase` nor the receipts. No migration test: the schema does not move.

## Verification

- The commands named in each item, then `cargo clippy --workspace --all-targets --all-features -- -D warnings`.
- The whole `AGENTS.md` matrix on the final head. No image build: neither `Containerfile`, `.containerignore` nor `Cargo.lock` changes.
- The ticket's three steps by hand on a scratch store with the built binaries, with and without the flag.

## Way back

Revert the PR: no schema, no stored format and no default changes. An erase record whose target is `facts_with_receipts` stays in the event log as plain JSON; no code reads a record's target back. What the flag erased comes back from its file, or from a backup.

## Resolution

Reviewed once by agy (`-lean-review.md`): LGTM, no finding. One correction of mine after it, no change of design: the review's first point names `claude-memory` conversations among the captures, so the refusal and the documentation now name them beside transcripts.
