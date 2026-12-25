//! The default, in-process `SQLite` implementation of the storage port (#630).
//!
//! `SqliteBackend` is the sole owner of every `SQLite`-private concern — the
//! read-pool/write-mutex `ConnectionPool` and the event [`UpcasterRegistry`] —
//! and the bounded-trait impls in this module's siblings are a thin, uniform
//! delegation layer over two primitives: `SqliteBackend::block_read` and
//! `SqliteBackend::block_write`, which encapsulate *"acquire a connection and run
//! a sync `rusqlite` closure on a blocking thread"*.
//!
//! ## Why delegation, not absorption
//!
//! The concrete `src/store/*` structs and `src/search/*` free functions stay the
//! SQL's single source of truth (and keep their fast in-process unit tests). This
//! backend *adapts* them: it owns connections and re-homes the borrow→own and
//! sync→async concerns. `#634`'s `PgBackend` reuses none of these bodies, so the
//! SQL must stay below the seam, not be welded into `impl FactGraph`.
//!
//! ## Seam invariants
//!
//! - **Conn selection (D-design):** read methods → `ConnectionPool::read`; write
//!   methods → `ConnectionPool::try_write` (so a read-only pool rejects writes
//!   with [`MemoryError::ReadOnly`] — Key Design Decision #6, preserved for free).
//! - **No driver type crosses the seam (D4):** a `rusqlite` failure is mapped at
//!   its call site via [`StorageError::backend`] into [`MemoryError::Storage`]
//!   wrapping [`StorageError::Backend`], so no driver type ever reaches the seam (#926).
//!   Semantic variants (`NotFound`, `Migration`, `EmbeddingDimension`, `Conflict`,
//!   `ReadOnly`, `Internal`, …) already have a precise home and pass through.
//! - **Async (D1):** the backend is async-native — `spawn_blocking` needs a tokio
//!   runtime, which is now non-optional (the engine has no synchronous path). The
//!   former `#[cfg(feature = "async")]` gating was removed in #702.
//! - **HNSW (D3):** `vector_search` is brute-force here; HNSW ownership + its
//!   engine-owned dispatch policy move into the backend in `#631`.
//! - **Atomicity (H5):** every trait method is an *independent* write — the engine
//!   composes multi-store transactions *above* this seam, untouched by `#630`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::pool::ConnectionPool;
#[cfg(feature = "ann")]
use crate::search::ann::HnswStrategy;
use crate::search::strategy::SearchConfig;
#[cfg(feature = "ann")]
use crate::search::strategy::VectorSearchStrategy as _;
use crate::store::upcaster::UpcasterRegistry;
use me_types::error::StorageError;
use me_types::error::{MemoryError, Result};

#[cfg(feature = "archive")]
mod cold_storage;
mod consolidation;
mod convert;
mod event_log;
mod graph;
mod lifecycle;
#[cfg(test)]
mod realization;
mod retraction;
mod schema;
mod search_index;
mod session;

/// The default, in-process `SQLite` implementation of [`StorageBackend`](me_storage::StorageBackend).
///
/// Holds the pool as `Arc<ConnectionPool>` (the `'static` `spawn_blocking` closures
/// need an owned handle) and the [`UpcasterRegistry`] as `Arc` (cloned into every
/// [`EventLog`](me_storage::EventLog) closure). `embed_dim` is derived from the
/// pool so the two can never diverge.
///
/// ## HNSW ownership (Stage B, `ann` feature)
///
/// When the `ann` feature is enabled and a [`SearchConfig`] with
/// `ann_threshold < usize::MAX` is provided via [`SqliteBackend::with_search_config`],
/// an `HnswStrategy` is built from the database and stored here. `vector_search`
/// dispatches to HNSW when `active_count() >= ann_threshold`, mirroring the engine's
/// `should_use_hnsw()` predicate exactly. Without a `search_config` (the default),
/// `vector_search` is always brute-force, preserving the `#630` behavior.
///
/// The HNSW index is maintained incrementally: `notify_insert` is called after every
/// successful fact write (post-commit), and `notify_expire` after every expiry or hard
/// delete — matching the engine's post-commit ordering in `ingest.rs` / `cognitive.rs`.
pub struct SqliteBackend {
    pool: Arc<ConnectionPool>,
    embed_dim: usize,
    upcaster_registry: Arc<UpcasterRegistry>,
    /// Optional vector search configuration — drives the HNSW dispatch predicate.
    ///
    /// `None` (the default from `from_pool`) ⇒ `ann_threshold` is effectively
    /// `usize::MAX`, so HNSW never activates and `vector_search` is always
    /// brute-force.
    #[cfg_attr(not(feature = "ann"), allow(dead_code))]
    search_config: Option<SearchConfig>,
    /// Owned HNSW index, wrapped in `Arc` so the `'static` `spawn_blocking`
    /// closures in `vector_search` can clone the reference without unsafe code.
    /// Present only when the `ann` feature is enabled **and**
    /// `with_search_config` was called with `ann_threshold < usize::MAX`.
    #[cfg(feature = "ann")]
    hnsw: Option<Arc<HnswStrategy>>,
}

// Build-time witness (not test-gated): `SqliteBackend` must be `Send + Sync` for
// `Arc<dyn StorageBackend>` and the `#[async_trait]` `Send` futures. A field that
// breaks this fails `cargo build`, not merely `cargo test`.
//
// `HnswStrategy` is `Send + Sync` because its interior `RwLock` (parking_lot) is
// `Send + Sync`, and its `Hnsw<…>` is proven `Send + Sync` in `ann.rs:hnsw_is_send_sync`.
const _: fn() = || {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SqliteBackend>();
};

/// Where the engine's open path sources the HNSW index when building the
/// backend (#631). Keeps the snapshot-vs-rebuild branching below the seam.
pub enum HnswOpenSource {
    /// No/stale sidecar snapshot — build the index from a full DB scan.
    Rebuild,
    /// A validated sidecar snapshot — restore the index from this payload. The
    /// inner `Option` is the sidecar's HNSW blob (`None` when the sidecar
    /// predates HNSW, in which case the index falls back to a DB rebuild).
    Snapshot(Option<me_types::types::snapshot::HnswSnapshot>),
}

impl SqliteBackend {
    /// Wrap an already-opened pool + upcaster registry. The canonical constructor
    /// `#631` will use where it builds the `ConnectionPool` today. `embed_dim` is
    /// read from the pool, so a backend's dimension cannot diverge from its pool's.
    ///
    /// The backend produced by this constructor has no `SearchConfig`, so HNSW never
    /// activates and `vector_search` is always brute-force — identical to the `#630`
    /// behavior. Use [`with_search_config`](Self::with_search_config) to opt into HNSW.
    #[must_use]
    pub fn from_pool(pool: Arc<ConnectionPool>, upcaster_registry: Arc<UpcasterRegistry>) -> Self {
        let embed_dim = pool.embed_dim();
        Self {
            pool,
            embed_dim,
            upcaster_registry,
            search_config: None,
            #[cfg(feature = "ann")]
            hnsw: None,
        }
    }

    /// Attach a [`SearchConfig`] and, when the `ann` feature is enabled and
    /// `cfg.ann_threshold < usize::MAX`, build the HNSW index from the database.
    ///
    /// It acquires a read connection, runs the full
    /// `SELECT id, embedding FROM facts WHERE t_expired IS NULL` scan, and constructs an
    /// in-memory index.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on a pool or query failure, or
    /// `MemoryError::EmbeddingDimension` if a stored embedding has the wrong size.
    // Non-ann builds see only `self.search_config = Some(cfg); Ok(self)` which
    // clippy flags as `missing_const_for_fn`. It is not const: under `ann` the
    // method runs fallible DB I/O, and `const fn` cannot be conditionally const
    // across feature flags. Suppress the FP on the non-ann build.
    #[allow(
        clippy::missing_const_for_fn,
        reason = "under `ann` this runs fallible DB I/O; \
                  the method cannot be `const` across all feature combos"
    )]
    pub fn with_search_config(mut self, cfg: SearchConfig) -> Result<Self> {
        #[cfg(feature = "ann")]
        {
            self.hnsw = if cfg.ann_threshold < usize::MAX {
                let conn = self.pool.read()?;
                Some(Arc::new(HnswStrategy::build_from_db(
                    &conn,
                    self.embed_dim,
                )?))
            } else {
                None
            };
        }
        self.search_config = Some(cfg);
        Ok(self)
    }

    /// Open-time backend setup (the engine's `init_from_pool` HNSW logic, now
    /// owned below the seam). Sets the `SearchConfig` and, under `ann` with
    /// `ann_threshold < usize::MAX`, materializes the HNSW index from the
    /// requested [`HnswOpenSource`]:
    ///
    /// - [`HnswOpenSource::Snapshot`] with `Some(snap)` → restore from the sidecar blob.
    /// - [`HnswOpenSource::Snapshot`] with `None`, or [`HnswOpenSource::Rebuild`] → build
    ///   from a full DB scan.
    ///
    /// Mirrors `engine/mod.rs::try_load_snapshot`'s match arms exactly so the
    /// cutover preserves open-time HNSW behavior bit-for-bit.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on a pool/query failure or
    /// `MemoryError::EmbeddingDimension` on a corrupt snapshot/stored embedding.
    #[cfg_attr(
        not(feature = "ann"),
        allow(
            clippy::missing_const_for_fn,
            clippy::needless_pass_by_value,
            unused_variables,
            reason = "non-ann build only stores search_config; HNSW args are inert"
        )
    )]
    pub fn with_open_config(
        mut self,
        search_config: Option<SearchConfig>,
        hnsw_source: HnswOpenSource,
    ) -> Result<Self> {
        #[cfg(feature = "ann")]
        {
            let ann_wanted = search_config
                .as_ref()
                .is_some_and(|c| c.ann_threshold < usize::MAX);
            self.hnsw = if ann_wanted {
                match hnsw_source {
                    HnswOpenSource::Snapshot(Some(snap)) => Some(Arc::new(
                        HnswStrategy::from_snapshot(&snap, self.embed_dim)?,
                    )),
                    HnswOpenSource::Snapshot(None) | HnswOpenSource::Rebuild => {
                        let conn = self.pool.read()?;
                        Some(Arc::new(HnswStrategy::build_from_db(
                            &conn,
                            self.embed_dim,
                        )?))
                    }
                }
            } else {
                None
            };
        }
        self.search_config = search_config;
        Ok(self)
    }

    /// Replicate the engine's `should_use_hnsw()` predicate exactly:
    /// `hnsw.is_some_and(|h| h.active_count() >= ann_threshold)`.
    ///
    /// When the `ann` feature is disabled, or when no `search_config` was set,
    /// this is always `false` (brute-force).
    ///
    /// The extra guard `filter_is_hnsw_compatible` ensures the filter does not
    /// carry predicates that HNSW's batched candidate fetch cannot honour (pinned,
    /// metadata, ids, non-Active temporal). In those cases the richer brute-force
    /// SQL path is used so no result is incorrectly included or excluded.
    #[cfg(feature = "ann")]
    fn should_use_hnsw(&self, filter: &me_storage::FactFilter) -> bool {
        use me_storage::TemporalFilter;
        // Filter-compatibility guard.
        // HNSW's batched candidate fetch only handles:
        //   t_expired IS NULL  +  fact_type  +  scope_ids
        // Any extra dimension (pinned, metadata, ids, non-Active temporal) must
        // fall through to the full brute-force SQL path.
        let filter_compatible = filter.temporal == TemporalFilter::Active
            && filter.ids.is_none()
            && filter.pinned.is_none()
            && filter.min_importance.is_none()
            && filter.metadata.is_empty();
        if !filter_compatible {
            return false;
        }
        self.hnsw.as_ref().is_some_and(|h| {
            h.active_count()
                >= self
                    .search_config
                    .as_ref()
                    .map_or(usize::MAX, |c| c.ann_threshold)
        })
    }

    #[cfg(not(feature = "ann"))]
    #[allow(
        dead_code,
        clippy::unused_self,
        reason = "non-ann build: method exists for symmetry but is never called; \
                  the ann twin uses self.hnsw / self.search_config"
    )]
    const fn should_use_hnsw(&self, _filter: &me_storage::FactFilter) -> bool {
        false
    }

    /// Serialize the in-memory HNSW index to a snapshot (reads active embeddings
    /// from the database via a read connection).
    ///
    /// Returns `Ok(None)` if HNSW is not active (no `search_config`, `ann` feature
    /// disabled, or `ann_threshold == usize::MAX`). This is the piece that Stage E
    /// wires into the engine's `close()`/snapshot path.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on pool or query failure, or
    /// `MemoryError::EmbeddingDimension` if a stored embedding has the wrong size.
    #[cfg(feature = "ann")]
    pub fn hnsw_snapshot(&self) -> Result<Option<me_types::types::snapshot::HnswSnapshot>> {
        let Some(ref hnsw) = self.hnsw else {
            return Ok(None);
        };
        let conn = self.pool.read()?;
        hnsw.to_snapshot(&conn, self.embed_dim).map(Some)
    }

    /// Rebuild the HNSW index from a snapshot produced by
    /// [`hnsw_snapshot`](Self::hnsw_snapshot), discarding the current in-memory
    /// index.
    ///
    /// The snapshot's HNSW load path. Returns `Ok(())` if HNSW is not active (no-op for non-ann builds or
    /// `ann_threshold == usize::MAX`).
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::EmbeddingDimension` if a snapshot entry has the wrong
    /// embedding size (corrupt/version-skewed snapshot).
    #[cfg(feature = "ann")]
    pub fn load_hnsw_snapshot(
        &mut self,
        snap: &me_types::types::snapshot::HnswSnapshot,
    ) -> Result<()> {
        // Only meaningful if the config requires ANN.
        let ann_threshold = self
            .search_config
            .as_ref()
            .map_or(usize::MAX, |c| c.ann_threshold);
        if ann_threshold == usize::MAX {
            return Ok(());
        }
        self.hnsw = Some(Arc::new(HnswStrategy::from_snapshot(snap, self.embed_dim)?));
        Ok(())
    }
}

impl SqliteBackend {
    /// Notify the HNSW index that a fact was inserted (post-commit).
    ///
    /// Must be called **after** the write has committed and the write lock has been
    /// released.
    ///
    /// No-op when the `ann` feature is disabled or when no HNSW index is active.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::IndexInconsistent`](me_types::error::MemoryError::IndexInconsistent)
    /// if the HNSW strategy detects a corrupt index (non-sequential ID) while
    /// incorporating the vector. Callers fire this **post-commit**, so the fact
    /// is already durably persisted; an error here surfaces an inconsistent
    /// in-memory index that should be **rebuilt** (not a failed write to retry),
    /// mirroring the same invariant enforced by `build_from_db`/`from_snapshot`.
    #[cfg(feature = "ann")]
    pub(super) fn hnsw_notify_insert(&self, fact_id: i64, embedding: &[f32]) -> Result<()> {
        if let Some(ref hnsw) = self.hnsw {
            hnsw.notify_insert(fact_id, embedding)?;
        }
        Ok(())
    }

    /// Test seam: make the next post-commit HNSW insert fail with
    /// [`MemoryError::IndexInconsistent`],
    /// so a caller's handling of a write that committed before the index broke can be
    /// tested. No-op when no HNSW index is active.
    #[cfg(all(feature = "ann", feature = "test-util"))]
    pub fn break_hnsw_index(&self) {
        if let Some(ref hnsw) = self.hnsw {
            hnsw.break_sequential_ids();
        }
    }

    /// Notify the HNSW index that a fact was expired or hard-deleted (post-commit).
    ///
    /// Mirrors the engine's `notify_expire` calls. Must be called **after** the write
    /// has committed and the write lock has been released.
    ///
    /// No-op when the `ann` feature is disabled or when no HNSW index is active.
    #[cfg(feature = "ann")]
    pub(super) fn hnsw_notify_expire(&self, fact_id: i64) {
        if let Some(ref hnsw) = self.hnsw {
            hnsw.notify_expire(fact_id);
        }
    }

    /// Rebuild the in-memory HNSW index from the current active facts (#624).
    ///
    /// Called after a same-dim reconstruction promote rewrote every
    /// `facts.embedding` under a new model: the graph (built on the old vectors) is
    /// stale. Runs the CPU-heavy O(N) rebuild on a blocking thread via
    /// [`block_read`](Self::block_read); [`HnswStrategy::rebuild_from_db`] builds the
    /// fresh index under its write lock and swaps it in atomically. No-op when no
    /// HNSW index is active (brute-force mode reads `facts.embedding` directly and is
    /// already correct).
    ///
    /// The `Arc<HnswStrategy>` is cloned into the `'static` blocking closure (a cheap
    /// pointer bump), mirroring `vector_search`'s HNSW dispatch.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Storage`] on a backend failure, or
    /// [`MemoryError::EmbeddingDimension`] if a stored embedding has the wrong width.
    #[cfg(feature = "ann")]
    pub(super) async fn hnsw_rebuild_from_db(&self) -> Result<()> {
        let Some(hnsw) = self.hnsw.clone() else {
            return Ok(()); // no HNSW active → brute-force path needs no rebuild
        };
        // Not `block_read`: the rebuild swaps the live index, so it runs to completion even when
        // its caller stops waiting.
        let pool = Arc::clone(&self.pool);
        tokio::task::spawn_blocking(move || {
            let conn = pool.read()?;
            hnsw.rebuild_from_db(&conn)
        })
        .await
        .map_err(map_join)?
    }
}

/// Map a tokio [`JoinError`](tokio::task::JoinError) (a panic or cancellation in the
/// blocking task) to [`MemoryError::Pool`] — byte-identical to
/// `async_engine::join_err`, so a panic surfaces the same way across both seams.
#[allow(
    clippy::needless_pass_by_value,
    reason = "used as map_err(map_join) fn pointer"
)]
fn map_join(e: tokio::task::JoinError) -> MemoryError {
    MemoryError::Pool(format!("task join error: {e}"))
}

/// Whether a [`SqliteBackend::block_read`] caller still waits for its answer: cleared when the
/// caller's future is dropped.
struct Wanted(Arc<AtomicBool>);

impl Default for Wanted {
    fn default() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
}

impl Drop for Wanted {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// VM instructions between two checks of a read's caller: the check is one atomic load, so this
/// sets its cost, not a latency cap.
const CHECK_EVERY: std::os::raw::c_int = 1_000;

/// A read's connection whose statements abort once `wanted` answers false: a progress handler,
/// removed when this is dropped, before the connection goes back to the pool, on every exit path,
/// unwinding included, so no later user of the connection inherits it (#1266).
struct Abandoning<'c>(&'c mut rusqlite::Connection);

impl<'c> Abandoning<'c> {
    fn new(
        conn: &'c mut rusqlite::Connection,
        wanted: impl Fn() -> bool + Send + 'static,
    ) -> Result<Self> {
        conn.progress_handler(CHECK_EVERY, Some(move || !wanted()))
            .map_err(StorageError::backend)?;
        Ok(Self(conn))
    }
}

impl std::ops::Deref for Abandoning<'_> {
    type Target = rusqlite::Connection;
    fn deref(&self) -> &rusqlite::Connection {
        self.0
    }
}

impl Drop for Abandoning<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.0.progress_handler(0, None::<fn() -> bool>) {
            tracing::error!(%error, "a read's progress handler could not be removed");
        }
    }
}

impl SqliteBackend {
    /// Acquire a READ connection and run `f` on a blocking thread.
    ///
    /// The pool `Arc` is cloned in; the `!Send` read guard is acquired *inside* the
    /// closure (acquiring it on the executor would not compile and would serialize
    /// the runtime). Driver errors are mapped to [`StorageError::Backend`] at each
    /// call site via [`StorageError::backend`] (#926), not at this boundary.
    async fn block_read<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
    {
        let pool = Arc::clone(&self.pool);
        // A caller that stops waiting drops this future and with it `caller`; a read still
        // queued for a connection then gives its turn back instead of running its SQL, and a
        // running one has its SQL stopped (#1266). The bound: after the caller leaves, any
        // statement of the read that reaches `CHECK_EVERY` VM instructions aborts, which covers
        // the long scans, whose per-row Rust work runs between steps of one statement. Not
        // bounded: a shorter statement completes; the closure's Rust work between statements
        // runs to its next long statement or its end, and after its last one it holds the
        // connection until it returns. The `ann` HNSW walk is such work: each widening attempt
        // runs to its end, its batched statement aborting only if it reaches `CHECK_EVERY`.
        let caller = Wanted::default();
        let wanted = Arc::clone(&caller.0);
        tokio::task::spawn_blocking(move || {
            let gone = || MemoryError::Pool("the reader is gone".into());
            if !wanted.load(Ordering::Acquire) {
                return Err(gone());
            }
            let mut conn = pool.read()?;
            if !wanted.load(Ordering::Acquire) {
                return Err(gone());
            }
            // The handler goes before the connection returns to the pool: the guard is a
            // temporary of this statement.
            let result = f(&*Abandoning::new(&mut conn, move || {
                wanted.load(Ordering::Acquire)
            })?);
            drop(conn);
            result
        })
        .await
        .map_err(map_join)?
    }

    /// Acquire the WRITE connection (via [`ConnectionPool::try_write`], so a
    /// read-only pool yields [`MemoryError::ReadOnly`]) and run `f` on a blocking
    /// thread.
    async fn block_write<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
    {
        let pool = Arc::clone(&self.pool);
        tokio::task::spawn_blocking(move || {
            let conn = pool.try_write()?;
            f(&conn)
        })
        .await
        .map_err(map_join)?
    }

    /// Stream rows produced by a blocking `&Connection` scan to a non-`'static`,
    /// borrowing async-side callback, with O(1) peak memory.
    ///
    /// `scan` runs on a blocking thread and `blocking_send`s every row into a cap-1
    /// channel; the async side `recv().await`s and invokes `cb`. The cap-1 bound is
    /// backpressure (the scan stalls when the consumer is slow). On an early `cb`
    /// error the receiver is dropped, so the scan's next `blocking_send` fails (or
    /// the scan finishes naturally if the cursor was already exhausted) and it
    /// stops — and the **callback** error is returned in preference to the scan's
    /// resulting send failure. A mid-scan SQL error (no callback error) is surfaced
    /// from the join handle.
    async fn for_each_streamed<T, S>(
        &self,
        scan: S,
        cb: &mut (dyn FnMut(T) -> Result<()> + Send),
    ) -> Result<()>
    where
        T: Send + 'static,
        S: FnOnce(&rusqlite::Connection, &tokio::sync::mpsc::Sender<T>) -> Result<()>
            + Send
            + 'static,
    {
        let pool = Arc::clone(&self.pool);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<T>(1);
        let handle = tokio::task::spawn_blocking(move || {
            let mut conn = pool.read()?;
            // The scan stops at its next row once the receiver is gone, and its SQL between rows
            // stops too (#1266).
            let closed = tx.clone();
            let result = scan(
                &*Abandoning::new(&mut conn, move || !closed.is_closed())?,
                &tx,
            );
            drop(conn);
            result
        });

        let mut cb_err: Option<MemoryError> = None;
        while let Some(row) = rx.recv().await {
            if let Err(e) = cb(row) {
                cb_err = Some(e);
                break;
            }
        }
        drop(rx); // unblock / abort the scan's next blocking_send

        let scan_res = handle.await.map_err(map_join)?;
        // The callback error wins over the scan's induced send failure; otherwise
        // surface any mid-scan SQL error.
        cb_err.map_or(scan_res, Err)
    }
}

/// Map a "stream consumer dropped" send failure to an internal error. The value is
/// never surfaced (an early callback error always wins in
/// [`SqliteBackend::for_each_streamed`]); it exists only to stop the scan.
fn stream_consumer_dropped() -> MemoryError {
    MemoryError::Internal("storage stream consumer dropped mid-scan".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In-memory backend for tests (`embed_dim` 4).
    pub(super) fn memory_backend() -> SqliteBackend {
        let pool = ConnectionPool::open_memory(4).unwrap();
        SqliteBackend::from_pool(Arc::new(pool), Arc::new(UpcasterRegistry::new()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_whose_caller_left_while_waiting_runs_no_sql() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionPool::open(&dir.path().join("w.db"), 4, 1, None).unwrap();
        let be = Arc::new(SqliteBackend::from_pool(
            Arc::new(pool),
            Arc::new(UpcasterRegistry::new()),
        ));
        // The holder takes the only read connection and keeps it until released.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, holding) = tokio::sync::oneshot::channel();
        let holder = {
            let be = Arc::clone(&be);
            tokio::spawn(async move {
                be.block_read(move |_| {
                    started.send(()).ok();
                    held.recv().ok();
                    Ok(())
                })
                .await
            })
        };
        holding.await.unwrap();
        // A second read waits for that connection, and its caller leaves.
        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let left = tokio::time::timeout(
            Duration::from_millis(50),
            be.block_read(move |_| {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            }),
        )
        .await;
        assert!(left.is_err(), "the second read must still be waiting");
        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        // A read left behind would take the connection within milliseconds of its release.
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(
                !ran.load(Ordering::SeqCst),
                "a read whose caller left ran its SQL"
            );
        }
        be.block_read(|_| Ok(())).await.unwrap();
    }

    #[tokio::test]
    async fn block_read_runs_and_returns() {
        let be = memory_backend();
        let n: i64 = be
            .block_read(|c| {
                Ok(c.query_row("SELECT 1 + 1", [], |r| r.get(0))
                    .map_err(StorageError::backend)?)
            })
            .await
            .unwrap();
        assert_eq!(n, 2);
    }

    #[tokio::test]
    async fn block_read_surfaces_closure_error() {
        // block_read propagates a closure error unchanged (driver errors are mapped
        // at the source since #926).
        let be = memory_backend();
        let err = be
            .block_read(|_| -> Result<()> {
                Err(MemoryError::Storage(StorageError::Backend(
                    "simulated backend failure".into(),
                )))
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Storage(StorageError::Backend(_))),
            "expected Storage(Backend), got {err:?}"
        );
    }

    #[tokio::test]
    async fn block_read_passes_semantic_variant_through() {
        // A semantic variant must NOT be opacified by the seam remap.
        let be = memory_backend();
        let err = be
            .block_read(|_| -> Result<()> { Err(MemoryError::NotFound("fact 7".into())) })
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::NotFound(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn block_read_panic_maps_to_pool() {
        let be = memory_backend();
        let err = be
            .block_read(|_| -> Result<()> { panic!("boom") })
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::Pool(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn block_write_on_read_only_pool_yields_read_only() {
        // H7: a write through a read-only pool must yield ReadOnly (via try_write).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ro.db");
        // Initialize a real file-backed store, then drop it.
        {
            let _rw = ConnectionPool::open(&path, 4, 2, None).unwrap();
        }
        let ro = ConnectionPool::open_read_only(&path, 4, 2).unwrap();
        let be = SqliteBackend::from_pool(Arc::new(ro), Arc::new(UpcasterRegistry::new()));
        let err = be
            .block_write(|c| {
                Ok(c.execute("CREATE TABLE t (x)", [])
                    .map_err(StorageError::backend)?)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::ReadOnly), "got {err:?}");
        // Reads still work on a read-only backend.
        let one: i64 = be
            .block_read(|c| {
                Ok(c.query_row("SELECT 1", [], |r| r.get(0))
                    .map_err(StorageError::backend)?)
            })
            .await
            .unwrap();
        assert_eq!(one, 1);
    }

    #[tokio::test]
    async fn for_each_streamed_delivers_in_order() {
        let be = memory_backend();
        let mut seen = Vec::new();
        be.for_each_streamed(
            |_conn, tx| {
                for i in 0..5_i64 {
                    tx.blocking_send(i).map_err(|_| stream_consumer_dropped())?;
                }
                Ok(())
            },
            &mut |row: i64| {
                seen.push(row);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(seen, vec![0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn for_each_streamed_callback_error_wins_and_stops_early() {
        // H6: callback Err at row k ⇒ that exact Err propagates, and exactly k rows
        // were observed (early stop), not the scan's induced send failure.
        let be = memory_backend();
        let mut count = 0_usize;
        let err = be
            .for_each_streamed(
                |_conn, tx| {
                    for i in 0..100_i64 {
                        tx.blocking_send(i).map_err(|_| stream_consumer_dropped())?;
                    }
                    Ok(())
                },
                &mut |_row: i64| {
                    count += 1;
                    if count == 3 {
                        return Err(MemoryError::Lineage("stop at 3".into()));
                    }
                    Ok(())
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Lineage(ref m) if m == "stop at 3"),
            "callback error must win, got {err:?}"
        );
        assert_eq!(count, 3, "must stop early at the erroring row");
    }

    #[tokio::test]
    async fn for_each_streamed_surfaces_mid_scan_error() {
        // A scan SQL error (no callback error) is surfaced, remapped to Storage(Backend).
        let be = memory_backend();
        let err = be
            .for_each_streamed(
                |_conn, tx| {
                    tx.blocking_send(0_i64)
                        .map_err(|_| stream_consumer_dropped())?;
                    Err(MemoryError::Storage(StorageError::Backend(
                        "simulated scan failure".into(),
                    )))
                },
                &mut |_row: i64| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Storage(StorageError::Backend(_))),
            "got {err:?}"
        );
    }

    /// A backend whose pool has one read connection, on a file.
    fn one_reader() -> (tempfile::TempDir, Arc<SqliteBackend>) {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionPool::open(&dir.path().join("w.db"), 4, 1, None).unwrap();
        let be = SqliteBackend::from_pool(Arc::new(pool), Arc::new(UpcasterRegistry::new()));
        (dir, Arc::new(be))
    }

    /// Step an endless recursive CTE row by row, for at most 10 s.
    fn endless(
        c: &rusqlite::Connection,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<()> {
        let mut stmt = c
            .prepare(
                "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c) SELECT x FROM c",
            )
            .map_err(StorageError::backend)?;
        let mut rows = stmt.query([]).map_err(StorageError::backend)?;
        rows.next().map_err(StorageError::backend)?;
        if let Some(started) = started {
            started.send(()).ok();
        }
        let began = std::time::Instant::now();
        while began.elapsed() < std::time::Duration::from_secs(10) {
            if rows.next().map_err(StorageError::backend)?.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Read 2 on the only connection, which must be free within a second.
    async fn the_next_read_answers_at_once(be: &SqliteBackend) {
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            be.block_read(|c| {
                Ok(c.query_row("SELECT 42", [], |r| r.get::<_, i64>(0))
                    .map_err(StorageError::backend)?)
            }),
        )
        .await;
        assert_eq!(answer.expect("read 2 waited for read 1's SQL").unwrap(), 42);
    }

    /// #1266: a read whose caller left while its statement runs stops it and frees the connection.
    #[tokio::test]
    async fn a_read_whose_caller_left_mid_statement_gives_its_connection_back() {
        let (_dir, be) = one_reader();
        let (started, running) = tokio::sync::oneshot::channel();
        let reader = {
            let be = Arc::clone(&be);
            tokio::spawn(async move { be.block_read(move |c| endless(c, Some(started))).await })
        };
        running.await.unwrap();
        reader.abort();
        the_next_read_answers_at_once(&be).await;
    }

    /// #1266: a statement a read starts after its caller left aborts too.
    #[tokio::test]
    async fn a_read_whose_caller_left_between_statements_runs_no_further_sql() {
        let (_dir, be) = one_reader();
        let (started, running) = tokio::sync::oneshot::channel();
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let reader = {
            let be = Arc::clone(&be);
            tokio::spawn(async move {
                be.block_read(move |c| {
                    c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
                        .map_err(StorageError::backend)?;
                    started.send(()).ok();
                    gate.recv().ok();
                    endless(c, None)
                })
                .await
            })
        };
        running.await.unwrap();
        reader.abort();
        // Let the abort drop the caller's future before read 1 starts its next statement.
        let _ = reader.await;
        go.send(()).unwrap();
        the_next_read_answers_at_once(&be).await;
    }

    /// #1266: a read that panicked leaves no handler on its connection for the next user.
    #[tokio::test]
    async fn a_read_that_panicked_leaves_no_handler_on_its_connection() {
        let (_dir, be) = one_reader();
        let panicked = be
            .block_read(|_| -> Result<()> { panic!("read 1 fails") })
            .await;
        assert!(panicked.is_err());
        // Read 1's caller is gone now, so a handler left behind would abort this statement.
        let conn = be.pool.read().unwrap();
        let counted: i64 = conn
            .query_row(
                "SELECT count(*) FROM (WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 \
                 FROM c WHERE x < 100000) SELECT x FROM c)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        drop(conn);
        assert_eq!(counted, 100_000);
    }
}
