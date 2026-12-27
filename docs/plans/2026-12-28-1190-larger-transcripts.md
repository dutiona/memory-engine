# Import a transcript larger than 256 MiB (#1190)

## Outcome

`POST /backfill/uploads` takes a transcript of up to 512 MiB, in one upload like any other. The outcome equals a whole import because it is one: one body, one read, one transaction. The other kinds keep 256 MiB. A body is read to its end or refused whole, never cut.

## Constraints

- The ticket's second shape: "so the limit can rise for that route alone without holding the whole body in memory". No multi-part upload, no cut, no new header.
- A file that is cut off silently must never happen, and a test proves it.
- Event IDs, reports and preview digests of every file accepted today stay what they are.
- `claude-memory` exports stay at 256 MiB: their reader holds the whole file several times. `claude-mem` exports and memory files stay there too: nobody needs more. The exporter keeps writing slices of at most 256 MiB.
- `memory-engine-cli bootstrap` keeps its 256 MiB default.

## What was measured

Synthetic transcripts of the ticket's size and larger, release server, Debian trixie container (glibc 2.41, aarch64), limit raised to 1 GiB in a spike:

| | 150 MB | 256 MB | 333 MB | 501 MB |
|---|---|---|---|---|
| Dry run, code of `main` | 7.3 s | 31.5 s | 89.7 s | 221.2 s |
| Dry run, lookup fixed | 4.7 s | 7.8 s | 10.3 s | 15.7 s |
| Peak, lookup fixed, four files one after the other | 261 MiB | 470 MiB | 625 MiB | 1,086 MiB |

A 333 MB file on a fresh server: peak 540 MiB for the dry run and 584 MiB for the write, 278 MiB kept after the write (glibc gives it back only when asked). The answers with and without the fix are byte for byte the same (150 and 333 MB).

The slow part is one query. `ActivityStore::insert_or_dedup` looks for an earlier identical tool call with `ORDER BY last_seen DESC LIMIT 1`, and SQLite then walks every activity of the scope through `idx_activities_scope_recent` instead of using `idx_activities_dedup`, made for this lookup. Its cost grows with the scope, for every live tool capture too. During an import it runs inside the write transaction, which live captures wait on.

## Implementation sequence

- [ ] **Look a repeated tool call up by its own index.** `crates/me-backend-sqlite/src/store/activities.rs`.
  - Red first: `the_dedup_lookup_uses_its_index`, an `EXPLAIN QUERY PLAN` of the statement like the tests of `TWIN` and `LIVE_EVENTS`: it must search `idx_activities_dedup`. Today it names `idx_activities_scope_recent`.
  - Change: the statement becomes a constant, with `ORDER BY +last_seen DESC` and a comment that says why. The same row is found: two rows with the same key are always more than the window apart, so no two share a `last_seen`. The existing dedup tests stay unchanged.
  - `fix(storage): find a repeated tool call by its own index`
- [ ] **One bound per upload, at the route.** `crates/memory-engine-mcp/src/adapters/mod.rs`, `src/backfill.rs`, `crates/me-types/src/limits.rs`, `crates/memory-engine/src/lib.rs`.
  - Today the bound stands in two places. The readers stop at `BACKFILL_BODY_BYTES` without saying so, so a higher limit at the route alone would import the first 256 MiB and report success. `json_objects` and `each_json_object` get the body the route has already bounded, so they pass `0`, no bound, and that second place is gone.
  - `BACKFILL_TRANSCRIPT_BYTES = 512 MiB` beside `BACKFILL_BODY_BYTES`. `BODY_LIMIT` becomes `body_limit(kind)`, used for `Content-Length` and for the body as it arrives. The kind is checked before the size already. The 413 names the kind's own limit: "the body is over 512 MiB" or "the body is over 256 MiB".
  - Red first, in `tests/backfill_upload.rs`:
    - `a_transcript_over_256_mib_is_read_to_its_end`: a first turn, more than 256 MiB of blank lines of 1 MiB, a last turn, sent to the server as a dry run and a write. Its events, their IDs and its facts equal those of the same two turns without the blank lines, the last turn's final message is stored, and `body.bytes` is the whole size. It is red today (413). Tried on the spike: with both bounds handled it passes, in 14 s in a debug build; with only the route's limit raised the server answers 200 and stores 4 of the 8 events, and the test fails.
    - `the_upload_checks_run_in_order`: one byte over each kind's own limit is 413, one byte over 256 MiB is 413 for `claude-memory`, `claude-mem` and `memory-file` and not for a transcript, all from the headers alone.
    - A body that grows past the limit while it arrives keeps its test, at the kind's limit through `read_body`'s own unit tests: no test sends 512 MiB.
  - `feat(backfill): take transcripts of up to 512 MiB`
- [ ] **Say it in the documentation** (below). `docs(backfill): say how large a transcript may be`

## What is refused

- A transcript over 512 MiB, and any other kind over 256 MiB: 413, whole, as today.
- A transcript over 1,000,000 lines: 422, whole, as today. The ticket's file has 166,411.
- A single line over 8 MiB is skipped and counted in `census.malformed`, as today: visible in the dry run, and to be looked at before the write.

## Documentation

- `docs/reference/mcp-server.md` § Backfill uploads: steps 5 and 7, the sentence on a file that is too large, and the memory paragraph with the measured 333 MB. `docs/backfill.md`: the 413 row. `docs/reference/api.md`: the new constant.
- The comments of both constants in `limits.rs`, and of `DEFAULT_MAX_SESSION_BYTES`, which says that it is the route's limit too.

## Testing

Unit: the query plan and the kind's limit. Integration: the upload tests above, through the in-process server; the pinned reports and previews, the reader tests and the plugin-store tests stay unchanged. The Linux-only peak test of #1189 stays as it is: it bounds the memory per byte of the body. PostgreSQL: N/A, it has no lifecycle tables; its activities are not touched. The ticket's two criteria on parts are N/A: there are no parts, and a re-sent file is all duplicates, which is tested.

## Verification

- The focused tests after each item, clippy with `-D warnings`.
- On the final head, the harness of the table at 333 MB and at 512 MiB: peak, time, and the same answers as the spike.
- The whole `AGENTS.md` matrix, the bounded fuzz run of this route included. No image build: `Containerfile`, `.containerignore` and `Cargo.lock` do not change.
- The ticket's own file is not opened. It gets its own dry run and review by Michaël after a release.

## Way back

Revert the PR: no schema, no stored format. A transcript imported through the higher limit stays valid; after a revert its file is refused with a 413 again. The index fix can be reverted alone.

## Resolution

Reviewed once by agy (`-lean-review.md`): LGTM, no finding. Two changes of mine after it, no change of design: the result of the trial of the test against a cut, in place of a second dry run that another test already covers, and why the lookup finds the same row.
