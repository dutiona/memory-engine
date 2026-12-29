use std::path::Path;

use memory_engine::traits::EmbeddingProvider;
use memory_engine::{MemoryEngine, MemoryError, StoreLock, StoreLockError};
use memory_engine_embed::HttpEmbeddingProvider;

use crate::commands::embedding_args::EmbeddingArgs;

/// Peek the embedding dimension from an existing `SQLite` database.
///
/// What the store records, read at its own schema version without migrating it
/// ([`read_recorded_embedding`](memory_engine::read_recorded_embedding)): the identity's `dim`,
/// or the bare `embed_dim` of a store whose facts all wait for their vectors (#1021). Errors if
/// neither is present — a database that was created but never had a fact written has no
/// recorded dimension; write commands that know the dimension from their input (e.g.
/// `add-fact`'s `--embedding`) should use [`open_engine_writable_with_dim`] instead of peeking.
///
/// Distinct from the import path's snapshot-header reader (see
/// `peek_embed_dim_from_snapshot` in `commands::import`).
///
/// Exposed so the `consolidate` command can size the LLM backend's HTTP embedder to
/// the database's embedding dimension. (`db` is a private module, so this is not part
/// of any public API.)
pub fn peek_embed_dim_from_db(path: &Path) -> anyhow::Result<usize> {
    memory_engine::read_recorded_embedding(path)?
        .dim()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "database records no embedding dimension: it holds no fact, not even one waiting \
                 for its vector (a store of captured events only), or it is not a memory-engine \
                 database. This command needs a dimension; stats, dump, erase and relane work \
                 without one on a store at this binary's schema, and a first fact gives the store one"
            )
        })
}

/// A transient read-only connection, for a look at a database that no engine opens.
fn peek(path: &Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

/// Peek the live `schema_version` from an existing database's `config` table.
///
/// Opens a transient read-only connection and reads the version **without**
/// opening the engine — the engine's read-only build validates the schema and
/// the writable build migrates, so neither can inspect a stale database. Used by
/// the `migrate` / `schema` operator commands to decide whether to migrate.
pub fn peek_schema_version_from_db(path: &Path) -> anyhow::Result<u32> {
    anyhow::ensure!(
        path.is_file(),
        "database not found (or is a directory): {}",
        path.display()
    );

    let conn = peek(path)?;
    let raw: String = conn
        .query_row(
            "SELECT value FROM config WHERE key = 'schema_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "database has no schema_version in config table — is this a memory-engine database? ({e})"
            )
        })?;
    raw.parse()
        .map_err(|_| anyhow::anyhow!("invalid schema_version value in config table: {raw:?}"))
}

/// Whether the memory service has written the database at `path` (#1277): every tool call leaves
/// an event of source `mcp`, and every captured or uploaded event a row in `lifecycle_receipts`.
///
/// A store without that table is from before schema 18, which brought capture, so its events
/// decide. A program that writes through the library's capture API counts as the service, but for
/// the bootstrap, whose every event says so in its `client_version` (#1172).
pub fn written_by_the_service(path: &Path) -> anyhow::Result<bool> {
    let conn = peek(path)?;
    let answer = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, bool>(0));
    let called = answer("SELECT EXISTS (SELECT 1 FROM events WHERE source = 'mcp')")?;
    let captures = answer(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'lifecycle_receipts')",
    )?;
    if called || !captures {
        return Ok(called);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM lifecycle_receipts r LEFT JOIN events e ON e.id = r.event_row
              WHERE CASE WHEN json_valid(e.payload)
                         THEN json_extract(e.payload, '$.client_version') END
                    NOT GLOB ?1 || '*' IS NOT FALSE)",
        [memory_engine::bootstrap::CLIENT],
        |row| row.get(0),
    )?)
}

/// Open a `MemoryEngine` in **read-only** mode.
///
/// Uses the library's `read_only` config flag so the connection pool
/// never acquires a write lock and never runs migrations.
pub fn open_engine(path: &Path) -> anyhow::Result<MemoryEngine> {
    let embed_dim = peek_embed_dim_from_db(path)?;
    let engine = MemoryEngine::builder(embed_dim)
        .path(path.to_path_buf())
        .read_only(true)
        .build()?;
    Ok(engine)
}

/// [`open_engine`] for a command that reads no vector (`stats`, `dump`): a store that records no
/// embedding dimension (events and no fact, #1229) opens at a runtime dimension of 1 that nothing
/// is written at, as the engine is read-only.
pub fn open_engine_event_log(path: &Path) -> anyhow::Result<MemoryEngine> {
    ensure_store_exists(path)?;
    let embed_dim = memory_engine::read_recorded_embedding(path)?
        .dim()
        .unwrap_or(1);
    Ok(MemoryEngine::builder(embed_dim)
        .path(path.to_path_buf())
        .read_only(true)
        .build()?)
}

/// The author denylist (#1356), for a command that stores a text: loaded with its other input, before
/// the store lock, so a list that cannot be read refuses the run with nothing opened. It says how
/// many names are in effect, none included, so a shell without the variable is not mistaken for one
/// with it. A command that stores no text opens without a list and never reads the file.
pub fn load_denylist() -> anyhow::Result<Vec<String>> {
    use memory_engine::DenylistState;
    let literals = memory_engine::bootstrap::load_secret_denylist()
        .map_err(|e| anyhow::anyhow!("failed to load the author denylist: {e}"))?;
    let (names, ignored) = match DenylistState::of(&literals) {
        DenylistState::Names { in_effect, ignored } => (in_effect, ignored),
        _ => (0, 0),
    };
    let ignored = match ignored {
        0 => String::new(),
        n => format!(", {n} ignored (shorter than 4 bytes)"),
    };
    eprintln!("redaction: built-in rules and {names} hidden names{ignored}");
    Ok(literals)
}

/// A writable engine together with the store lock it holds (ADR-0020 §8).
///
/// Every command that opens the store writable goes through this module, so none can open
/// it beside a running server. The engine drops before the lock.
pub struct Writable {
    engine: MemoryEngine,
    _lock: StoreLock,
}

impl std::ops::Deref for Writable {
    type Target = MemoryEngine;
    fn deref(&self) -> &MemoryEngine {
        &self.engine
    }
}

impl std::ops::DerefMut for Writable {
    fn deref_mut(&mut self) -> &mut MemoryEngine {
        &mut self.engine
    }
}

/// Take the store lock for the database at `path`, or refuse while another process (a
/// running server, another maintenance command) holds it.
///
/// # Errors
///
/// The store is held, or its lock file cannot be opened.
pub fn lock_store(path: &Path) -> anyhow::Result<StoreLock> {
    StoreLock::acquire(path).map_err(|e| match e {
        StoreLockError::Held { .. } => anyhow::anyhow!("{e}: stop the memory-engine server first"),
        StoreLockError::Io { .. } => e.into(),
    })
}

pub fn ensure_store_exists(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.is_file(),
        "database not found (or is a directory): {}",
        path.display()
    );
    Ok(())
}

/// Open a `MemoryEngine` with **write** capability, peeking the dimension from
/// the existing store.
///
/// Used by every command that mutates a previously-embedded database, does not already know
/// its embedding dimension and embeds nothing — e.g. `record-outcome` and `migrate`.
/// `consolidate` checks the store under the lock first, then uses [`open_locked`]. A command
/// that embeds opens through [`open_engine_writable_with_embedder`]; `add-fact`, which knows its dimension from its
/// input, uses [`open_engine_writable_with_dim`]. Sets `backup_dir` next to the
/// database so any schema migration creates a WAL-safe backup first. The store lock is
/// taken before the store is read at all.
pub fn open_engine_writable(path: &Path) -> anyhow::Result<Writable> {
    ensure_store_exists(path)?;
    let lock = lock_store(path)?;
    open_locked(path, lock, None)
}

/// [`open_engine_writable`] under a store lock already taken.
pub fn open_locked(
    path: &Path,
    lock: StoreLock,
    denylist: Option<Vec<String>>,
) -> anyhow::Result<Writable> {
    let embed_dim = peek_embed_dim_from_db(path)?;
    build_writable(path, embed_dim, None, lock, denylist)
}

/// Refuse a store from an older schema (run `migrate`) instead of migrating it. Call it under the
/// store lock, so no other process migrates the store between the check and the open.
fn ensure_current_schema(path: &Path) -> anyhow::Result<()> {
    let live = peek_schema_version_from_db(path)?;
    let current = memory_engine::CURRENT_SCHEMA_VERSION;
    anyhow::ensure!(
        live == current,
        "schema_version {live}, this binary needs {current}: run migrate first"
    );
    Ok(())
}

/// [`open_engine_writable`] for a command that embeds nothing, so it also opens a store that
/// records no embedding dimension (events and no fact, #1229): at a runtime dimension of 1 that
/// nothing is written at. The flag is true for that fallback, and the caller must not flush a
/// snapshot sidecar then, since the index it would write is not the store's.
///
/// With `migrate` a store from an older schema is migrated as [`open_engine_writable`] does,
/// unless it records no dimension; without it, or for such a store, an older schema is refused
/// (run `migrate`) and nothing is written but the command's own change. The lock is taken before
/// the store is read at all.
pub fn open_engine_writable_or_event_log(
    path: &Path,
    migrate: bool,
    denylist: Option<Vec<String>>,
) -> anyhow::Result<(Writable, bool)> {
    ensure_store_exists(path)?;
    let lock = lock_store(path)?;
    let recorded = memory_engine::read_recorded_embedding(path)?.dim();
    if !migrate || recorded.is_none() {
        ensure_current_schema(path)?;
    }
    let engine = build_writable(path, recorded.unwrap_or(1), None, lock, denylist)?;
    Ok((engine, recorded.is_none()))
}

/// Open a `MemoryEngine` with **write** capability using an explicitly known
/// dimension, **without** peeking the database.
///
/// For `add-fact`, which derives the dimension from its `--embedding` length, so it works against a
/// freshly-created, never-embedded database that has no recorded dimension yet.
/// If the database *was* previously embedded at a different dimension, the
/// engine's open path rejects the mismatch against the recorded one.
///
/// A `declared` identity (`add-fact`'s pre-computed vector, #1060) must equal the one the
/// store records, checked read-only before anything migrates (#1065); a blank store accepts
/// any.
pub fn open_engine_writable_with_dim(
    path: &Path,
    embed_dim: usize,
    declared: Option<memory_engine::EmbeddingFingerprint>,
    denylist: Option<Vec<String>>,
) -> anyhow::Result<Writable> {
    ensure_store_exists(path)?;
    let lock = lock_store(path)?;
    build_writable(path, embed_dim, declared, lock, denylist)
}

/// Open an existing store writable for a command that embeds: take the lock, read the dimension
/// (`embed_dim`, else what the store records), build the embedder at it, then open with the
/// embedder's identity declared, so a store that records another identity is refused read-only
/// before anything migrates it (#1132), as the server does (#1126). The lock still comes before
/// the first read of the store.
///
/// # Errors
///
/// As [`open_engine_writable`], the embedder's own build errors, and `embedding identity check
/// failed` when the store records another identity.
pub async fn open_engine_writable_with_embedder(
    path: &Path,
    embed_dim: Option<usize>,
    embed: &EmbeddingArgs,
    denylist: Option<Vec<String>>,
) -> anyhow::Result<(Writable, HttpEmbeddingProvider)> {
    ensure_store_exists(path)?;
    let lock = lock_store(path)?;
    open_locked_with_embedder(path, lock, embed_dim, embed, denylist).await
}

/// [`open_engine_writable_with_embedder`] under a store lock already taken.
pub async fn open_locked_with_embedder(
    path: &Path,
    lock: StoreLock,
    embed_dim: Option<usize>,
    embed: &EmbeddingArgs,
    denylist: Option<Vec<String>>,
) -> anyhow::Result<(Writable, HttpEmbeddingProvider)> {
    let dim = match embed_dim {
        Some(dim) => dim,
        None => peek_embed_dim_from_db(path)?,
    };
    let embedder = embed.build_required_blocking(dim).await?;
    let declared = EmbeddingProvider::fingerprint(&embedder);
    let engine =
        build_writable(path, dim, Some(declared), lock, denylist).map_err(|e| match e
            .downcast_ref::<MemoryError>()
        {
            Some(
                MemoryError::EmbeddingModelMismatch { .. } | MemoryError::EmbeddingDimension { .. },
            ) => {
                anyhow::anyhow!("embedding identity check failed: {e}")
            }
            _ => e,
        })?;
    Ok((engine, embedder))
}

/// Create a new store at `path` (the `--create` paths of `batch-ingest` and `bootstrap`),
/// holding its lock from before the file exists.
pub fn create_engine(
    path: &Path,
    embed_dim: usize,
    denylist: Option<Vec<String>>,
) -> anyhow::Result<Writable> {
    let lock = lock_store(path)?;
    ensure_store_absent(path)?;
    let mut builder = MemoryEngine::builder(embed_dim).path(path.to_path_buf());
    if let Some(literals) = denylist {
        builder = builder.denylist(literals);
    }
    Ok(Writable {
        engine: builder.build()?,
        _lock: lock,
    })
}

/// Refuse `--create` over an existing database. Callers check early, before building their
/// embedder; [`create_engine`] checks again under the lock, which another `--create` may
/// have released after making the file.
pub fn ensure_store_absent(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        !path.exists(),
        "database {} already exists — remove it first or omit --create",
        path.display()
    );
    Ok(())
}

fn build_writable(
    path: &Path,
    embed_dim: usize,
    declared: Option<memory_engine::EmbeddingFingerprint>,
    lock: StoreLock,
    denylist: Option<Vec<String>>,
) -> anyhow::Result<Writable> {
    let backup_dir = path.parent().map(Path::to_path_buf);
    let mut builder = MemoryEngine::builder(embed_dim).path(path.to_path_buf());
    if let Some(dir) = backup_dir {
        builder = builder.backup_dir(dir);
    }
    if let Some(identity) = declared {
        builder = builder.declared_identity(identity);
    }
    if let Some(literals) = denylist {
        builder = builder.denylist(literals);
    }
    Ok(Writable {
        engine: builder.build()?,
        _lock: lock,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    // --- written_by_the_service ---

    #[test]
    fn a_store_from_before_capture_is_judged_on_its_events() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("old.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE events (source TEXT); INSERT INTO events VALUES ('bootstrap');",
        )
        .unwrap();
        assert!(!written_by_the_service(&path).unwrap());
        conn.execute_batch("INSERT INTO events VALUES ('mcp')")
            .unwrap();
        assert!(written_by_the_service(&path).unwrap());
    }

    // --- peek_embed_dim_from_db ---

    #[test]
    fn peek_embed_dim_from_db_nonexistent_path_returns_error() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.db");
        let err = peek_embed_dim_from_db(&missing).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not found") || msg.contains("directory"),
            "expected 'not found' or 'directory' in error, got: {msg}"
        );
    }

    #[test]
    fn peek_embed_dim_from_db_non_sqlite_file_returns_error() {
        // `std::fs::write` closes the file handle before SQLite opens the path,
        // avoiding file-locking conflicts on Windows (per gemini review).
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("garbage.db");
        std::fs::write(&path, b"this is not a sqlite database\n").unwrap();
        // A non-SQLite file opens lazily, then the config-table query fails with
        // the rusqlite "not a database" error — pin that, not just any Err.
        let err = peek_embed_dim_from_db(&path).unwrap_err();
        assert!(
            err.to_string().contains("not a database"),
            "expected 'not a database', got: {err}"
        );
    }

    #[test]
    fn peek_embed_dim_from_db_fresh_engine_no_embedding_returns_error() {
        // A freshly created engine with no facts yet records no dimension.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("fresh.db");
        let engine = memory_engine::MemoryEngine::builder(4)
            .path(db_path.clone())
            .build()
            .unwrap();
        drop(engine);

        let err = peek_embed_dim_from_db(&db_path).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("holds no fact") && msg.contains("stats, dump, erase and relane"),
            "expected the cause and the commands that work in the error, got: {msg}"
        );
    }

    #[tokio::test]
    async fn a_store_whose_facts_all_wait_has_its_dimension() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("waiting.db");
        let mut engine = memory_engine::MemoryEngine::builder(4)
            .path(db_path.clone())
            .build()
            .unwrap();
        engine
            .add_fact_deferred(&memory_engine::AddFactRequest {
                content: "waits for its vector".into(),
                fact_type: memory_engine::FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: None,
            })
            .await
            .unwrap();
        engine.close().await.unwrap();

        assert_eq!(peek_embed_dim_from_db(&db_path).unwrap(), 4);
    }

    #[tokio::test]
    async fn the_event_log_opens_fall_back_only_when_no_dimension_is_recorded() {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join("bare.db");
        drop(
            memory_engine::MemoryEngine::builder(4)
                .path(bare.clone())
                .build()
                .unwrap(),
        );
        assert_eq!(open_engine_event_log(&bare).unwrap().embed_dim(), 1);
        let (engine, event_only) = open_engine_writable_or_event_log(&bare, true, None).unwrap();
        assert_eq!((engine.embed_dim(), event_only), (1, true));
        drop(engine);
        assert_eq!(
            memory_engine::read_recorded_embedding(&bare).unwrap(),
            memory_engine::RecordedEmbedding::Nothing,
            "the fallback is never recorded"
        );

        let waiting = dir.path().join("waiting.db");
        let mut engine = memory_engine::MemoryEngine::builder(4)
            .path(waiting.clone())
            .build()
            .unwrap();
        engine
            .add_fact_deferred(&memory_engine::AddFactRequest {
                content: "waits for its vector".into(),
                fact_type: memory_engine::FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: None,
            })
            .await
            .unwrap();
        engine.close().await.unwrap();
        assert_eq!(open_engine_event_log(&waiting).unwrap().embed_dim(), 4);
        for migrate in [true, false] {
            let (engine, event_only) =
                open_engine_writable_or_event_log(&waiting, migrate, None).unwrap();
            assert_eq!((engine.embed_dim(), event_only), (4, false));
        }
    }

    // --- peek_schema_version_from_db ---

    #[test]
    fn peek_schema_version_from_db_nonexistent_path_returns_error() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.db");
        let err = peek_schema_version_from_db(&missing).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not found") || msg.contains("directory"),
            "expected 'not found' or 'directory' in error, got: {msg}"
        );
    }

    #[test]
    fn peek_schema_version_from_db_non_sqlite_file_returns_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("garbage.db");
        std::fs::write(&path, b"not a real database\n").unwrap();
        // Wrapped as "… is this a memory-engine database? (… not a database …)".
        let err = peek_schema_version_from_db(&path).unwrap_err();
        assert!(
            err.to_string().contains("not a database"),
            "expected 'not a database', got: {err}"
        );
    }

    #[test]
    fn peek_schema_version_from_db_valid_engine_returns_current_version() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");
        let engine = memory_engine::MemoryEngine::builder(4)
            .path(db_path.clone())
            .build()
            .unwrap();
        drop(engine);

        let version = peek_schema_version_from_db(&db_path).unwrap();
        assert_eq!(version, memory_engine::CURRENT_SCHEMA_VERSION);
    }

    // --- the store lock (ADR-0020 §8) ---

    #[test]
    fn a_writable_open_refuses_while_the_store_is_locked() {
        let dir = TempDir::new().unwrap();
        let existing = dir.path().join("existing.db");
        drop(
            memory_engine::MemoryEngine::builder(4)
                .path(existing.clone())
                .build()
                .unwrap(),
        );
        let fresh = dir.path().join("fresh.db");
        let _a = StoreLock::acquire(&existing).unwrap();
        let _b = StoreLock::acquire(&fresh).unwrap();
        for err in [
            open_engine_writable_with_dim(&existing, 4, None, None)
                .err()
                .unwrap(),
            create_engine(&fresh, 4, None).err().unwrap(),
        ] {
            assert!(
                err.to_string()
                    .contains("stop the memory-engine server first"),
                "{err}"
            );
        }
        assert!(!fresh.exists(), "a refused create must create no database");
    }

    #[test]
    fn create_refuses_a_store_that_appeared_before_its_lock() {
        // Another `--create` can finish between a caller's early check and this lock.
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("memory.db");
        drop(
            memory_engine::MemoryEngine::builder(4)
                .path(db.clone())
                .build()
                .unwrap(),
        );
        let err = create_engine(&db, 4, None).err().unwrap();
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    // --- #622: the dimension of a recorded identity ---

    #[test]
    fn peek_reads_dim_from_a_recorded_identity() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("peek.db");
        let engine = memory_engine::MemoryEngine::builder(8)
            .path(path.clone())
            .build()
            .unwrap();
        let request = memory_engine::AddFactRequest {
            content: "recorded".into(),
            fact_type: memory_engine::FactType::Semantic,
            source_event_id: None,
            scope: None,
            opts: None,
        };
        let identity = memory_engine::EmbeddingFingerprint::new("m", "tei", 8);
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(engine.add_fact_precomputed(&request, vec![0.5; 8], &identity, None))
            .unwrap();
        drop(engine);
        assert_eq!(peek_embed_dim_from_db(&path).unwrap(), 8);
    }
}
