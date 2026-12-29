# feat(cognitive): apply, reject and revert a held proposal of the nightly job (#1396)

## Outcome

`memory-engine-cli --db <db> nightly apply|reject|revert <unit>/<position>` asks the running server to act on one held proposal of the
nightly job. The change and the record of the decision are one transaction. Only a caller that can read a key file kept for the server's
user is served, on every operator route. `nightly list` and `nightly show` say what was decided and when. Off by default, as
the job is. One pull request; schema 24.

## Constraints

- #1396: "apply on a held promotion pins a memory with its lineage and provenance, once; on a held retirement it expires the copy with a
  `supersedes` edge. Nothing is deleted."
- #1396: "apply refuses a proposal whose memories changed since the report, one that is already decided, and one that does not exist,
  and writes nothing then."
- #1396: "reject records the refusal; a later run does not hold the same proposal again."
- #1396: "revert undoes an applied proposal, and refuses when what it would restore has changed since."
- #1396: "`nightly show` and `nightly list` say what was decided, and when." "Each decision is recorded where the owner can read it later."
- #1396: "The routes that write refuse a caller that is not the owner on the server's host."
- The approver: "If a proposal's state needs a schema step, say what the way back is." "It stays off by default, like the job."
- ADR-0022 §4: "A held proposal changes nothing until `apply`. A proposal whose sources changed since the report is refused at apply".
- ADR-0022 §5: "An exact duplicate is expired in transaction time, with the same edge. Nothing is copied." "A memory the user wrote is
  never proposed for retirement by the job."
- ADR-0022 §7: "'Promoted' means pinned, with a recorded gate trace (ADR-0010) and the owner's approval."
- ADR-0022 §9: "It asks the running server through an operator route bound to loopback; it does not take the store lock."
- A `nightly_units` row is never rewritten (`crates/me-types/src/types/nightly.rs`): a decision lives outside the report.
- No answer, log line or decision row holds a memory's text: IDs, times and fixed words only.

## Implementation sequence

- [ ] **1. The operator key, first.** Files: `crates/memory-engine/src/{store_lock,lib}.rs`, `crates/memory-engine-mcp/src/{nightly,main}.rs`,
  `crates/memory-engine-mcp/tests/{common/mod,nightly,server_process}.rs`, `crates/memory-engine-cli/src/{main,commands/nightly}.rs`,
  `crates/memory-engine-cli/tests/nightly.rs`, `docs/reference/api.md`.
  - Red: `cargo test -p memory-engine-mcp --all-features --test nightly --test server_process`: `a_caller_without_the_stores_key_is_refused`
    (no header, another key, a machine's token: 401 on every path of `NIGHT_PATHS`, nothing kept); `the_key_is_the_servers_alone` (mode
    0600, new after a restart, a symlink at the path replaced and its target untouched, the key in neither the log nor `config`).
    `cargo test -p memory-engine-cli --test nightly`: `a_request_carries_the_stores_key`; without `--db`, or with an unreadable key, exit 1
    and the file named; `a_run_request_still_needs_no_db_and_list_needs_one` becomes `every_nightly_command_needs_the_store`.
  - Change: `operator_key_path(db: &Path) -> io::Result<PathBuf>` beside `lock_path`: the store's resolved path plus `.operator-key`. With
    the job on, the server, under the store lock, draws 32 bytes (`getrandom`), removes what is at the path and writes 64 hex digits with
    `create_new` and mode 0600; a failure refuses the start. `refuse_origin` becomes `owner_only`: an `Origin` header is 403; then
    `Authorization: Bearer <key>` compared with `subtle`, else 401, before any other layer. `run` and `dry-run` are covered. The CLI reads
    the file for every request and opens no store for a run. What the key proves is that the caller could read a file of the server's
    user, on a listener bound to loopback; it does not prove where a forwarded connection comes from, and the reference says so.
  - Green: the same commands. Commit: `feat(mcp)!: ask the operator listener's callers for the store's key`
- [ ] **2. One writer for a promotion, one for a retirement.** File: `crates/me-backend-sqlite/src/sqlite/consolidation.rs`.
  - No new behaviour, so no red test: the `apply_cycle_deltas_*` tests and those of `crates/me-cognitive/src/apply.rs` hold it.
  - Change: the `Promote` and `Supersede` arms of `apply_cycle_deltas_atomic` call two functions that use the caller's transaction:
    `promote_copy(tx, dim, fact_id, provenance, home, now) -> Result<Option<(i64, Vec<f32>)>>` (`None`: a forget blocks the text) and
    `retire_for(tx, dim, old, new, now) -> Result<i64>` (the edge's ID).
  - Green: `cargo test -p me-backend-sqlite -p me-cognitive --all-features`. Commit: `refactor(store): share what a promotion and a retirement write`
- [ ] **3. Schema 24 with its way back.** Files: `crates/me-backend-sqlite/src/store/schema/{ddl,migrations,mod,tests}.rs`, its snapshots,
  `downgrade_v23_to_v19.sql` renamed `downgrade_v24_to_v19.sql`, `docs/design/schema-evolution-policy.md`.
  - Red: `cargo test -p me-backend-sqlite --all-features schema`: `migrate_v23_to_v24_adds_the_decisions` (a unit row kept at 23 is
    byte-identical after), `fresh_vs_migrated_decisions_converge`, and `the_downgrade_gives_back_v19_and_migrates_again` run from 24 as
    it runs from 23 today (every invariant it holds: the full-text rebuild, a write by the release at 19, the upgrade again), with a
    decision row whose memory is erased while at 19: after the upgrade the row is there, and a revert of it is refused.
  - Change: one additive table, `IF NOT EXISTS`, no data move, no foreign key (an erasure stays possible), no index:
    `nightly_decisions (unit INTEGER NOT NULL, position INTEGER NOT NULL, change TEXT NOT NULL CHECK(change IN ('promote','retire')),
    fact_id INTEGER NOT NULL, decision TEXT NOT NULL CHECK(decision IN ('applied','rejected')), decided_at TEXT NOT NULL, made INTEGER,
    reverted_at TEXT, trace TEXT NOT NULL CHECK(json_valid(trace)), PRIMARY KEY (unit, position), CHECK((decision = 'applied') =
    (made IS NOT NULL)), CHECK(reverted_at IS NULL OR decision = 'applied')) WITHOUT ROWID`. No row means held. `fact_id` is the memory
    acted on (the source of a promotion, the copy retired); `made` is the pinned copy or the edge. The way back is the existing file, which takes a store to
    schema 19: both its guard and its version update gain `'24'`, and it leaves the table where it is. A release at 19 to 23 ignores
    the table and can neither show nor revert a decision; what was pinned or retired stays. A decision it makes stale (its memory
    erased or expired meanwhile) is history after the next upgrade: revert refuses it by item 5's rules.
  - Green: the same command, then `cargo test --workspace --all-features` for the snapshots that hold the version.
    Commit: `feat(store): add the nightly decisions table (schema 24)`
- [ ] **4. Apply and reject.** Files: `crates/me-types/src/{error,types/nightly}.rs`, `crates/me-storage/src/consolidation.rs`,
  `crates/me-backend-sqlite/src/{sqlite/consolidation,store/nightly}.rs`, `crates/memory-engine/src/engine/nightly.rs`,
  `crates/memory-engine-mcp/clippy.toml`, `tests/{nightly_unit_test,redaction_write_paths}.rs`.
  - Red: `cargo test -p memory-engine --all-features --test nightly_unit_test`: `an_applied_promotion_pins_one_copy_with_its_lineage` (two
    applies at once: one done, one refused; one pinned memory at the Home with provenance and lineage; the source untouched; the next unit
    does not read the copy); `an_applied_retirement_expires_the_copy_with_its_edge` (`t_invalid` unset, no row fewer);
    `apply_refuses_what_changed_and_writes_nothing` (one case per rule below, and an address that is none);
    `a_promotion_whose_text_metadata_or_provenance_redaction_now_changes_is_refused`;
    `a_change_rejected_at_one_address_is_not_applied_at_another`; `reject_records_and_changes_nothing_else` (a second reject, an apply and a
    revert are then refused); `a_kept_decision_whose_index_notice_failed_still_reaches_the_graph` (the facade's step after the port,
    given a `Decided` with an `Err` index by hand: the graph is as a reopen loads it, and the error is returned). `cargo test -p me-backend-sqlite --all-features nightly`: `a_decision_that_cannot_be_kept_undoes_its_effect`
    (a trigger refuses the row; every table as before).
  - Types: `ProposalAct { Apply, Reject, Revert }`; `Decision { unit, position, change, fact_id, decision, decided_at, made, reverted_at,
    trace }`; `CycleError::ProposalDecided(&'static str)` and `CycleError::ProposalChanged(FactId)`, whose messages hold IDs only.
  - Port: `decide_nightly_proposal(unit, position, act, embed_dim) -> Result<Decided>`; `MemoryError::NotFound` when the unit has no
    `held[position]`. In one transaction: read the proposal; refuse if a row exists at the address, or if the same change is
    decided at another address (item 6's rule, so a unit prepared before a reject cannot get it applied); check; write the effect;
    insert the row. After the commit the vector index is told, and a failure there (`MemoryError::IndexInconsistent`, the
    one error the store's other writers return after a commit) does not undo the decision. So the port returns
    `Result<Decided>`, `Decided { decision: Decision, index: Result<()> }`: `Err` means nothing was written, `Ok` means the decision is
    kept, with what the index said. The facade updates the graph from `decision`, then returns the index's error if there is one; the
    route answers 500 with its class and "the decision is recorded; the vector index needs a rebuild", and a second ask is refused by
    the row. Recovery is what that error asks for everywhere (`MemoryError::IndexInconsistent` in `crates/me-types/src/error.rs`); this plan adds no recovery of its own
    and promises nothing about a restart.
  - What "changed" is, read in that transaction. A report holds no copy of a memory, and a stored text never changes under its ID, so the
    rule is on the store as it is: the proposal's ground must hold now. A memory that left this state and came back to it is unchanged.
    Each memory the delta names exists, has `t_expired` null and `t_invalid` null or later than now, and is filed at the unit's Home. A promotion also:
    the source is not pinned, no active pinned memory of the Home has its `content_hash`, and `promote_copy` returns a copy (`None`, a
    forgotten text, is `ProposalChanged`, never a silent skip); the copy is marked `dream_cycle` so that no unit proposes it in its turn.
    A retirement also: the copy is captured (`MemoryKind::is_captured`) and not pinned, and the two texts are still equal once folded.
    Importance, access counts and the other members of a cluster do not count. `Quarantine` and `Synthesize` are refused as unsupported.
  - `trace`: the unit's ground, the names of the checks that passed, and `made`. It lists what ran and nothing else.
  - Facade: `MemoryEngine::decide_proposal(&self, unit: i64, position: usize, act: ProposalAct) -> Result<Decision>`: open and writable;
    for a promotion, the source's text, metadata and the provenance's `method_version` must be
    clean under today's redaction (`require_clean`, and `scrub_json` and `scrub_with` finding nothing, the contract of `promote` in
    `crates/memory-engine/src/engine/cognitive.rs`), else it is refused: nothing is rewritten on the way; the port call; then, for a retirement, the in-memory graph is made what a
    reopen would load for the retired memory: its edges are dropped (`remove_edges_by_fact`) and its active ones added back from the
    store. The same lines serve apply and revert, and `the_graph_follows_an_apply_and_its_revert` compares with a reopened store. The method
    joins `disallowed-methods` ("ADR-0022: the owner's decision; no tool and no machine route takes it") and is classified in
    `tests/redaction_write_paths.rs`.
  - Green: both commands. Commit: `feat(engine): apply or reject a held nightly proposal`
- [ ] **5. Revert.** Files: as item 4, and `crates/me-backend-sqlite/src/store/facts.rs`.
  - Red, same test file: `a_reverted_promotion_expires_its_copy_and_leaves_the_source`; `a_reverted_retirement_is_found_again` (by a
    vector query; no active edge in the store or the graph; the same after a reopen); `revert_refuses_what_changed_and_writes_nothing`
    (never applied, rejected, already reverted; the pinned copy unpinned, moved, expired or forgotten, or its source no longer active at
    the Home; the retired copy erased, moved, forgotten or expired at another time; the edge gone; the kept memory expired, moved, or forgotten
    when only the case differs).
  - Change: only from `applied` with `reverted_at` null, in one transaction. A promotion: the pinned copy (`made`) exists, is active,
    pinned and at the unit's Home, and its source is still active there (the text never loses its last memory); the copy is expired, its
    row and lineage stay, and the vector index is told of the expiry after the commit. A retirement: the copy exists, is at the unit's
    Home and its `t_expired` is the decision's own time; the edge (`made`) is active; the memory kept exists and is active at the Home;
    no forget blocks either text. Then `FactStore::restore(id, expired_at) -> Result<bool>` (`SET t_expired = NULL WHERE id = ? AND
    t_expired = ?`, so that no other expiry is undone), `rewind_dedup_watermark`, `EdgeStore::expire` and the index insert, as `unforget`
    does; the graph follows by item 4's lines. The row gets `reverted_at`. A reverted proposal is closed. An index failure after the
    commit is carried and answered as in item 4.
  - Green: the same command. Commit: `feat(engine): revert an applied nightly proposal`
- [ ] **6. A decided proposal is not held again.** Files: as item 4.
  - Red, same test file: `a_decided_proposal_is_not_held_again`: reject "retire 2 for 1", let the user write the same text as 3, run a
    unit: 2 is not held, and is in `refused` with the ground `the owner has already decided this change`; reject a how-to note's
    promotion, capture its text again, run: not held. The same after an apply and a revert. An undecided proposal is still held.
  - Change: port `nightly_decided(home, deltas: &[CycleDelta]) -> Result<Vec<bool>>`: a retirement of a memory that has a row; a promotion
    whose source's `content_hash` is that of a decided promotion's memory in the same Home (read from `facts`, stored nowhere).
    `prepare_unit` moves a match from `held` to `refused`, in a dry run too. No lock against a run: a unit prepared before the decision
    may hold it once more, and `apply` then refuses it (item 4). An erasure ends it: the decision keeps an ID and no text or hash, so a
    text erased and captured again is a new memory and may be proposed again (`an_erased_memory_takes_its_refusal_with_it`).
  - Green: the same command. Commit: `feat(engine): keep a decided proposal from being held again`
- [ ] **7. What was decided, wherever a proposal is shown.** Files: `crates/me-types/src/types/nightly.rs`,
  `crates/me-backend-sqlite/src/store/nightly.rs`, `crates/memory-engine/src/engine/nightly.rs`,
  `crates/memory-engine-cli/src/commands/nightly.rs`, `crates/memory-engine-cli/tests/nightly.rs`.
  - Red: `cargo test -p memory-engine-cli --test nightly --test status` (the second must stay green): `list_and_show_say_what_was_decided_and_when` (applied, rejected,
    reverted, each with its time; table, plain, JSON; `status` prints as before).
  - Change, each member `#[serde(default)]`: `KeptRun.decided: BTreeMap<String, Decision>` by address, for `show <run>`;
    `Proposal.decision: Option<Decision>`; `RunLine.decided: Vec<Decision>`, and `RunLine.held` counts what still waits. In `show`, a held
    line becomes `applied 17/1 (<at>): …`, `rejected …` or `reverted 17/1 (<at>, applied <at>): …`; `list` prints one indented
    `<state> <address> (<at>)` line per decision under its run; plain: `decision=<address> state=<state> at=<at>`. An undecided proposal
    and `status` print as today.
  - Green: the same command. Commit: `feat(cli): show what was decided on a nightly proposal`
- [ ] **8. The routes.** Files: `crates/memory-engine-mcp/src/nightly.rs`, `crates/memory-engine-mcp/tests/nightly.rs`.
  - Red: `cargo test -p memory-engine-mcp --all-features --test nightly`: `a_decision_is_asked_by_its_address` (200 and the `Decision`; 400
    for a path that is none; 404 at an empty address; 409 and the refusal's sentence; 503 while stopping); the three paths join item 1's
    401 test and `NIGHT_PATHS`.
  - Change: `POST /nightly/{apply,reject,revert}/{unit}/{position}`, no body. The step runs as `Nightly::write` runs one (after the session
    starts, under the shutdown fence, finished once begun), behind its own `#[expect]`, through a sibling that returns
    `Result<memory_engine::error::Result<T>, RunError>`: `settled` keeps only an error's class, and the route needs `NotFound` (404), a
    refusal with its sentence (409) and `IndexInconsistent` (500) apart. It does not take the run's mutex.
  - Green: the same command, then `cargo clippy -p memory-engine-mcp --all-targets -- -D warnings`.
    Commit: `feat(mcp): serve apply, reject and revert on the operator listener`
- [ ] **9. The commands.** Files: `crates/memory-engine-cli/src/{main,commands/nightly}.rs`, `crates/memory-engine-cli/tests/nightly.rs`.
  - Red: `cargo test -p memory-engine-cli --test nightly`: `a_decision_is_sent_and_printed` (each act and format, beside a held store
    lock); `a_refusal_prints_its_sentence` (409 and 404: exit 1, controls escaped; a bad address or `--dry-run`: no request sent).
  - Change: `Apply`, `Reject` and `Revert { proposal }` join `Review`; one address parser shared with `show`; one client for both kinds
    of call. They print `applied 17/1 (<at>)`, or the `Decision` as JSON.
  - Green: the same command. Commit: `feat(cli): apply, reject and revert a nightly proposal`
- [ ] **10. The record.** Files: those under Documentation. No executable behaviour: Sphinx holds it.
  - Green: `uv run --locked sphinx-build -b html -W --keep-going -E docs docs/_build`. Commit: `docs(nightly): say how a proposal is decided`

## Documentation

- `docs/design/adr/0022-nightly-derived-job.md`, "As built": the key, the table, what "changed" is, the trace, what revert restores, that
  a source and its pinned copy both stay active, and that ADR-0010's policy and the check of #161 do not run on this path.
- `docs/reference/mcp-server.md`: the three routes and their answers; the key (the listener "takes no token" goes, and so does the help
  text of `--operator-port` in the server's `main.rs`); the way back from schema 24.
- `docs/reference/cli-inspector.md`: the three commands with an example each, `--db` for every `nightly`, the decided lines.
- `docs/reference/api.md`: `decide_proposal`, `operator_key_path`, the new members. `docs/design/schema-evolution-policy.md`: step 24.

## Testing

Store rules in the backend and at the facade, where a dump of every table proves "writes nothing"; the graph, a vector query and the
next unit at the facade; statuses and the key against a served store; output on a real store file. Not tested: another local user
reading the key file, which needs a second account (the test asserts the mode); whether the owner finds the proposals worth applying.

## Verification

- Every command of "Verify" in `AGENTS.md` on the final head, unpiped, `fuzz build` included: the public API of `me-types`, `me-storage`
  and the facade changes. The schema step's tests of `AGENTS.md`.
- Image build: once, after item 1, with the server run as the image's user: `nightly --dry-run` through `podman exec` reads the key and
  is served; the same request from the host without the key is 401.
- By hand, built binaries, a scratch store with two identical captured memories: `nightly`, `apply`, `show`, `list`, `revert`, `apply`
  again (refused); after the way back, a release at schema 19 opens that store, and the upgrade again finds the decisions.

## Decisions for the approver

Each is taken above as recommended; another choice changes the items named. The first is Michaël's own: it amends a line of ADR-0022
that the record marks as the owner's.

1. **Applying a promotion without ADR-0010's gate trace and without the check of #161 (item 4).** ADR-0022 §7 asks for both, and neither
   exists in code. Recommended: Michaël amends §7 for this slice: the owner's `apply` is the gate, the recorded checks are the trace, and
   "As built" names both omissions as owed. Consequence: promotions can be applied now, on the owner's reading of each proposal alone.
   Without that word, item 4 refuses a promotion as unsupported (one rule and its test), and this ships retirements, reject and revert;
   promotions wait for the gates.
2. **The key is asked on every operator route, `run` and `dry-run` included (item 1).** Consequence: every `nightly` command needs `--db`,
   and where the server runs as another user the command goes through `podman exec`; a script that asks for a run today must add `--db`.
   The key proves access to the server's file, not the caller's host: a forwarded connection that carries a copied key is served. The
   ticket's line "refuse a caller that is not the owner on the server's host" is met in that sense only. Other choices: the key on the
   three new routes only, which leaves a run, which rescores, open to any local process under host networking; or a Unix socket with
   peer credentials, which proves the caller's account and changes how every caller reaches the listener.
3. **A table, schema 24 (item 3).** Consequence: a release that changes the store's format; the way back is the existing file to schema
   19, extended, with its test. The other choice, one `config` row per decision, needs no step, but a JSON import would carry rows whose
   unit numbers start again at 1, so an old decision could speak for a new proposal unless the import skips them.
4. **"Changed since the report" is judged on the store as it is (item 4).** No report-time copy exists to compare with, and adding one
   would rewrite kept reports. A memory moved away and back, or expired and restored, counts as unchanged; the other members of a
   promotion's cluster are not checked, since retiring a duplicate proposed by the same unit would otherwise block the promotion.
5. **A promotion leaves its source active beside the pinned copy**, as `promote` does today, so `recall` may show both. Retiring the
   source at apply would be a new rule of ADR-0022 and is left out.
6. **A rejected or reverted proposal is closed**: it cannot be applied later, and the same change is not held again, until the memory
   is erased.
7. **One pull request**, ten commits that can be read one by one. Item 1 can land alone first if the open listener should not wait.

Left out, as no acceptance line needs it: a reason with a reject (free text would need redaction), several proposals at once, a dry run
of apply, decisions in the JSON export, a retention rule for decisions, an event per decision (the row is the one record).
