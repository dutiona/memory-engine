# Read a backfill upload one entry at a time (#1189)

## Outcome

A preview or an import of a large transcript needs memory for its body, for the event payloads the store will write (redacted, tool input and result cut), and for one entry at a time. Today it needs about 8.7 times the file (1,312 MiB for 150 MB), and glibc keeps most of what is freed. A prototype of this plan peaked at 290 MiB and gave byte-identical reports on 20 synthetic files.

## Constraints

- Every report and every preview digest stays what it is today.
- One store transaction per upload, all or nothing, as today.
- `unsafe_code = "forbid"` stays. No `malloc_trim`, no other allocator, no `MALLOC_ARENA_MAX`, no new dependency (Michaël, 2026-12-27).
- One PR. `claude-mem` exports are converted too, because their reader needs no look-ahead. `claude-memory` stays as it is: it sorts each session's messages before it can make a turn, so it must hold them. `memory-file` bodies are small.
- The route's checks, statuses and phrases keep their order and their words.

## Implementation sequence

- [ ] **Pin the reports.** `crates/memory-engine-mcp/tests/backfill_upload.rs`: a table of every checked-in upload kind (main, resumed and subagent transcripts, one memory file, one `claude-mem` and one `claude-memory` seed) with the preview its dry run gives on `main`, as a constant. It passes on `main` by design: it is the guard for the next items, proven by mutation (one changed byte in a digest input turns it red). `test(backfill): pin the previews of the checked-in uploads`
- [ ] **Import from a source, not from a list.** Red first: a test in `tests/backfill_import_test.rs` calls `import_backfill_from`, which does not exist.
  - `crates/me-types/src/types/lifecycle.rs`: `json_digest(&impl Serialize) -> serde_json::Result<([u8; 32], u64)>`, the SHA-256 and length of a value's JSON, written into the hash and never held; `Imported` gains `census: Value`.
  - `crates/memory-engine/src/engine/backfill.rs`: `import_backfill_from<S, E>(&self, upload, source: S, denylist, mode, sample: bool) -> Result<Result<(Imported, Vec<BackfillEventSample>), E>>` with `S: FnOnce(&mut dyn FnMut(ImportItem)) -> Result<Value, E>`. `source` runs on the blocking thread that redacts, each item is prepared as it is handed over, and the census it answers replaces `upload.census`. The inner error is the source's own, and nothing is applied. `import_backfill` and `preview_backfill_with_event_sample` keep their signatures and call it with their list.
  - The context digest is serialized into the hash, one item's effects at a time, its members in the sorted order of today's `Value`, so its bytes do not change.
  - The port's `record_deliveries` takes `Arc<[Keyed]>` (me-storage, me-backend-sqlite, me-test-support), so the engine keeps the writes for the sample without a clone. PostgreSQL has no implementation of it yet.
  - Tests: the same items through both entry points give the same `Imported` and sample; a source that fails after two items answers its error and leaves the store's bytes unchanged; an item that cannot be prepared ends the import with its error. `import_backfill_from` is classified in `tests/redaction_write_paths.rs`, and `an_import_redacts_with_the_denylist` writes through it.
  - `fix(backfill): prepare an upload's items one at a time`
- [ ] **Read transcripts one entry at a time.** Red first: `crates/memory-engine-mcp/tests/backfill_memory.rs`, Linux only, uploads a synthetic transcript of about 20 MB to the built server and requires its peak (`VmHWM` in `/proc/<pid>/status`) to stay under 5 times the body. It fails on `main` (about 8) and the prototype is at about 3. The peak is a number of bytes, not a duration, so a busy machine does not change it.
  - `memory_engine::bootstrap::each_json_line`: `read_json_lines`' loop and bounds, each object handed to a closure instead of kept.
  - `adapters/claude_code/transcript.rs`: a first walk finds what needs look-ahead (each message's last entry and completion, the replayed entries by a digest of their message, the entry limit, a session); a second walk makes the records and hands each to the sink. `read` stays, collecting them.
  - `adapters/mod.rs`: the per-millisecond rank becomes `Keyer`, which keys one record at a time.
  - `src/backfill.rs`: `import_upload` takes the body as `Bytes`, so the reading thread shares it instead of copying it and frees it when the read ends. `fuzz/fuzz_targets/backfill_upload.rs` follows.
  - Tests: the reader's own tests stay unchanged; new ones for a replay whose message differs only in one member and for the entry limit met in the first walk.
  - `fix(server): read a transcript upload one entry at a time`
- [ ] **Read `claude-mem` exports one row at a time**, with the same `Keyer` and sink. Its items now come in file order instead of events first; the engine's stable sort by order key gives the same batch, which the pinned previews prove. `fix(server): read a claude-mem upload one row at a time`
- [ ] **Say it in the documentation** (below). `docs(backfill): say what memory an upload needs`

## Documentation

- `docs/reference/api.md`: `import_backfill_from` (row beside `import_backfill`), `each_json_line`, `json_digest`, `Imported::census`.
- `docs/reference/crate-layout.md`: `engine::backfill` and the readers hand items over one at a time.
- `docs/reference/mcp-server.md` § Backfill uploads: a short paragraph on memory: a transcript or `claude-mem` upload needs about twice its body, a `claude-memory` export several times its body.
- Rustdoc with `# Errors` and `# Examples` on each new public function.

## Testing

Unit tests for the reader, `Keyer`, `each_json_line` and `json_digest`; integration tests for the engine entry point, the pinned previews and the peak; the existing backfill, plugin-store, redaction and fuzz suites unchanged. The peak test runs on Linux only, because macOS gives no peak of another process without `unsafe`; it is run in a Linux container for this PR and by the Linux CI job. No PostgreSQL test: the port method is not implemented there.

## Verification

- `cargo test -p memory-engine-mcp --all-features`, `cargo test -p memory-engine --all-features --test backfill_import_test --test redaction_write_paths`, clippy with `-D warnings`, after each item.
- The peak test in a Linux container: red on `main`, green on the branch.
- The measurement of the ticket again on the final head: peak at 14, 50, 100 and 150 MB, kept after 16 previews, reports compared with `main`.
- The whole `AGENTS.md` matrix, fuzz build and bounded fuzz run included.
