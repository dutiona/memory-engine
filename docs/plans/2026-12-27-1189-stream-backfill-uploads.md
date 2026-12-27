# Read a backfill upload one entry at a time (#1189)

## Outcome

A preview or an import of a large transcript needs memory for its body, for the event payloads the store will write (redacted, tool input and result cut), and for one entry at a time. Today it needs about 8.7 times the file (1,312 MiB for 150 MB), and glibc keeps most of what is freed. A prototype of this plan peaked at 290 MiB and gave byte-identical reports on 20 synthetic files.

## Constraints

- Every report and every preview digest stays what it is today.
- One store transaction per upload, all or nothing, as today.
- `unsafe_code = "forbid"` stays. No `malloc_trim`, no other allocator, no `MALLOC_ARENA_MAX`, no new dependency (Michaël, 2026-12-27).
- One PR. `claude-mem` exports are converted too, because their reader needs no look-ahead. `claude-memory` stays as it is: it sorts each session's messages before it can make a turn, so it must hold them. `memory-file` bodies are small.
- The route's checks, statuses and documented phrases keep their order and their words. A reader's error is answered before any error of the engine, as today.

## Implementation sequence

- [ ] **Pin the reports.** They pass on `main` by design: they guard the next items, and a mutation (one byte in a digest input) must turn them red.
  - `crates/memory-engine-mcp/tests/backfill_upload.rs`: for the main, resumed and subagent transcripts, one memory file, and one `claude-mem` and one `claude-memory` seed, the SHA-256 of the dry run's whole JSON answer, preview included. A failure prints the answer.
  - `tests/backfill_import_test.rs`: the preview of one batch of events out of time order, memories between them, a refused and a skipped item, as a constant.
  - `test(backfill): pin the reports of the checked-in uploads`
- [ ] **Import from a source, not from a list.** Red first: a test in `tests/backfill_import_test.rs` calls `import_backfill_from`, which does not exist.
  - `crates/me-types/src/types/lifecycle.rs`: `json_digest(&impl Serialize) -> serde_json::Result<([u8; 32], u64)>`, the SHA-256 and length of a value's JSON, written into the hash and never held; `Imported` gains `census: Value`.
  - `crates/memory-engine/src/engine/backfill.rs`: `import_backfill_from<S, E>(&self, upload, source: S, denylist, mode) -> Result<Result<(Imported, Vec<BackfillEventSample>), E>>`, `S: FnOnce(&mut dyn FnMut(ImportItem)) -> Result<Value, E> + Send + 'static`, `E: Send + 'static`. `source` runs on the blocking thread that redacts, and each item is prepared as it is handed over. The census it answers is the upload's: `Upload::census` is not read on this entry point. The sample is made on every dry run and is empty on a write. The inner error is the source's own; it wins over an error of the engine met while the source ran (the redaction of `upload.source`, an item), after which further items are dropped. Nothing is applied on either. `import_backfill` and `preview_backfill_with_event_sample` keep their signatures and hand their list to it.
  - The items are sorted as today (stable, by order key) before the context digest. The digest is then serialized into the hash by `serde_json`'s own serializer, one item's effects at a time, with the members `body, census, denylist, items, kind, provenance, refused, skipped, source` in that order and every `null` kept, so its bytes do not change.
  - The port's `record_deliveries` takes `Arc<[Keyed]>` (me-storage, me-backend-sqlite, me-test-support), so the engine keeps the writes for the sample without a clone: each prepared item hands its write over and keeps only that it had one. PostgreSQL has no implementation of it yet.
  - Tests: the same items through both entry points give the same `Imported` and sample; another `Upload::census` changes nothing there; a write returns no sample; a source that fails after two items answers its error and leaves the store's tables unchanged; its error wins over an `upload.source` that does not settle. `import_backfill_from` is classified in `tests/redaction_write_paths.rs`, and `an_import_redacts_with_the_denylist` writes through it.
  - `fix(backfill): prepare an upload's items one at a time`
- [ ] **Read transcripts one entry at a time.** Red first: `crates/memory-engine-mcp/tests/backfill_memory.rs` (`#![cfg(target_os = "linux")]`) uploads one synthetic transcript of about 32 MB, mostly tool results of a few KB to 400 KB like the ticket's, to the built server. The growth of its peak (`VmHWM` in `/proc/<pid>/status`) over its resident memory before the upload must stay under 4 times the body. The same file is run on `main`, in the same debug profile, to show it red; the budget is set between the two measured numbers and both are written in the PR. It counts bytes, not time, so a busy machine does not change it.
  - `memory_engine::bootstrap::each_json_line`: `read_json_lines`' loop and bounds, each object handed to a closure instead of kept.
  - `adapters/claude_code/transcript.rs`, first walk, for each object in file order: whether it has a `sessionId` (any object, before any other check); whether it is a replay, by the digest of an object holding those of `id`, `model`, `stop_reason` and `content` that its message has, so an absent member and a `null` stay different; and only when it is not, its message's last entry and completion. Second walk: the records, skipping the replays. Both walks count the same index, replays included; the lines of the census stay the objects plus the malformed lines, and the entry limit stays `read_lines`' own. `read` stays and collects the items.
  - `adapters/mod.rs`: the per-millisecond rank becomes `Keyer`, which keys one record at a time.
  - `src/backfill.rs`: all four kinds go through `import_backfill_from`. The source closure owns the body and drops it when the read ends, and answers today's five-member census, from which the report renders (`Imported::census`). `import_upload` keeps its `&[u8]` signature for the fuzz target and copies; the route calls a private function that takes the body without a copy.
  - Tests: the reader's own tests stay unchanged; new ones for a replay that differs only by a `null` member, for a file whose only `sessionId` is on a skipped entry, and for the entry limit, which hands over nothing.
  - `fix(server): read a transcript upload one entry at a time`
- [ ] **Read `claude-mem` exports one row at a time**, with the same `Keyer` and sink, in one walk: over the row limit its error still wins and nothing is applied. Its items now come in file order instead of events first; the engine's stable sort by order key gives the same batch, which the pinned previews prove. `fix(server): read a claude-mem upload one row at a time`
- [ ] **Say it in the documentation** (below). `docs(backfill): say what memory an upload needs`

## Documentation

- `docs/reference/api.md`: a table row for `import_backfill_from`; `each_json_line`, `json_digest` and `Imported::census` in the prose of the backfill section (the parity test admits only facade methods in the table), and its sentences on the readers and on "one call".
- `docs/reference/crate-layout.md`: `engine::backfill`, `bootstrap/` and the readers hand items over one at a time. `docs/reference/redaction.md`: the new entry point beside `import_backfill`.
- `docs/reference/mcp-server.md` § Backfill uploads: a short paragraph on memory, with the ratios measured on the final head, and that a `claude-memory` export still needs several times its body.
- Rustdoc with `# Errors` and `# Examples` on each new public function.

## Testing

Unit tests for the reader, `Keyer`, `each_json_line` and `json_digest`; integration tests for the engine entry point, the pinned previews and the peak; the existing backfill, plugin-store, redaction and fuzz suites unchanged. The peak test runs on Linux only, because macOS gives no peak of another process without `unsafe`; it is run in a Linux container for this PR and by the Linux CI job. No PostgreSQL test: the port method is not implemented there.

## Verification

- `cargo test -p memory-engine-mcp --all-features`, `cargo test -p memory-engine --all-features --test backfill_import_test --test redaction_write_paths`, clippy with `-D warnings`, after each item.
- The peak test in a Linux container: red on `main`, green on the branch.
- The measurement of the ticket again on the final head: peak at 14, 50, 100 and 150 MB, kept after 16 previews, reports compared with `main`.
- The whole `AGENTS.md` matrix, fuzz build and bounded fuzz run included.

## Resolution

Reviewed once each by agy (the Lean review, `-lean-review.md`) and OpenCode (an extra reading, in Codex's place).

1. **High (agy), Blocker (OpenCode): a digest takes an absent member and a `null` for the same.** Accepted: the digest covers only the members that are there; tested.
2. **Blocker, second part (OpenCode): `-0.0` equals `0.0` as a value and not as a digest.** Not changed: Claude Code writes its files with `JSON.stringify`, which writes `-0` as `0`. Were one ever met, the entry would be read instead of skipped, and the store's receipt guards it.
3. **High (OpenCode), Low (agy): replays must be left out before a message's last entry is chosen, and both walks need one index.** Accepted: the order and the index are written down.
4. **High (OpenCode): a reader's error, the redaction of the source and a panic change order or words.** Accepted for the first two: the source's error wins, tested. A panic of the reader, a bug and not a documented answer, stays a 422 and now says "could not be imported".
5. **High (OpenCode), Medium (agy): the peak test.** Accepted: growth over the idle server, a larger body of a stated shape, shown red on `main` in the same profile. It stays a debug build: the release build is measured by hand for the PR.
6. **High (agy), Medium (OpenCode): `sample: bool`, the bounds, the nested result.** Accepted: no boolean, bounds written. The nested `Result` stays, documented.
7. **Medium (both): `claude-mem` meets its limit late, and which error wins.** Accepted: the source's error wins, so the answer is today's.
8. **Medium (OpenCode): the census, the session check and the limit must stay exact.** Accepted: written into the first walk, two of them tested.
9. **Medium (OpenCode): the digest needs the sorted order and `serde_json`'s own bytes, and a test beyond the fixtures.** Accepted: stated, and a mixed batch is pinned.
10. **Medium (OpenCode): `Bytes` breaks the fuzz lock.** Accepted: the public signature stays.
11. **Medium (OpenCode): a preview does not pin a report.** Accepted: the whole answer is pinned.
12. **Medium (OpenCode): the census wiring is unspecified; it is in two places.** Accepted: all four kinds and the source of the report are named, and `Upload::census` is documented and tested as unread there.
13. **Medium (agy): the API table's parity test.** Accepted: prose for what is not a facade method.
14. **Low (OpenCode): `Arc<[Keyed]>` must not clone, and the sort stays stable.** Accepted: stated.
15. **Low (OpenCode): documents not listed.** Accepted: listed.
