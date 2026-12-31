//! Per-version migration functions for the `SQLite` schema.
//!
//! Each function applies the DDL delta that advances the schema from version N
//! to N+1. Functions are registered in the `MIGRATIONS` slice in `mod.rs` and
//! are invoked in order by [`super::migrate`].
//!
//! **Invariant**: SQL text in these functions is a *frozen snapshot* of the
//! schema at that version — never reference the live DDL constants from
//! `mod.rs`, which may evolve in future versions.

use me_types::error::StorageError;
use rusqlite::Transaction;

use me_types::error::{MigrationError, Result};

pub(super) fn migrate_v1_to_v2(tx: &Transaction) -> Result<()> {
    // Frozen snapshot of SCOPES_DDL at v2 — do not reference the global constant,
    // which may evolve in future schema versions.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS scopes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            parent_id INTEGER REFERENCES scopes(id),
            label TEXT NOT NULL,
            depth INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_scopes_parent ON scopes(parent_id);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_scopes_parent_label
            ON scopes(parent_id, label);
        -- Insert root scope (sentinel). Only root has parent_id=NULL.
        INSERT OR IGNORE INTO scopes (id, parent_id, label, depth) VALUES (1, NULL, 'root', 0);",
    )
    .map_err(StorageError::backend)?;
    tx.execute_batch(
        "ALTER TABLE facts ADD COLUMN scope_id INTEGER NOT NULL DEFAULT 1;
         ALTER TABLE edges ADD COLUMN scope_id INTEGER NOT NULL DEFAULT 1;
         ALTER TABLE events ADD COLUMN scope_id INTEGER NOT NULL DEFAULT 1;
         ALTER TABLE summaries ADD COLUMN scope_id INTEGER NOT NULL DEFAULT 1;",
    )
    .map_err(StorageError::backend)?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_facts_scope ON facts(scope_id);
         CREATE INDEX IF NOT EXISTS idx_edges_scope ON edges(scope_id);
         CREATE INDEX IF NOT EXISTS idx_events_scope ON events(scope_id);
         CREATE INDEX IF NOT EXISTS idx_summaries_scope ON summaries(scope_id);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// Recreate the FTS5 virtual table and its sync triggers for the v3 schema
/// (inlined frozen snapshot), repopulating from the rebuilt facts table.
pub(super) fn recreate_facts_fts_v3(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS facts_fts USING fts5(
            content,
            content='facts',
            content_rowid='id',
            tokenize='porter unicode61'
        );
        INSERT INTO facts_fts(rowid, content) SELECT id, content FROM facts;",
    )
    .map_err(StorageError::backend)?;
    tx.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS facts_fts_ai AFTER INSERT ON facts BEGIN
            INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content);
        END;
        CREATE TRIGGER IF NOT EXISTS facts_fts_ad AFTER DELETE ON facts BEGIN
            INSERT INTO facts_fts(facts_fts, rowid, content) VALUES ('delete', old.id, old.content);
        END;
        CREATE TRIGGER IF NOT EXISTS facts_fts_au AFTER UPDATE ON facts BEGIN
            INSERT INTO facts_fts(facts_fts, rowid, content) VALUES ('delete', old.id, old.content);
            INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content);
        END;",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// Rebuild tables to add `REFERENCES scopes(id)` on `scope_id` columns.
///
/// `ALTER TABLE` cannot add FK constraints in `SQLite`, so this migration
/// recreates each table with the full column definition. Requires
/// `PRAGMA foreign_keys = OFF` (handled by the migration framework).
///
/// Rebuild order respects FK dependencies: events → facts → edges → summaries.
#[allow(
    clippy::too_many_lines,
    reason = "#926 mapped each rusqlite seam call via `.map_err(StorageError::backend)`, whose line-wrapping pushed this already-long migration fn a few lines over 100 — mechanical verbosity, no added logic"
)]
pub(super) fn migrate_v2_to_v3(tx: &Transaction) -> Result<()> {
    // 1. Drop FTS triggers and virtual table (they reference facts)
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS facts_fts_ai;
         DROP TRIGGER IF EXISTS facts_fts_ad;
         DROP TRIGGER IF EXISTS facts_fts_au;
         DROP TABLE IF EXISTS facts_fts;",
    )
    .map_err(StorageError::backend)?;

    // 2. Rebuild events (no FK deps from other data tables)
    tx.execute_batch(
        "CREATE TABLE events_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp TEXT NOT NULL,
            event_type TEXT NOT NULL,
            payload TEXT NOT NULL DEFAULT '{}',
            source TEXT NOT NULL,
            session_id TEXT,
            scope_id INTEGER NOT NULL DEFAULT 1 REFERENCES scopes(id)
        );
        INSERT INTO events_new (id, timestamp, event_type, payload, source, session_id, scope_id)
            SELECT id, timestamp, event_type, payload, source, session_id, scope_id FROM events;
        DROP TABLE events;
        ALTER TABLE events_new RENAME TO events;",
    )
    .map_err(StorageError::backend)?;

    // 3. Rebuild facts (source_event_id references events)
    tx.execute_batch(
        "CREATE TABLE facts_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            content TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            embedding BLOB NOT NULL,
            fact_type TEXT NOT NULL CHECK(fact_type IN ('episodic', 'semantic', 'procedural')),
            t_created TEXT NOT NULL,
            t_expired TEXT,
            t_valid TEXT,
            t_invalid TEXT,
            source_event_id INTEGER REFERENCES events(id),
            importance REAL NOT NULL DEFAULT 0.5,
            access_count INTEGER NOT NULL DEFAULT 0,
            last_accessed TEXT NOT NULL,
            metadata TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(metadata)),
            scope_id INTEGER NOT NULL DEFAULT 1 REFERENCES scopes(id)
        );
        INSERT INTO facts_new (id, content, content_hash, embedding, fact_type, t_created,
            t_expired, t_valid, t_invalid, source_event_id, importance, access_count,
            last_accessed, metadata, scope_id)
            SELECT id, content, content_hash, embedding, fact_type, t_created,
            t_expired, t_valid, t_invalid, source_event_id, importance, access_count,
            last_accessed, metadata, scope_id FROM facts;
        DROP TABLE facts;
        ALTER TABLE facts_new RENAME TO facts;",
    )
    .map_err(StorageError::backend)?;

    // 4. Rebuild edges (source/target_fact_id reference facts)
    tx.execute_batch(
        "CREATE TABLE edges_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_fact_id INTEGER NOT NULL REFERENCES facts(id),
            target_fact_id INTEGER NOT NULL REFERENCES facts(id),
            relation_type TEXT NOT NULL,
            weight REAL NOT NULL DEFAULT 1.0,
            t_created TEXT NOT NULL,
            t_expired TEXT,
            scope_id INTEGER NOT NULL DEFAULT 1 REFERENCES scopes(id)
        );
        INSERT INTO edges_new (id, source_fact_id, target_fact_id, relation_type, weight,
            t_created, t_expired, scope_id)
            SELECT id, source_fact_id, target_fact_id, relation_type, weight,
            t_created, t_expired, scope_id FROM edges;
        DROP TABLE edges;
        ALTER TABLE edges_new RENAME TO edges;",
    )
    .map_err(StorageError::backend)?;

    // 5. Rebuild summaries (no FK deps from other data tables)
    tx.execute_batch(
        "CREATE TABLE summaries_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            content TEXT NOT NULL,
            embedding BLOB NOT NULL,
            level TEXT NOT NULL CHECK(level IN ('local', 'cluster', 'global')),
            source_fact_ids TEXT NOT NULL DEFAULT '[]',
            created_at TEXT NOT NULL,
            scope_id INTEGER NOT NULL DEFAULT 1 REFERENCES scopes(id)
        );
        INSERT INTO summaries_new (id, content, embedding, level, source_fact_ids,
            created_at, scope_id)
            SELECT id, content, embedding, level, source_fact_ids,
            created_at, scope_id FROM summaries;
        DROP TABLE summaries;
        ALTER TABLE summaries_new RENAME TO summaries;",
    )
    .map_err(StorageError::backend)?;

    // 6+7. Recreate the FTS5 virtual table and its sync triggers.
    recreate_facts_fts_v3(tx)?;

    // 8. Recreate indexes (inlined for v3 — frozen snapshot)
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_events_session ON events(session_id) WHERE session_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp);
        CREATE INDEX IF NOT EXISTS idx_facts_expired ON facts(t_expired);
        CREATE INDEX IF NOT EXISTS idx_facts_type ON facts(fact_type);
        CREATE INDEX IF NOT EXISTS idx_facts_valid ON facts(t_valid, t_invalid);
        CREATE INDEX IF NOT EXISTS idx_facts_hash ON facts(content_hash);
        CREATE INDEX IF NOT EXISTS idx_edges_source ON edges(source_fact_id);
        CREATE INDEX IF NOT EXISTS idx_edges_target ON edges(target_fact_id);
        CREATE INDEX IF NOT EXISTS idx_edges_expired ON edges(t_expired);
        CREATE INDEX IF NOT EXISTS idx_facts_scope ON facts(scope_id);
        CREATE INDEX IF NOT EXISTS idx_edges_scope ON edges(scope_id);
        CREATE INDEX IF NOT EXISTS idx_events_scope ON events(scope_id);
        CREATE INDEX IF NOT EXISTS idx_summaries_scope ON summaries(scope_id);",
    ).map_err(StorageError::backend)?;

    Ok(())
}

/// Add Phase 3b columns: `is_pinned`, `importance_score` on facts,
/// and event envelope fields on events.
pub(super) fn migrate_v3_to_v4(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "ALTER TABLE facts ADD COLUMN is_pinned INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE facts ADD COLUMN importance_score REAL NOT NULL DEFAULT 0.5;",
    )
    .map_err(StorageError::backend)?;
    // Backfill: seed importance_score from base importance for existing rows
    tx.execute("UPDATE facts SET importance_score = importance", [])
        .map_err(StorageError::backend)?;
    tx.execute_batch(
        "ALTER TABLE events ADD COLUMN origin_node_id TEXT NOT NULL DEFAULT 'local';
         ALTER TABLE events ADD COLUMN sequence_id INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE events ADD COLUMN created_at TEXT;",
    )
    .map_err(StorageError::backend)?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_facts_pinned ON facts(is_pinned) WHERE is_pinned = 1;
         CREATE INDEX IF NOT EXISTS idx_facts_importance_score ON facts(importance_score);
         CREATE INDEX IF NOT EXISTS idx_facts_t_valid_due ON facts(t_valid) WHERE t_valid IS NOT NULL AND t_expired IS NULL;
         CREATE INDEX IF NOT EXISTS idx_events_origin_seq ON events(origin_node_id, sequence_id);",
    ).map_err(StorageError::backend)?;
    Ok(())
}

/// Add `event_revision` column for per-event-type envelope versioning.
pub(super) fn migrate_v4_to_v5(tx: &Transaction) -> Result<()> {
    tx.execute_batch("ALTER TABLE events ADD COLUMN event_revision INTEGER NOT NULL DEFAULT 1;")
        .map_err(StorageError::backend)?;
    Ok(())
}

/// Add `surfaced_at` column for tracking when due facts are first returned to consumers.
pub(super) fn migrate_v5_to_v6(tx: &Transaction) -> Result<()> {
    tx.execute_batch("ALTER TABLE facts ADD COLUMN surfaced_at TEXT;")
        .map_err(StorageError::backend)?;
    Ok(())
}

/// Add `archive_manifest` table to track `.pak` archive files.
///
/// The table is created unconditionally (not gated on the `archive` feature)
/// so that schema version is consistent regardless of feature flags. The Rust
/// code that reads/writes this table is gated behind `#[cfg(feature = "archive")]`.
pub(super) fn migrate_v6_to_v7(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS archive_manifest (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            pak_path TEXT NOT NULL,
            created_at TEXT NOT NULL,
            fact_count INTEGER NOT NULL,
            edge_count INTEGER NOT NULL,
            fact_id_min INTEGER NOT NULL,
            fact_id_max INTEGER NOT NULL,
            t_created_min TEXT NOT NULL,
            t_created_max TEXT NOT NULL,
            size_bytes INTEGER NOT NULL,
            blake3_hash TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_archive_manifest_path
            ON archive_manifest(pak_path);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

pub(super) fn migrate_v7_to_v8(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS lineage (
            lineage_id INTEGER PRIMARY KEY AUTOINCREMENT,
            wisdom_fact_id INTEGER NOT NULL REFERENCES facts(id) ON DELETE CASCADE,
            source_fact_ids TEXT NOT NULL CHECK(json_valid(source_fact_ids)),
            provenance TEXT NOT NULL CHECK(json_valid(provenance))
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_lineage_wisdom_fact_id
            ON lineage(wisdom_fact_id);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

pub(super) fn migrate_v8_to_v9(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS activities (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id       TEXT    NOT NULL,
            tool_name        TEXT    NOT NULL,
            args_hash        TEXT    NOT NULL,
            args             TEXT    NOT NULL DEFAULT '{}' CHECK(json_valid(args)),
            result_summary   TEXT,
            outcome_class    TEXT    NOT NULL DEFAULT 'success',
            status           TEXT    NOT NULL DEFAULT 'recorded'
                             CHECK(status IN ('recorded', 'deduplicated', 'ignored', 'promoted')),
            occurrence_count INTEGER NOT NULL DEFAULT 1,
            first_seen       TEXT    NOT NULL,
            last_seen        TEXT    NOT NULL,
            scope_id         INTEGER NOT NULL DEFAULT 1 REFERENCES scopes(id),
            promoted_fact_id INTEGER REFERENCES facts(id)
        );

        CREATE INDEX IF NOT EXISTS idx_activities_session
            ON activities(session_id);
        CREATE INDEX IF NOT EXISTS idx_activities_dedup
            ON activities(session_id, tool_name, args_hash, outcome_class, scope_id);
        CREATE INDEX IF NOT EXISTS idx_activities_scope_recent
            ON activities(scope_id, last_seen DESC);
        CREATE INDEX IF NOT EXISTS idx_activities_status
            ON activities(status);

        CREATE TABLE IF NOT EXISTS session_checkpoints (
            session_id       TEXT PRIMARY KEY,
            scope_path       TEXT,
            summary          TEXT,
            last_activity_id INTEGER REFERENCES activities(id) ON DELETE SET NULL,
            checkpoint_at    TEXT NOT NULL,
            metadata         TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(metadata))
        );

        CREATE INDEX IF NOT EXISTS idx_checkpoints_scope
            ON session_checkpoints(scope_path);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// Converge the `idx_activities_dedup` index to its 5-column form.
///
/// The original v9 schema shipped with a mismatch: the fresh-DB DDL created
/// `idx_activities_dedup` with 4 columns (`session_id, tool_name, args_hash,
/// outcome_class`), while `migrate_v8_to_v9` created it with 5 (appending
/// `scope_id`). The dedup query filters all 5 columns, so fresh-v9 databases
/// got a less-selective index than migrated ones.
///
/// This corrective migration unconditionally drops and recreates the index in
/// the canonical 5-column form. `DROP INDEX IF EXISTS` makes it idempotent and
/// safe regardless of which 4- or 5-column variant a v9 database already has.
pub(super) fn migrate_v9_to_v10(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "DROP INDEX IF EXISTS idx_activities_dedup;
         CREATE INDEX idx_activities_dedup
             ON activities(session_id, tool_name, args_hash, outcome_class, scope_id);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// Add an index on `facts.t_created` for recency/horizon sweeps.
///
/// A bulk backfill (autonomous-agent-project#53) plus any query filtering or
/// ordering by `t_created` (recency scans, memarch #42's horizon sweep) would
/// otherwise full-scan the table. The fresh-init path adds the same index via
/// `INDEXES_DDL`, so fresh and migrated databases converge.
pub(super) fn migrate_v10_to_v11(tx: &Transaction) -> Result<()> {
    tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_facts_created ON facts(t_created);")
        .map_err(StorageError::backend)?;
    Ok(())
}

/// Replace the bare `embed_dim` config key with the `embedding_meta` identity
/// tuple (issue #613, ADR 0015).
///
/// No DDL change — the identity is a `config` row written on the first embedding
/// write, not a column. No data migration: the engine had no users at the v11→v12
/// boundary, so any pre-existing `embed_dim` is **dropped** rather than upgraded
/// (we lack `model`/`provider` to synthesize a full, *correct* tuple — a fabricated
/// `model:"unknown"` would be a wrong identity that #614 would then hard-reject on
/// every subsequent write). The identity is re-established on the next embedding
/// write. The `DELETE` is idempotent (a no-op on a fresh v12 DB that never had the
/// key), and runs inside the migration framework's per-step transaction.
pub(super) fn migrate_v11_to_v12(tx: &Transaction) -> Result<()> {
    tx.execute_batch("DELETE FROM config WHERE key = 'embed_dim';")
        .map_err(StorageError::backend)?;
    Ok(())
}

/// Decode target for the v12 `embedding_meta` config value.
///
/// Deliberately a **migration-local** struct, not `me_types::types::EmbeddingFingerprint`:
/// a future change to the live type's serde shape must not silently alter what this
/// frozen v12→v13 step means (the module's frozen-snapshot invariant). It mirrors the
/// v12-era field set #613 persisted under the `embedding_meta` key.
#[derive(serde::Deserialize)]
struct V12Fingerprint {
    model: String,
    provider: String,
    dim: u64,
    #[serde(default)]
    matryoshka_base_dim: Option<u64>,
    element_type: String,
}

/// Decode a v12 `embedding_meta` config value into the identity it records (no served
/// artifact: that arrived with v15).
///
/// The one decoder of the frozen v12 layout: `migrate_v12_to_v13` folds the value with it, and
/// `embedding_meta::load_recorded` reads an un-migrated v12 store with it, so the two agree.
///
/// # Errors
///
/// `MigrationError::Incompatible` for a corrupt value, or a dimension that overflows `usize`.
pub fn decode_v12_identity(raw: &str) -> Result<me_types::types::EmbeddingFingerprint> {
    let fp: V12Fingerprint = serde_json::from_str(raw).map_err(|e| {
        MigrationError::Incompatible(format!("corrupt embedding_meta during v12->v13: {e}"))
    })?;
    let size = |v: u64, what: &str| {
        usize::try_from(v).map_err(|_| {
            MigrationError::Incompatible(format!("embedding_meta.{what} exceeds usize"))
        })
    };
    Ok(me_types::types::EmbeddingFingerprint {
        model: fp.model,
        provider: fp.provider,
        dim: size(fp.dim, "dim")?,
        matryoshka_base_dim: fp
            .matryoshka_base_dim
            .map(|d| size(d, "matryoshka_base_dim"))
            .transpose()?,
        element_type: fp.element_type,
        served: None,
    })
}

/// Generalize the single `embedding_meta` config value into the `embedding_spaces`
/// registry table (issue #622, ADR 0015 §1 — the degenerate single-space case).
///
/// Unlike v11→v12 (which *dropped* `embed_dim` for lack of a full tuple), the v12
/// `embedding_meta` value is a complete, correct identity, so this migration is
/// **lossless**: it parses that value — via the same serde path `embedding_meta::load`
/// used, so a corrupt value fails identically rather than becoming a fabricated row —
/// and writes it as the single `active` row named `'default'`, then retires the legacy
/// config key. A store that never embedded has no value: the table is created empty and
/// the identity is established lazily on the next embedding write (preserves #613). A
/// corrupt value is a hard error that rolls the step back (version stays 12), never a
/// fabricated identity. Idempotent: the table uses `IF NOT EXISTS` and the framework
/// gates the step on `version < target`.
///
/// Frozen DDL snapshot — never reference the live `TABLES_DDL` constant in `mod.rs`.
pub(super) fn migrate_v12_to_v13(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS embedding_spaces (
            name                TEXT    PRIMARY KEY,
            model               TEXT    NOT NULL,
            provider            TEXT    NOT NULL,
            dim                 INTEGER NOT NULL,
            matryoshka_base_dim INTEGER,
            element_type        TEXT    NOT NULL DEFAULT 'float32',
            status              TEXT    NOT NULL DEFAULT 'active'
                                CHECK(status IN ('active', 'populating', 'deprecated')),
            created_at          TEXT    NOT NULL DEFAULT (datetime('now'))
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_embedding_spaces_one_active
            ON embedding_spaces(status) WHERE status = 'active';",
    )
    .map_err(StorageError::backend)?;

    // Fold a present legacy identity into one active 'default' row. The table was just
    // created empty in this same step, so a plain INSERT cannot conflict (the version
    // gate makes the step run-once) — no ON CONFLICT needed.
    if let Some(raw) = super::get_config(tx, "embedding_meta")? {
        let fp = decode_v12_identity(&raw)?;
        let dim = i64::try_from(fp.dim)
            .map_err(|_| MigrationError::Incompatible("embedding_meta.dim exceeds i64".into()))?;
        let base = fp
            .matryoshka_base_dim
            .map(|d| {
                i64::try_from(d).map_err(|_| {
                    MigrationError::Incompatible(
                        "embedding_meta.matryoshka_base_dim exceeds i64".into(),
                    )
                })
            })
            .transpose()?;
        tx.execute(
            "INSERT INTO embedding_spaces
                 (name, model, provider, dim, matryoshka_base_dim, element_type, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active')",
            rusqlite::params!["default", fp.model, fp.provider, dim, base, fp.element_type],
        )
        .map_err(StorageError::backend)?;
        tx.execute_batch("DELETE FROM config WHERE key = 'embedding_meta';")
            .map_err(StorageError::backend)?;
    }
    Ok(())
}

/// Add the `fact_vectors` table that holds **non-active** embedding spaces' vectors
/// (issue #623, background reconstruction).
///
/// Purely additive — `fact_vectors` starts empty. The active space's vectors stay inline
/// in `facts.embedding` (the authoritative serving store), so there is no data move and no
/// read-path change. `fact_vectors` is populated only by reconstruction: the `populating`
/// space during backfill, and the previous active space (now `deprecated`) retained after a
/// promote for rollback. Frozen DDL snapshot — never reference the live `TABLES_DDL`.
pub(super) fn migrate_v13_to_v14(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS fact_vectors (
            fact_id   INTEGER NOT NULL REFERENCES facts(id) ON DELETE CASCADE,
            space_id  TEXT    NOT NULL REFERENCES embedding_spaces(name) ON DELETE CASCADE,
            embedding BLOB    NOT NULL,
            PRIMARY KEY (fact_id, space_id)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_fact_vectors_space ON fact_vectors(space_id);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// Add the served-artifact columns to `embedding_spaces` (ADR 0015 §1, #1017).
///
/// Purely additive: four nullable columns, no DEFAULT, no CHECK, no data move, so every
/// recorded identity reads back with its served artifact absent (all four NULL; decode
/// rejects a partial row). `ADD COLUMN`, not a table rebuild: rebuilding the parent of
/// `fact_vectors … ON DELETE CASCADE` would delete the retained vectors. Each column is
/// added only if missing, because tests roll a current schema back and re-run the chain.
/// Frozen DDL snapshot — never reference the live `TABLES_DDL`.
pub(super) fn migrate_v14_to_v15(tx: &Transaction) -> Result<()> {
    for (column, decl) in [
        ("artifact_sha256", "TEXT"),
        ("pooling", "TEXT"),
        ("normalization", "TEXT"),
        ("max_input_tokens", "INTEGER"),
    ] {
        let present: bool = tx
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('embedding_spaces') WHERE name = ?1",
                [column],
                |r| r.get(0),
            )
            .map_err(StorageError::backend)?;
        if !present {
            tx.execute_batch(&format!(
                "ALTER TABLE embedding_spaces ADD COLUMN {column} {decl};"
            ))
            .map_err(StorageError::backend)?;
        }
    }
    Ok(())
}

/// Add `fact_tombstones`, the forget retraction's blocks (#1023), and the indexes on the
/// child keys an erasure deletes through (`facts.source_event_id`,
/// `activities.promoted_fact_id`), which SQLite probes on every parent delete.
///
/// Purely additive and `IF NOT EXISTS`, because tests roll a current schema back and
/// re-run the chain. A tombstone outlives its fact and its record (`ON DELETE SET NULL`):
/// it keeps a content hash, never the text. Frozen DDL snapshot — never reference the
/// live `TABLES_DDL`.
pub(super) fn migrate_v15_to_v16(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS fact_tombstones (
    id              INTEGER PRIMARY KEY,
    fact_id         INTEGER UNIQUE REFERENCES facts(id) ON DELETE SET NULL,
    content_hash    TEXT    NOT NULL,
    reason          TEXT,
    forgotten_at    TEXT    NOT NULL,
    record_event_id INTEGER REFERENCES events(id) ON DELETE SET NULL,
    prior_t_expired TEXT,
    prior_t_invalid TEXT
);
CREATE INDEX IF NOT EXISTS idx_fact_tombstones_hash ON fact_tombstones(content_hash);
CREATE INDEX IF NOT EXISTS idx_fact_tombstones_record ON fact_tombstones(record_event_id);
CREATE INDEX IF NOT EXISTS idx_facts_source_event ON facts(source_event_id);
CREATE INDEX IF NOT EXISTS idx_activities_promoted ON activities(promoted_fact_id);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// Add the `embed_queue` table: one row per fact stored without a vector (`embedding = X''`)
/// until the drain embeds it (#1021).
///
/// Purely additive. `IF NOT EXISTS` keeps the step re-runnable, because tests roll a
/// current schema back and re-run the chain. Frozen DDL snapshot — never reference the live
/// `TABLES_DDL`.
pub(super) fn migrate_v16_to_v17(tx: &Transaction) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS embed_queue (
            fact_id         INTEGER PRIMARY KEY REFERENCES facts(id) ON DELETE CASCADE,
            enqueued_at     TEXT    NOT NULL,
            attempts        INTEGER NOT NULL DEFAULT 0,
            next_attempt_at TEXT    NOT NULL,
            last_error      TEXT,
            failed_at       TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_embed_queue_due ON embed_queue(next_attempt_at) WHERE failed_at IS NULL;",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// Add the lifecycle route's tables (#1025): `lifecycle_receipts`, the `(machine, event ID)` key
/// with the body's digest, and `lifecycle_segments`, one row per session segment; the
/// `activities.machine` column and its index; and the expression index the call link reads.
///
/// `activities` gains `machine` by `ADD COLUMN`, only if `pragma_table_info` lacks it, and its
/// dedup index is rebuilt with the column: a machine's call never joins another machine's row.
/// Everything else is `IF NOT EXISTS`, because tests roll a current schema back and re-run the
/// chain. `idx_events_mcp_call` is guarded by `json_valid`, so a malformed payload never fails an
/// insert. Frozen DDL snapshot — never reference the live `TABLES_DDL`.
pub(super) fn migrate_v17_to_v18(tx: &Transaction) -> Result<()> {
    let present: bool = tx
        .query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('activities') WHERE name = 'machine'",
            [],
            |r| r.get(0),
        )
        .map_err(StorageError::backend)?;
    if !present {
        tx.execute_batch("ALTER TABLE activities ADD COLUMN machine TEXT;")
            .map_err(StorageError::backend)?;
    }
    tx.execute_batch(
        "DROP INDEX IF EXISTS idx_activities_dedup;
CREATE INDEX IF NOT EXISTS idx_activities_dedup
    ON activities(session_id, tool_name, args_hash, outcome_class, scope_id, machine);
CREATE INDEX IF NOT EXISTS idx_activities_machine ON activities(machine);

CREATE TABLE IF NOT EXISTS lifecycle_receipts (
    machine     TEXT    NOT NULL,
    event_id    TEXT    NOT NULL,
    body_sha256 BLOB    NOT NULL CHECK(length(body_sha256) = 32),
    received_at TEXT    NOT NULL,
    event_row   INTEGER REFERENCES events(id),
    call_event  INTEGER REFERENCES events(id) ON DELETE SET NULL,
    quarantine  TEXT    CHECK(quarantine IS NULL OR json_valid(quarantine)),
    CHECK((quarantine IS NULL) = (event_row IS NOT NULL)),
    PRIMARY KEY (machine, event_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS lifecycle_segments (
    id          INTEGER PRIMARY KEY,
    machine     TEXT    NOT NULL,
    session_id  TEXT    NOT NULL,
    number      INTEGER NOT NULL,
    start_key   TEXT    NOT NULL,
    last_key    TEXT    NOT NULL,
    received_at TEXT    NOT NULL,
    counts      TEXT    NOT NULL DEFAULT '{}' CHECK(json_valid(counts)),
    main_turns  INTEGER NOT NULL DEFAULT 0,
    final_key   TEXT,
    final_fact  INTEGER REFERENCES facts(id) ON DELETE SET NULL,
    ended_by    TEXT    CHECK(ended_by IN ('session_end', 'session_start', 'gap', 'idle')),
    ended_at    TEXT,
    UNIQUE (machine, session_id, number)
);

CREATE INDEX IF NOT EXISTS idx_lifecycle_receipts_event ON lifecycle_receipts(event_row);
CREATE INDEX IF NOT EXISTS idx_lifecycle_receipts_call ON lifecycle_receipts(call_event);
CREATE INDEX IF NOT EXISTS idx_lifecycle_receipts_quarantine ON lifecycle_receipts(machine) WHERE quarantine IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_lifecycle_segments_open ON lifecycle_segments(received_at) WHERE ended_by IS NULL;
CREATE INDEX IF NOT EXISTS idx_lifecycle_segments_final_fact ON lifecycle_segments(final_fact);
CREATE INDEX IF NOT EXISTS idx_events_mcp_call ON events((CASE WHEN json_valid(payload) THEN json_extract(payload, '$.call') END)) WHERE source = 'mcp';",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// The recall log (#1029, ADR-0020 section 9): one injection row per session-start event that
/// was read, and one uptake row per main-agent completed stop. Two tables and one index, no data
/// move; every statement is `IF NOT EXISTS`, so the step re-runs on a rolled-back fixture.
pub(super) fn migrate_v18_to_v19(tx: &Transaction) -> Result<()> {
    // Frozen snapshot of the v19 objects, never the live DDL constants.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS recall_injections (
    machine     TEXT    NOT NULL,
    event_id    TEXT    NOT NULL,
    session_id  TEXT    NOT NULL,
    source      TEXT,
    project_key TEXT,
    start_key   TEXT    NOT NULL,
    read_at     TEXT    NOT NULL,
    duration_ms INTEGER NOT NULL,
    settings    TEXT    NOT NULL CHECK(json_valid(settings)),
    candidates  TEXT    NOT NULL CHECK(json_valid(candidates)),
    items       TEXT    NOT NULL CHECK(json_valid(items)),
    block_bytes INTEGER NOT NULL,
    status      TEXT    NOT NULL,
    PRIMARY KEY (machine, event_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS recall_uptake (
    machine         TEXT NOT NULL,
    stop_event_id   TEXT NOT NULL,
    session_id      TEXT NOT NULL,
    stop_key        TEXT NOT NULL,
    injection_event TEXT,
    written_at      TEXT NOT NULL,
    PRIMARY KEY (machine, stop_event_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_recall_injections_session ON recall_injections(machine, session_id, start_key);",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// The Home index (#1228): each scope's active facts, newest work first (`t_valid` when it is
/// earlier than the receipt), with the two columns a session start filters on, so that finding a
/// Home's facts reads no fact row. One index, no data move; `downgrade_v25_to_v19.sql` undoes it.
pub(super) fn migrate_v19_to_v20(tx: &Transaction) -> Result<()> {
    // Frozen snapshot of the v20 index, never the live DDL constant.
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_facts_home
    ON facts(scope_id, min(coalesce(t_valid, t_created), t_created) DESC,
    fact_type, json_extract(metadata, '$.\"capture\"'))
    WHERE t_expired IS NULL;",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// The full-text index follows a fact's text and id only (#1250): an update of any other column
/// (a vector, a score, an expiry) no longer deletes and re-adds the whole text. One trigger
/// replaced, no data move; `downgrade_v25_to_v19.sql` undoes it.
pub(super) fn migrate_v20_to_v21(tx: &Transaction) -> Result<()> {
    // Frozen snapshot of the v21 trigger, never the live DDL constant.
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS facts_fts_au;
CREATE TRIGGER facts_fts_au AFTER UPDATE OF id, content ON facts BEGIN
    INSERT INTO facts_fts(facts_fts, rowid, content) VALUES ('delete', old.id, old.content);
    INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content);
END;",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// What the nightly job keeps (#1289): the mark of a segment whose units ran
/// (`lifecycle_segments.dreamt_at`), one report per unit (`nightly_units`) with its index by Home,
/// and the partial index that keeps the outcome count off the rest of the event log. No data move:
/// `ADD COLUMN` only if `pragma_table_info` lacks it and the rest is `IF NOT EXISTS`, because
/// `downgrade_v25_to_v19.sql` leaves all of it in place.
pub(super) fn migrate_v21_to_v22(tx: &Transaction) -> Result<()> {
    let present: bool = tx
        .query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('lifecycle_segments') WHERE name = 'dreamt_at'",
            [],
            |r| r.get(0),
        )
        .map_err(StorageError::backend)?;
    if !present {
        tx.execute_batch("ALTER TABLE lifecycle_segments ADD COLUMN dreamt_at TEXT;")
            .map_err(StorageError::backend)?;
    }
    // Frozen snapshot of the v22 objects, never the live DDL constants.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS nightly_units (
    id     INTEGER PRIMARY KEY,
    run    TEXT    NOT NULL,
    home   INTEGER NOT NULL,
    report TEXT    NOT NULL CHECK(json_valid(report))
);
CREATE INDEX IF NOT EXISTS idx_nightly_units_home ON nightly_units(home, id);
CREATE INDEX IF NOT EXISTS idx_events_outcome ON events(event_type) WHERE event_type = 'OutcomeSignal';",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// The prompts of past sessions, kept for `recall` (#1339): the `prompts` table with its
/// full-text index, triggers and indexes, and the name a forget's tombstone gives its prompt
/// (`fact_tombstones.prompt_event_id`). No data move: the prompts already stored are added by
/// `index-prompts`. `ADD COLUMN` only if `pragma_table_info` lacks it and the rest is `IF NOT
/// EXISTS`, because `downgrade_v25_to_v19.sql` leaves all of it in place.
pub(super) fn migrate_v22_to_v23(tx: &Transaction) -> Result<()> {
    // Frozen snapshot of the v23 objects, never the live DDL constants.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS prompts (
    event_id        INTEGER PRIMARY KEY REFERENCES events(id) ON DELETE CASCADE,
    scope_id        INTEGER NOT NULL REFERENCES scopes(id),
    machine         TEXT    NOT NULL,
    session_id      TEXT    NOT NULL,
    at              TEXT    NOT NULL,
    content         TEXT    NOT NULL,
    content_hash    TEXT    NOT NULL,
    embedding       BLOB,
    embedded_by     TEXT,
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT    NOT NULL,
    last_error      TEXT,
    failed_at       TEXT
);
CREATE VIRTUAL TABLE IF NOT EXISTS prompts_fts USING fts5(
    content,
    content='prompts',
    content_rowid='event_id',
    tokenize='porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS prompts_fts_ai AFTER INSERT ON prompts BEGIN
    INSERT INTO prompts_fts(rowid, content) VALUES (new.event_id, new.content);
END;
CREATE TRIGGER IF NOT EXISTS prompts_fts_ad AFTER DELETE ON prompts BEGIN
    INSERT INTO prompts_fts(prompts_fts, rowid, content) VALUES ('delete', old.event_id, old.content);
END;
CREATE TRIGGER IF NOT EXISTS prompts_fts_au AFTER UPDATE OF event_id, content ON prompts BEGIN
    INSERT INTO prompts_fts(prompts_fts, rowid, content) VALUES ('delete', old.event_id, old.content);
    INSERT INTO prompts_fts(rowid, content) VALUES (new.event_id, new.content);
END;
CREATE INDEX IF NOT EXISTS idx_prompts_home ON prompts(scope_id, at DESC);
CREATE INDEX IF NOT EXISTS idx_prompts_waiting ON prompts(next_attempt_at, event_id) WHERE embedding IS NULL AND failed_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_prompts_stamped ON prompts(embedded_by, next_attempt_at, event_id) WHERE embedding IS NOT NULL OR failed_at IS NOT NULL;",
    )
    .map_err(StorageError::backend)?;
    let present: bool = tx
        .query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('fact_tombstones') WHERE name = 'prompt_event_id'",
            [],
            |r| r.get(0),
        )
        .map_err(StorageError::backend)?;
    if !present {
        tx.execute_batch(
            "ALTER TABLE fact_tombstones
                 ADD COLUMN prompt_event_id INTEGER REFERENCES prompts(event_id) ON DELETE SET NULL;",
        )
        .map_err(StorageError::backend)?;
    }
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_fact_tombstones_prompt
             ON fact_tombstones(prompt_event_id) WHERE prompt_event_id IS NOT NULL;",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// The owner's decisions on the nightly job's held proposals (#1396): one row per decided
/// proposal, by its address; no row means held. `fact_id` is the memory acted on and `made` the
/// pinned copy or the edge, with no foreign key, so that an erasure stays possible. One table,
/// no data move, `IF NOT EXISTS` because `downgrade_v25_to_v19.sql` leaves it in place.
pub(super) fn migrate_v23_to_v24(tx: &Transaction) -> Result<()> {
    // Frozen snapshot of the v24 table, never the live DDL constant.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS nightly_decisions (
    unit        INTEGER NOT NULL,
    position    INTEGER NOT NULL,
    change      TEXT    NOT NULL CHECK(change IN ('promote', 'retire')),
    fact_id     INTEGER NOT NULL,
    decision    TEXT    NOT NULL CHECK(decision IN ('applied', 'rejected')),
    decided_at  TEXT    NOT NULL,
    made        INTEGER,
    reverted_at TEXT,
    trace       TEXT    NOT NULL CHECK(json_valid(trace)),
    PRIMARY KEY (unit, position),
    CHECK((decision = 'applied') = (made IS NOT NULL)),
    CHECK(reverted_at IS NULL OR decision = 'applied')
) WITHOUT ROWID;",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

/// The Home index holds a memory's `source` too (#1431): a session start leaves imported notes out,
/// and finding a Home's memories still reads no fact row. One index replaced, no data move;
/// `downgrade_v25_to_v19.sql` drops it.
pub(super) fn migrate_v24_to_v25(tx: &Transaction) -> Result<()> {
    // Frozen snapshot of the v25 index, never the live DDL constant.
    tx.execute_batch(
        "DROP INDEX IF EXISTS idx_facts_home;
CREATE INDEX idx_facts_home
    ON facts(scope_id, min(coalesce(t_valid, t_created), t_created) DESC,
    fact_type, json_extract(metadata, '$.\"capture\"'), json_extract(metadata, '$.\"source\"'))
    WHERE t_expired IS NULL;",
    )
    .map_err(StorageError::backend)?;
    Ok(())
}
