Reviewer: Antigravity (gemini-4-hydrogen-medium) via agy-review-round.py

Round 1:

~~~~~~
Michaël, here is the review of `.review/plan.md` against the codebase.

Altitude report SHA-256: 52183c2324379ca6898c6eb58ff648a5e76a33df34fe5e986c0bcec785505d54

Altitude and duplication are well calibrated: the plan stays at design-and-contract altitude and eliminates the bootstrap/backfill reader and write-path duplication rather than adding new layers. The `Documentation`, `Testing`, and `Verification` sections are all present.

[Antigravity Review] [HIGH] Implementation sequence items 5 and 7 (`crates/memory-engine/Cargo.toml:195-204`, `tests/api_doc_parity.rs:1-30`, `docs/reference/api.md:335-355`): Commit 5 deletes `bootstrap_session`, `SessionExtractor`, `KeywordExtractor`, and `PrewarmMetrics` and changes `bootstrap_directory`, `BootstrapConfig`, and `BootstrapReport`, while `docs/reference/api.md` and `docs/usage/bootstrapping-sessions.md` are not updated until Commit 7. Because `tests/api_doc_parity.rs` and `tests/doc_examples_test.rs` run as part of `cargo test --workspace --all-features`, Commit 5 will fail the test gate until Commit 7 lands; update `docs/reference/api.md` and the affected doc fences in Commit 5 alongside the API break.

[Antigravity Review] [HIGH] Implementation sequence item 1 (`crates/memory-engine-mcp/src/adapters/claude_code/transcript.rs:607-612`, `crates/memory-engine-mcp/src/adapters/claude_code/memory.rs:84-89`): Both files' unit tests load fixtures from `PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/...")`, which only exist under `crates/memory-engine-mcp/tests/fixtures/`, not `crates/memory-engine/tests/fixtures/`. Moving those unit tests into `crates/memory-engine/src/bootstrap/` without updating the fixture path (or moving/sharing the fixtures) will panic on `std::fs::read` in Commit 1.

[Antigravity Review] [MEDIUM] Implementation sequence item 5 and Outcome (`crates/memory-engine-cli/src/commands/bootstrap.rs:170-175`, `crates/memory-engine-cli/src/db.rs:297-304`): Item 5 says a stop in `embed_waiting` exits 1 with `"N memories are stored and wait for their vectors; run the same command again"`. When the first run used `--create` (the second command in `Outcome`), `memory.db` already exists by the time `embed_waiting` runs, so running the exact same command again will fail immediately in `ensure_store_absent` (`database ... already exists — remove it first or omit --create`). Tell the caller to run the command again without `--create`.

[Antigravity Review] [LOW] Implementation sequence item 5 (`crates/memory-engine/Cargo.toml:154-156`, `fuzz/Cargo.toml:66-76`, `crates/memory-engine/src/lib.rs:371`): Deleting `tests/bootstrap_dryrun.rs` and the `parse_session_file` / `parse_content_blocks` fuzz targets also requires removing their `[[test]]` entry from `crates/memory-engine/Cargo.toml`, their `[[bin]]` entries from `fuzz/Cargo.toml`, and their re-exports from `fuzz_seam` in `crates/memory-engine/src/lib.rs` so Commit 5 builds cleanly under both `--workspace` and `cargo +nightly fuzz build`.

REVIEW COMPLETE
~~~~~~

Round 2:

~~~~~~
Michaël, here is the Round 2 review of `.review/plan.md` and `.review/plan-delta-r2.diff`.

Altitude report SHA-256: d6681cbc43e9af8b85408fae41fb54ebc9889a5b74296c76f3eb3571b3213bef

Altitude and duplication remain well calibrated, and all Round 1 findings are resolved:
- **Commit 1 fixtures**: unit tests in `transcript.rs` and `memory_dir.rs` now read from `/../memory-engine-mcp/tests/fixtures/`.
- **Commit 4 doc/fuzz/test gates**: `crates/memory-engine/Cargo.toml`, `fuzz/Cargo.toml`, `fuzz_seam` in `crates/memory-engine/src/lib.rs`, `docs/reference/api.md`, and the `tests/doc_examples_test.rs` code blocks are updated in Commit 4 alongside the deletions.
- **Retry without `--create`**: the error message prints the retry command without `--create` and `--embed-dim`, and `the_guides_commands_run_as_printed` tests that sequence.
- **Remaining subsystems audited**: `me-prune` (`crates/me-prune/src/policy.rs`) and `me-archive` (`crates/me-archive/src/manage.rs`) read no receipts, segments, activities, or machine names; `export`/`import` (`crates/memory-engine/src/inspect/types.rs`, `restore.rs`) carry `LifecycleReceiptSnapshot` and `LifecycleSegmentSnapshot` without machine filtering; `erase --machine bootstrap` (`crates/me-backend-sqlite/src/store/erase.rs`) accepts `"bootstrap"` as a valid DNS label and removes all receipts, segments, activities, events, and facts written under it; each commit 1–6 builds and passes its gates in order.

[Antigravity Review] LGTM

REVIEW COMPLETE
~~~~~~

Round 4:

~~~~~~
Michaël, here is the Round 4 review of `.review/plan.md`.

Altitude report SHA-256: e22861a942d55a945a06f21756d7971031c79bab68e77da3ece9b02b8a9b677f

All scoped checks in Pull Request 2 (D9–D12, items 7–8, documentation) and the Round 3 resolutions match the codebase:
- **D5 (`client_version` mark)**: `client_version` is listed in `IDENTIFIER_MEMBERS` (`crates/memory-engine/src/redact/mod.rs:984`), so `scrub_capture_payload` applies only the machine-token rule and preserves `bootstrap/<version>` regardless of the denylist. Both `Envelope::from_headers` (`crates/memory-engine-mcp/src/lifecycle.rs:97-101`) and `UploadEnvelope::from_headers` (`crates/memory-engine-mcp/src/backfill.rs:140-144`) reject `/` in `ME-Client-Version`, so no server event can carry `bootstrap/`.
- **D11 & item 7 (project detection)**: `facts_of` matches `facts`, `pct`, and `strip_userinfo` in `plugins/memory-engine/libexec/me-hook:98-145` (minus `ME-Project-Branch`), aligns with `ProjectFacts` / `path_key` / `remote_key` in `crates/memory-engine-mcp/src/project.rs`, guards missing `--dev-root` before sending, and limits deleted-folder recovery to `.worktrees/` and `.claude/worktrees/`.
- **D10, D12 & item 8 (`bootstrap --server-url`)**: headers, token-file handling (`~/.config/memory-engine/secrets/token`), TLS/no-proxy/no-redirect client setup (`crates/memory-engine-cli/Cargo.toml:30`), non-loopback `http://` warning, dropped-fact / `bootstrap`-machine abort, and every status code of `POST /backfill/uploads` (`crates/memory-engine-mcp/src/backfill.rs:220-440`) are accurately covered.

[Antigravity Review] LGTM

REVIEW COMPLETE
~~~~~~

## Resolution

Round 1, agy and Codex. Codex said it had not audited prune, archive, export and import, erase, nor every commit's build; those were checked here: receipts travel with a snapshot; `erase` accepts the name; prune and archive
read no receipt; the nightly job runs in the server only.

1. **An empty home loosens live capture at the storage boundary** (Codex, blocker). Accepted: only the batch entry reads it as the root (D4, item 2), tested at both entries. The engine's lifecycle file is no longer touched.
2. **A dry run is not read-only on disk** (Codex, high). Accepted: D2 says what may appear and what cannot change.
3. **The retry fails with `--create`** (both, high). Accepted: the command is printed without it, and the guide's sequence is a test.
4. **`bootstrap` can be a real machine** (Codex, high). Accepted; the answer changed in round 2.
5. **Text paths redaction does not cover** (Codex, high). Accepted in part: the rule is written out and tested on every output. Session IDs stay as the route stores them; a typed argument is echoed.
6. **The drain** (Codex, high). Accepted: each answer has its rule, others' facts are named, and the public method is gone: the loop is the command's own.
7. **What the preview cannot promise** (Codex, high). Accepted: D2 and D3 say why the dimension does not matter and what is counted twice; both have a test.
8. **Memory files** (Codex, medium): the basename key and the other changes are named and tested.
9. **A growing log** (Codex, medium). Accepted: one bounded read; a cut last line is counted, and its turn comes with the next run.
10. **Fixtures, fuzz entries, gates that read the docs** (both). Accepted: each is in the commit that needs it.

Round 2: agy LGTM, with the audit of prune, archive, export, erase and each commit. Codex, six findings:

1. **Reserving the name says nothing of receipts already there** (high). Accepted: no reserved name any more; the import marks its own events (D5, item 3). The server does not change.
2. **Erase does not undo a reinforcement** (high). Accepted: the promise says so, with a test.
3. **A refused text stays without a vector while the command succeeds** (high). Accepted in part: it is counted and explained. Exit 0 stays, because the import is complete and no re-run would change it.
4. **A provider's error can bring a denylisted name into the store** (high). Refuted for what the log held: the embedder gets the redacted text only, so it cannot quote back what it never received.
5. **The constant is used before it exists** (medium). Accepted: item 3 introduces it.
6. **A message cut between two of its entries** (medium). Accepted as a known limit, said in the guide: the route has the same, and a rule for it would belong to the shared reader.

After round 2: D5 and item 3 as answered above, then the second pull request (D9 to D12, items 7 and 8). Round 3, Codex alone, reads all of it.

Round 3, Codex alone, on the changes above. Of its round 2 findings, four are settled; the first was settled in part (a machine really called `bootstrap`, now answered in D5 and D12); on the fourth it holds that an embedder's error can
bring a name the log never held. That is so for every embedding today, live ones included, and does not come from this importer: not changed here. New findings:

1. **A server's machine can be called `bootstrap`** (high). Accepted: the command stops at the first answer that says so.
2. **A repository above a deleted folder proves nothing** (high). Accepted: only the two worktree places count, which were all 92 cases measured.
3. **Without the plugin's dev root, a log goes where no session looks** (high). Accepted: asked for before anything is sent.
4. **Answers and headers missing from the plan** (medium). Accepted: 408, every 503, the headers, and a dropped fact stops the file.
5. **`http://` sends the token and the logs in clear** (medium). Accepted: said on the terminal and in the guide; refusing it would shut out a private encrypted network, which the plugin allows.
6. **Test the mark through the real path** (medium). Accepted, and the mark moved from the project facts to `client_version`: an added member there would have lost those facts their protection from the denylist.

Round 4, agy alone, on the second pull request and on these answers: LGTM, nothing to change.

The embedder's error, tested on main fc47b66 with an embedder that quotes its request back, by a 400 and by a 500: the store holds `[REDACTED:denylist]` in the recorded error and the name nowhere. Refuted for what an import brings. A name
the embedder says of its own accord is stored; that takes an operator's own embedder that knows it, so it stays a note and not a ticket.
