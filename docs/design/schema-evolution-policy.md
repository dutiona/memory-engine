# Schema Evolution Policy

This document defines the versioning, migration, and backwards-compatibility rules for memory-engine's SQLite schema. It covers four version axes, the migration framework, event envelope versioning, and testing requirements.

## Version Axes

memory-engine tracks four independent version numbers:

| Axis             | Location       | Purpose                          | Example |
| ---------------- | -------------- | -------------------------------- | ------- |
| `schema_version` | `config` table | DDL version of the SQLite schema | `6`     |
| `storage_epoch`  | `config` table | Coarse compatibility gate        | `1`     |
| Crate semver     | `Cargo.toml`   | Rust API compatibility           | `0.1.0` |
| MCP API version  | MCP server     | Wire protocol compatibility      | `1.0`   |

**`schema_version`** is a monotonic integer incremented by each migration. It tracks which DDL changes have been applied. All migrations within the same epoch are forward-compatible.

**`storage_epoch`** is a coarse-grained gate. All schema versions within the same epoch can be migrated forward. Bumping the epoch signals a breaking architectural change (e.g., dropping support for old migrations). The library rejects databases from future epochs with `MemoryError::UnsupportedEpoch`.

## Forward-Only Migration Policy

Migrations are forward-only. There is no rollback code in the library; a step may ship an SQL file with which an operator goes back.

**Rationale:** For an embedded library where consumers control the upgrade timing, forward-only simplifies the migration framework and avoids the complexity of reversible DDL changes (which SQLite makes especially difficult since `ALTER TABLE` is limited). Pre-migration backup provides the safety net.

### Pre-Migration Backup

Before running migrations, a WAL-safe backup can be created via `VACUUM INTO`. This produces an atomic, consistent copy regardless of WAL state (no sidecar `-wal` or `-shm` files).

- **Opt-in:** Pass `backup_dir` in `EngineConfig` to enable. `None` skips backup.
- **File-backed only:** In-memory databases cannot be backed up (returns error).
- **Naming:** `<db_name>.v<current_version>.bak` in the specified directory.

To restore from backup, replace the database file with the backup file.

### Backwards-Compatibility Window

All schema versions within the current epoch are supported by the migration chain. The library:

0. Refuses to open writable an existing SQLite file that holds a schema but no `config` table with `schema_version` (another application's file), before anything writes to it (#1133). Every memory-engine store records `schema_version` from its first init, and that init is one transaction.
1. Reads `storage_epoch` from the config table (defaults to 1 for pre-epoch databases).
2. Rejects future epochs with `UnsupportedEpoch`.
3. Rejects future schema versions with a clear "consider upgrading" error.
4. Runs the migration chain from the stored version to `CURRENT_SCHEMA_VERSION`.

## Migration Framework

Migrations are defined as `(MigrationFn, bool)` tuples in the `MIGRATIONS` array:

```rust
const MIGRATIONS: &[(MigrationFn, bool)] = &[
    (migrate_v1_to_v2, false),   // Add scopes + scope_id
    (migrate_v2_to_v3, true),    // Table rebuild for FK constraints
    (migrate_v3_to_v4, false),   // Add is_pinned, importance_score, envelope
    (migrate_v4_to_v5, false),   // Add event_revision
    (migrate_v5_to_v6, false),   // Add depth_shaping / query diagnostics
];
```

The boolean flag indicates whether `PRAGMA foreign_keys` must be disabled during the migration (required for table-rebuild migrations that `DROP` and recreate tables).

Each migration runs inside a transaction. On failure, the transaction rolls back and the version is NOT bumped.

### How to Add a Migration

1. Write a `migrate_vN_to_vM(tx: &Transaction) -> Result<()>` function with frozen DDL (do not reference live DDL constants).
2. Append `(migrate_vN_to_vM, needs_fk_disable)` to `MIGRATIONS`.
3. Bump `CURRENT_SCHEMA_VERSION` to `M`.
4. Update `TABLES_DDL` (and other live DDL constants) to reflect the new schema.
5. Add a frozen DDL snapshot (`TABLES_VM_DDL`, `init_schema_vM()`) in the test module.
6. Update version assertions in existing tests (e.g., `"N"` to `"M"`).
7. Add specific migration tests: `migrate_vN_to_vM_adds_...`, `fresh_db_creates_vM_schema`.
8. Run `cargo test` — the insta snapshot test will fail with a pending snapshot. Review and accept the new snapshot.
9. Verify all property-based migration tests still pass (they exercise the full chain).
10. If the migration changes the shape of a DTO that the JSON snapshot (or a `.pak`) serializes, `engine_snapshot_serde_shape_is_pinned` (or `archive_pak_serde_shape_is_pinned`) reddens: decide whether an older reader can still consume the new shape, and bump `SNAPSHOT_SCHEMA_VERSION` (or `ARCHIVE_SCHEMA_VERSION`) in `me-types` if not. `CURRENT_SCHEMA_VERSION` does not move them.

### Config-Only Migrations (no DDL delta)

Some migrations change only `config` rows, not table/index/trigger DDL — e.g. **v11→v12**
(#613, ADR 0015), which replaces the bare `embed_dim` config key with the richer
`embedding_meta` identity tuple (`DELETE FROM config WHERE key = 'embed_dim'`; the tuple is
written lazily on the first embedding write, so no backfill). For these:

- Steps 4–5 (live DDL constants, frozen DDL snapshot) are **N/A** — the table shape is
  unchanged, so `TABLES_VM_DDL` would be byte-identical to the prior version.
- **The DDL snapshot does NOT guard a config-only migration.** `deterministic_schema_dump`
  projects only `sqlite_master` (DDL); config rows are invisible to it, and the DDL is
  identical across the bump. The dedicated migration test (e.g.
  `migrate_v11_to_v12_drops_embed_dim`) is therefore the **load-bearing guard** — it must
  inject the legacy config row before migrating so the change is exercised non-vacuously
  ("snapshot green ≠ migration correct").

### Data-Folding DDL Migrations (DDL delta **and** a data move)

**v12→v13** (#622, ADR 0015) is the counterpart: it adds the `embedding_spaces` registry
table (a real DDL delta the snapshots **do** guard) _and_ folds the single `embedding_meta`
config value into one `active` row, then drops the legacy key. For these:

- Steps 4–5 apply: the table lives in the fresh-init `TABLES_DDL` **and** a frozen snapshot
  inside `migrate_v12_to_v13`; a `fresh_vs_migrated_*_converge` test (normalized
  `sqlite_master.sql`, not a raw string compare) asserts the two copies agree.
- The DDL snapshot (`schema_ddl_snapshot_is_stable`, the insta `schema_v*` snapshots,
  `all_nine_indexes_created`) guards the table/index shape, but **not the data move** — a
  green snapshot says nothing about whether a row was lifted. A dedicated round-trip test
  (`migrate_v12_to_v13_roundtrips_fingerprint`) injects the legacy value, migrates, and
  asserts the reconstructed identity is bit-identical and the legacy key is gone, plus
  fresh-store (no fabricated row) and corrupt-value (rolls back, version stays 12) cases.
- **Identity relocation has a blast radius.** Moving the identity out of `config` broke every
  consumer that read/wrote it via raw SQL outside the `embedding_meta` facade — dump/restore,
  the CLI/MCP dim probes, and test seeders. Those were all updated in the same change. When a
  migration moves data between tables/keys, audit _all_ raw readers/writers of the old
  location, not just the facade.
- **The pre-migration reader learns every layout.** `embedding_meta::load_recorded` reads the
  identity read-only at any schema version, before anything migrates (restore and the open-time
  checks use it, #1049, #1065). A migration that moves the identity, or changes the columns it is
  read from, adds its version to that reader's dispatch and a fixture to
  `load_recorded_equals_the_migrated_identity`.

### Purely Additive DDL Migrations (DDL delta, no data move)

**v13→v14** (#623, background reconstruction) is the simplest shape: it adds the
`fact_vectors` table (per-`(fact, space)` vectors for the **non-active** embedding spaces)
plus `idx_fact_vectors_space`, and moves **no** data — `migrate_v13_to_v14` is a single
`execute_batch` of the frozen `CREATE` DDL, registered `(_, false)` (no FK disable).
`facts.embedding` is untouched: it stays the active serving vector, so every existing
reader is unaffected. Only steps 4–5 apply (the table lives in the fresh-init `TABLES_DDL`
**and** a frozen snapshot inside `migrate_v13_to_v14`; the DDL oracles —
`schema_ddl_snapshot_is_stable`, the insta `schema_v*` snapshots, `all_nine_indexes_created`
= **29**, the dump goldens — guard the shape). There is **no** data-move round-trip test
because nothing is folded: `migrate_v13_to_v14_idempotent` and
`fresh_vs_migrated_fact_vectors_converge` (normalized `sqlite_master.sql`) suffice.

**v14→v15** (#1017, the ADR 0015 served artifact) is the additive-*column* shape: four
nullable `embedding_spaces` columns (`artifact_sha256`, `pooling`, `normalization`,
`max_input_tokens`), no DEFAULT, no CHECK, no data move, so every recorded identity reads
back with its served artifact absent (decode rejects a partially set row). It uses `ALTER
TABLE … ADD COLUMN`, never a table rebuild (`embedding_spaces` is the parent of
`fact_vectors … ON DELETE CASCADE`), and adds each column only if `pragma_table_info` lacks
it, because several tests and the CLI's `create_stale_db` roll a current schema back and
re-run the chain. `ADD COLUMN` splices each column into the stored `CREATE TABLE` text with
its own spacing, so `fresh_vs_migrated_embedding_spaces_converge` compares the table on
`PRAGMA table_xinfo` (plus the `CHECK` enumeration and the index text), not on normalized
SQL. Postgres does not mirror these columns yet (#634): `PgBackend` refuses a served
fingerprint with `NotImplemented` rather than dropping it.

**v15→v16** (#1023, the forget retraction) is additive again: one table, `fact_tombstones`,
and four indexes (`idx_fact_tombstones_hash`, `idx_fact_tombstones_record`,
`idx_facts_source_event`, `idx_activities_promoted`), every statement `IF NOT EXISTS`. The
table outlives its rows by design: `fact_id` and `record_event_id` are `ON DELETE SET NULL`,
and a row keeps a content hash, never the text, so an erased forgotten fact stays blocked from
re-import. The last two indexes are the child keys SQLite probes on every parent delete, so an
erasure by machine does not scan `facts` once per deleted event. The oracles are
`fresh_vs_migrated_tombstones_converge`, `migrate_v15_to_v16_is_idempotent_on_a_current_schema`,
the goldens and `all_nine_indexes_created` = **33**. A v15 binary refuses a v16 store; rolling
an image back means restoring the `memory.db.v15.bak` the first open writes.

**v16→v17** (#1021, the deferred-embedding queue) is the additive-table shape again: the
`embed_queue` table (one row per fact waiting for its vector, `fact_id … REFERENCES facts(id)
ON DELETE CASCADE`, with its attempts, next attempt, last error and failed time) plus the
partial index `idx_embed_queue_due ON embed_queue(next_attempt_at) WHERE failed_at IS NULL`,
and no data move. `migrate_v16_to_v17` uses `IF NOT EXISTS` for both, so the step re-runs on
the rolled-back fixtures; `all_nine_indexes_created` = **34**. It also brings a **data
convention** with no DDL: `facts.embedding = X''` (the zero-length BLOB) means "no vector
yet". It satisfies `NOT NULL` without rebuilding `facts`, and it never decodes as a vector
(`deserialize_embedding` stays strict, so a reader that misses its guard fails with
`EmbeddingDimension` rather than scoring a placeholder). Every vector reader filters with one
predicate, `HAS_VECTOR` (`length(embedding) > 0`): brute-force vector search, the HNSW build,
its sidecar and its re-rank fetch, the dedup/cluster/global snapshot, the dream cycle's
selection and dormant resonance; archival never selects a fact without a vector (it hard-deletes
what it archives); an unforget re-indexes only a restored fact that has a vector;
reconstruction retains only real vectors and empties the queue; the sidecar fingerprint counts
the vectorless facts (`vectorless_fact_count`) in a build with `ann`, the only one whose sidecar
holds vectors (#1323); restore re-queues a fact dumped with an empty
embedding. Only the generic hydration maps `X''` to an empty `Fact::embedding`. Postgres does
not mirror the queue yet (#634). A v16 binary refuses a v17 store; rolling an image back means
restoring the `memory.db.v16.bak` the first open writes.

**v17→v18** (#1025, the lifecycle event route) adds two tables and one column, no data move.
`lifecycle_receipts` holds the idempotency key `(machine, event_id)` with the body's SHA-256 and
either the captured event's row or the quarantine's metadata (a `CHECK` makes it exactly one);
`lifecycle_segments` holds one appended row per session segment. `activities` gains a nullable
`machine` column, added by `ALTER TABLE … ADD COLUMN` only when `pragma_table_info` lacks it, and
`idx_activities_dedup` is dropped and rebuilt with it, so two machines never share an activity row
and an erasure by machine can take the rows by it. The seven new indexes are the child keys an
erasure probes, the partial indexes the quarantine count and the idle sweep read, and
`idx_events_mcp_call`, an expression index guarded by `json_valid` that resolves a captured tool
result's call ID. Every statement is `IF NOT EXISTS`, so the step re-runs on the rolled-back
fixtures. The oracles are `migrate_v17_to_v18_adds_the_lifecycle_tables`,
`migrate_v17_to_v18_is_idempotent_on_a_current_schema`, `fresh_vs_migrated_lifecycle_converge`
(the table's columns, the rest on normalized SQL), the goldens and `all_nine_indexes_created` =
**41**. Postgres does not mirror the tables (#634). A v17 binary refuses a v18 store; rolling an
image back means restoring the `memory.db.v17.bak` the first open writes.

**v18→v19** (#1029, the recall log) adds two tables and one index, no data move.
`recall_injections` holds one row per session-start event the context route read, keyed
`(machine, event_id)` so the first read wins, with the retrieval settings, the candidates and the
injected items as JSON columns. `recall_uptake` holds one row per main-agent completed stop of an
ended segment, naming the injection its session held below that stop. Both are keyed by event IDs
and reference no `events` row, so an erasure by machine can take them whatever it deletes. Every
statement is `IF NOT EXISTS`, so the step re-runs on the rolled-back fixture. The oracles are
`migrate_v18_to_v19_adds_the_recall_log`, `migrate_v18_to_v19_is_idempotent_on_a_current_schema`,
`fresh_vs_migrated_recall_log_converge`, the goldens and `all_nine_indexes_created` = **42**.
Postgres does not mirror the tables (#634). A v18 binary refuses a v19 store; rolling an image back
means restoring the `memory.db.v18.bak` the first open writes. Because the step only adds objects,
dropping both tables and setting `schema_version` to 18 also yields a valid v18 store that keeps
every event delivered since; the restore drill does not rehearse that path. That recipe holds only
while no migration step touches data: once a later step rewrites rows, dropping the added tables no
longer reconstructs the prior version.

**v19→v20** (#1228) adds one index, no data move: `idx_facts_home`, each scope's active facts by when their work
happened, with the two columns a session start filters on, so that reading a Home's newest facts, or finding which
full-text matches are the Home's, reads no fact row. The step reads every fact once, on top of the pre-migration copy.
The oracles are `migrate_v19_to_v20_adds_the_home_index`, `fresh_vs_migrated_home_index_converge`, the goldens and
`all_nine_indexes_created` = **43**. A v19 binary refuses a v20 store. Rolling an image back is one
command for this step and the next, below.

**v20→v21** (#1250) replaces one trigger, no data move: `facts_fts_au` fires `AFTER UPDATE OF id, content`, so storing a
vector, a score or an expiry no longer deletes and re-adds the fact's whole text under the write lock. The oracles are
`only_a_text_or_id_update_touches_the_index`, `the_downgrade_gives_back_v19_and_migrates_again`, the converge test above, the
goldens and `tests/fts_in_step_test.rs`, which walks every way a fact's text enters, changes or leaves.

**v21→v22** (#1289, the [nightly job](../reference/mcp-server.md#the-nightly-job)) adds one column, one table and two
indexes, no data move: `lifecycle_segments.dreamt_at`, the mark of a segment whose units ran; `nightly_units`, one kept
report per unit, with `idx_nightly_units_home` on `(home, id)`; and `idx_events_outcome`, a partial index of the outcome
signals, so that counting them does not read the event log. The column is added only when `pragma_table_info` lacks it
and the rest is `IF NOT EXISTS`, because the way back leaves all of it in place. The oracles are
`migrate_v21_to_v22_adds_the_mark_the_reports_and_the_index`, `fresh_vs_migrated_nightly_converge`,
`the_outcome_count_reads_its_index`, `the_downgrade_gives_back_v19_and_migrates_again`,
`the_way_back_refuses_a_schema_it_does_not_know`, the goldens and `all_nine_indexes_created` = **45**. Postgres does not
mirror them. A v21 binary refuses a v22 store.

**v22→v23** (#1339, [the prompts of past sessions](../reference/mcp-server.md#the-prompts-of-past-sessions)) adds one
table with its full-text index, one column and four indexes, no data move: `prompts`, one row per kept prompt event,
which goes with its event (`ON DELETE CASCADE`); `prompts_fts`, an external-content index kept by three triggers, the
update one on `event_id` and `content` only; `idx_prompts_home` on `(scope_id, at DESC)`; `idx_prompts_waiting`, the
prompts with no vector and no refusal by `(next_attempt_at, event_id)`, and `idx_prompts_stamped`, the others by
`(embedded_by, next_attempt_at, event_id)`, the two the drain reads; and
`fact_tombstones.prompt_event_id`, the name a forget gives its prompt as `fact_id` names a memory (`ON DELETE SET
NULL`), with `idx_fact_tombstones_prompt`, unique where set. The prompts already stored are not moved by the step: a
maintenance command adds them. The column is added only when `pragma_table_info` lacks it and the rest is `IF NOT
EXISTS`, because the way back leaves all of it in place. The oracles are
`migrate_v22_to_v23_adds_the_prompts_and_the_tombstone_name`, `fresh_vs_migrated_prompts_converge`,
`a_prompt_goes_with_its_event_and_leaves_the_index_in_step`, `the_downgrade_gives_back_v19_and_migrates_again`, the
goldens and `all_nine_indexes_created` = **49**. Postgres does not mirror them. A v22 binary refuses a v23 store.

Schema 24 (#1396) adds one table, `nightly_decisions`: the owner's decision on a held proposal of the nightly job, one
row by the proposal's address (`unit`, `position`), and no row while it is held. `fact_id` names the memory acted on and
`made` the pinned copy or the edge, with no foreign key, so that an erasure stays possible; the table's checks hold that
an applied decision made something, a rejected one nothing, and only an applied one is reverted. No data move, no
index. The oracles are `migrate_v23_to_v24_adds_the_decisions`, `fresh_vs_migrated_decisions_converge` and
`the_downgrade_gives_back_v19_and_migrates_again`; `all_nine_indexes_created` stays at **49**. Postgres does not mirror
it. A v23 binary refuses a v24 store.

Schema 25 (#1431) replaces one index, no data move: `idx_facts_home` holds a memory's `source` beside its `capture`, so
that a session start, which leaves imported notes out, still finds a Home's memories without reading a fact row. The step
reads every fact once, on top of the pre-migration copy. The oracles are `migrate_v24_to_v25_widens_the_home_index`,
`a_home_full_text_search_reads_no_fact_row`, the goldens and `the_downgrade_gives_back_v19_and_migrates_again`;
`all_nine_indexes_created` stays at **49**. Postgres does not mirror it. A v24 binary refuses a v25 store.

Rolling an image back from 25, 24, 23, 22, 21 or 20 to 19 does not need the `memory.db.v19.bak`, which loses every event delivered
since. With the server stopped:

```bash
sqlite3 -bail memory.db < crates/me-backend-sqlite/src/store/schema/downgrade_v25_to_v19.sql
```

The file says what its exit code means, why `-bail` stays (without it `sqlite3` goes on after a failed statement, and the
refusal of an unknown schema does not hold), and why it also rebuilds the full-text index. It keeps what schema 22 added:
a release at 19 or 21 names its columns and ignores the rest, and dropping the reports would lose the held proposals for
good, since their memories stay marked. It keeps what schema 23 added too, and the decisions of schema 24: an older release ignores that table and can
neither show nor revert a decision, what was pinned or retired stays, and going up again finds the rows. An older release that then erases a machine
still empties that machine's prompts and their index entries, through the events' foreign key and the delete trigger,
and its tombstones still block; going up again finds the table and the column and adds neither. What an older release
does not carry is in its JSON export: no prompts, so no vectors and no retry state, and no name on a prompt's
tombstone. After a restore from one, the prompts are built again from the events and embedded again, forgotten and
erased texts stay hidden, and a prompt forgotten before can no longer be brought back. Whoever needs more stops the
server and copies the store's files before going back.

There is no direct way back from 25 to 24, nor for any other single step. A release at 21 is given the store at 19 and migrates it forward by itself at
its start: its pre-migration copy, where a backup directory is set, then the index of step 20 over every fact. Its read-only commands refuse the store
until it has. Nothing captured since the upgrade is lost.

**The full-text index and its table.** `facts_fts` holds no text of its own, so a write to `facts` that its triggers cannot
see (`SET rowid`, `INSERT OR REPLACE` over an existing row, a table rebuild) must rebuild it in the same transaction. The
first statement below compares the two and fails when they differ ("checksum mismatch for table", or "database disk image
is malformed"); `PRAGMA integrity_check`, and the same command without the rank, do not look at `facts`. It reads every
text, so run it on a copy. The second one repairs:

```sql
INSERT INTO facts_fts(facts_fts, rank) VALUES('integrity-check', 1);
INSERT INTO facts_fts(facts_fts) VALUES('rebuild');
```

## Event Envelope Versioning

Events in the append-only log carry a per-event-type revision via the `event_revision` column.

### How It Works

- **`Event` struct** (read side): Has `event_revision: u16` with `#[serde(default = 1)]`.
- **`NewEvent` struct** (write side): Does NOT have `event_revision`. The store stamps it internally from the `UpcasterRegistry`.
- **On insert:** `EventStore::insert()` writes `registry.latest_revision(event_type)`.
- **On read:** `get()`/`list()` return raw stored data (audit-log semantics). `get_upcasted()`/`list_upcasted()` apply the upcaster chain.

### Raw vs Upcasted Reads

| Method                  | Applies upcasters | Use case                     |
| ----------------------- | ----------------- | ---------------------------- |
| `get(id)`               | No                | Audit log, debugging, replay |
| `list(filter)`          | No                | Audit log, batch export      |
| `get_upcasted(id)`      | Yes               | Application logic            |
| `list_upcasted(filter)` | Yes               | Application logic            |

Raw reads preserve the exact payload that was stored. This is critical for event-sourced systems where the event log is the source of truth.

### UpcasterRegistry

The registry maps `(event_type, from_revision)` to a transformation function:

```rust
let mut registry = UpcasterRegistry::new();
registry.register("Interaction", 1, |mut payload| {
    // Transform v1 payload to v2 format
    payload["schema_version"] = json!("v2");
    Ok(payload)
});
```

Chains are applied sequentially. If an event is at revision 1 and the latest is 3, upcasters `(1->2)` then `(2->3)` run in order. A gap in the chain (e.g., `2->3` registered but `1->2` missing) returns `MemoryError::Migration`.

### How to Add an Upcaster

1. Identify the event type and the payload change.
2. Register the upcaster in the `UpcasterRegistry` before constructing `EngineConfig`:
   ```rust
   let mut registry = UpcasterRegistry::new();
   registry.register("EventType", current_revision, |payload| {
       // Transform payload
       Ok(transformed)
   });
   config.upcaster_registry = registry;
   ```
3. Add tests in `events.rs`: insert at old revision (via empty registry), read with new registry, verify transformation.
4. The next schema migration should update the `event_revision` DEFAULT if the new revision should be the baseline for fresh databases.

### Replay Contract

Upcasting must produce **semantically equivalent** results — the upcasted payload should be interpretable by application logic the same way as a natively-written payload at the target revision. Exact byte-level equality is not required (field ordering may differ), but the semantic content must be identical.

## Testing Requirements

### Schema Snapshot (insta)

The `schema_v11_snapshot` test captures the complete DDL of a fresh database via a deterministic projection (sorted by type+name, whitespace-normalized). This snapshot:

- Breaks when any DDL constant changes (catches unintentional schema drift).
- Is version-controlled alongside the code.
- Must be reviewed and accepted after any schema change.

### Property-Based Tests (proptest)

Three property-based tests verify migration invariants across random inputs:

| Test                                      | Property                                                       |
| ----------------------------------------- | -------------------------------------------------------------- |
| `migration_preserves_event_count`         | Event count is identical before and after full migration chain |
| `migration_preserves_fact_content_hashes` | Content hashes survive the full migration chain unchanged      |
| `migration_v1_to_v5_fk_integrity`         | `PRAGMA foreign_key_check` is clean after migration            |

### Frozen DDL Snapshots

Each major schema version has a complete, standalone DDL snapshot in the test module (`init_schema_v1`, `init_schema_v2`, `init_schema_v4`, `init_schema_v5`). These depend on NO live DDL constants, preventing fixture drift when tables evolve.

This allows migration tests to start from any historical version and verify the migration chain produces the correct result.

## PostgreSQL Backend — a Fresh Chain (#633)

The above governs the **SQLite** schema. The `PgBackend` (`backend-postgres` feature, #633; carved into its own `me-backend-postgres` crate, Wave 2 #816 / S2) does **not** replay the SQLite per-version migrations. Postgres is born at the **v14 logical shape**, so its migration chain is **fresh**: a single `v0→v1` step (`me-backend-postgres/src/migrations.rs`) that materializes the current logical schema natively — real FK constraints (no FK-rebuild hack), `GENERATED ALWAYS AS IDENTITY` ids, a `tsvector` `GENERATED` column + GIN index (replacing the FTS5 virtual table + its three sync triggers), `vector(N)` pgvector columns, `timestamptz` / `jsonb` / `boolean`, and the partial single-active-space unique index.

**Version numbering is logical-equivalence, not numeric-equality:** `CURRENT_PG_SCHEMA_VERSION = 1`, **not** 14. SQLite is at 14 because it evolved through 13 prior physical states; PG starts at the v14 _logical_ shape, so its physical chain begins at 1. **Do not "sync" the two numbers.** When the PG schema later evolves, append a `v1→v2` step — never rewrite the frozen v1 DDL (same frozen-snapshot invariant as SQLite). The `storage_epoch` is shared (a logical gate, identical across backends). The portable formats are numbered apart from either backend's chain: a JSON snapshot's `schema_version` is `me_types::types::inspect::SNAPSHOT_SCHEMA_VERSION` and a `.pak`'s is `ARCHIVE_SCHEMA_VERSION`, each stamped on write and checked on read from that one constant, so a snapshot dumped by a Postgres engine is gated on the same scale as one dumped by SQLite (#977, #976).

Logical equivalence to the live SQLite v14 schema is enforced by a **schema-parity introspection test** (gated, testcontainer-backed) that asserts the table set, per-table column types, the CHECK enumerations, the partial unique index predicate, the `fact_vectors` composite PK + `ON DELETE CASCADE`, the `facts.id` IDENTITY, and the generated `content_tsv` + GIN index against a real Postgres.

> **#635 note:** the v1 chain runs in ONE transaction (Postgres DDL is transactional). `CREATE INDEX CONCURRENTLY` (a natural choice for the deferred HNSW vector index) **cannot** run inside a transaction, so #635 must issue it outside this chain.
