//! `impl Retraction for SqliteBackend` — the forget retraction (#1023) over
//! [`tombstones`](crate::store::tombstones), each write in one transaction on the write
//! connection, the vector index notified after the commit.

use std::sync::Arc;

use async_trait::async_trait;
use me_types::types::Timestamp;
use rusqlite::{OptionalExtension, params};

use super::SqliteBackend;
use crate::store::erase;
use crate::store::events::EventStore;
use crate::store::facts::HAS_VECTOR;
use crate::store::scopes::ScopeStore;
use crate::store::tombstones;
use me_storage::ScopedWrite;
use me_storage::retraction::Retraction;
use me_types::error::{Result, StorageError};
use me_types::types::{
    EraseReport, EraseTarget, ForgetOutcome, NewEvent, Tombstone, UnforgetOutcome,
};

#[async_trait]
impl Retraction for SqliteBackend {
    // WRITE
    async fn forget_fact(
        &self,
        id: i64,
        homes: &[i64],
        reason: &str,
        now: Timestamp,
        record_at: &str,
        record: &NewEvent,
    ) -> Result<(ForgetOutcome, ScopedWrite)> {
        let homes = homes.to_vec();
        let reason = reason.to_owned();
        let record_at = record_at.to_owned();
        let mut record = record.clone();
        let registry = Arc::clone(&self.upcaster_registry);
        let (outcome, written, left_active) = self
            .block_write(move |c| {
                let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
                let scopes = ScopeStore::new(&tx);
                record.scope_id = scopes.ensure_path(&record_at)?;
                let event_id = EventStore::new(&tx, &registry).insert(&record)?;
                let (outcome, left_active) =
                    tombstones::forget(&tx, id, &homes, &reason, now, event_id)?;
                let chain = scopes.chain(record.scope_id)?;
                tx.commit().map_err(StorageError::backend)?;
                Ok((
                    outcome,
                    ScopedWrite {
                        id: event_id,
                        chain,
                    },
                    left_active,
                ))
            })
            .await?;
        #[cfg(feature = "ann")]
        for fact in &left_active {
            self.hnsw_notify_expire(*fact);
        }
        #[cfg(not(feature = "ann"))]
        let _ = left_active;
        Ok((outcome, written))
    }

    // WRITE
    async fn unforget_fact(&self, id: i64, now: Timestamp) -> Result<UnforgetOutcome> {
        let registry = Arc::clone(&self.upcaster_registry);
        let dim = self.embed_dim;
        let (outcome, embeddings) = self
            .block_write(move |c| {
                let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
                // A negative ID is a prompt's (#1339): its event's row, negated.
                if id < 0 {
                    let event_id = id.saturating_neg();
                    let outcome = match tombstones::unforget_prompt(&tx, &registry, event_id, now)?
                    {
                        Some(shown) => UnforgetOutcome::Restored {
                            facts: vec![(id, shown)],
                        },
                        None => {
                            let kept: bool = tx
                                .query_row(
                                    "SELECT EXISTS (SELECT 1 FROM prompts WHERE event_id = ?1)",
                                    params![event_id],
                                    |r| r.get(0),
                                )
                                .map_err(StorageError::backend)?;
                            if kept {
                                UnforgetOutcome::NotForgotten
                            } else {
                                UnforgetOutcome::NotFound
                            }
                        }
                    };
                    tx.commit().map_err(StorageError::backend)?;
                    return Ok((outcome, Vec::new()));
                }
                let Some(restored) = tombstones::unforget(&tx, &registry, id, now)? else {
                    let exists: bool = tx
                        .query_row(
                            "SELECT EXISTS (SELECT 1 FROM facts WHERE id = ?1)",
                            params![id],
                            |r| r.get(0),
                        )
                        .map_err(StorageError::backend)?;
                    let outcome = if exists {
                        UnforgetOutcome::NotForgotten
                    } else {
                        UnforgetOutcome::NotFound
                    };
                    return Ok((outcome, Vec::new()));
                };
                let mut embeddings = Vec::new();
                for &(fact, active) in &restored {
                    if active {
                        // A fact still waiting for its vector (#1021) has none to index: the
                        // drain's fill indexes it, now that it is active again.
                        let blob: Option<Vec<u8>> = tx
                            .query_row(
                                &format!(
                                    "SELECT embedding FROM facts WHERE id = ?1 AND {HAS_VECTOR}"
                                ),
                                params![fact],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(StorageError::backend)?;
                        if let Some(blob) = blob {
                            embeddings
                                .push((fact, crate::store::deserialize_embedding(&blob, dim)?));
                        }
                    }
                }
                tx.commit().map_err(StorageError::backend)?;
                Ok((UnforgetOutcome::Restored { facts: restored }, embeddings))
            })
            .await?;
        #[cfg(feature = "ann")]
        for (fact, embedding) in &embeddings {
            self.hnsw_notify_insert(*fact, embedding)?;
        }
        #[cfg(not(feature = "ann"))]
        let _ = embeddings;
        Ok(outcome)
    }

    // READ
    async fn tombstone(&self, fact_id: i64) -> Result<Option<Tombstone>> {
        self.block_read(move |c| tombstones::get(c, fact_id)).await
    }

    // WRITE
    async fn erase(&self, target: &EraseTarget, now: Timestamp) -> Result<EraseReport> {
        erase::validate(target)?;
        let sidecar = self.pool.path().map(crate::snapshot::snapshot_path);
        let target = target.clone();
        let registry = Arc::clone(&self.upcaster_registry);
        let dim = self.embed_dim;
        let mut report = self
            .block_write(move |c| {
                let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
                let report = erase::erase(&tx, &registry, &target, dim, now)?;
                // The sidecar holds the erased facts' graph nodes (and vectors, under `ann`).
                // An erasure that took no fact keeps it.
                if let (Some(sidecar), false) = (sidecar, report.erased_facts.is_empty()) {
                    crate::snapshot::remove(&sidecar)?;
                }
                tx.commit().map_err(StorageError::backend)?;
                Ok(report)
            })
            .await?;
        #[cfg(feature = "ann")]
        for fact in &report.erased_facts {
            self.hnsw_notify_expire(*fact);
        }
        // The purge: a deleted row's earlier versions (a forget, any later update) linger in
        // free pages, and the pre-erase page images in WAL frames. It runs after the commit,
        // and even when nothing was deleted, so the same erasure retries a failed purge.
        let purge = self
            .block_write(|c| {
                c.execute_batch("VACUUM").map_err(StorageError::backend)?;
                let busy: i64 = c
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                    .map_err(StorageError::backend)?;
                Ok(busy)
            })
            .await;
        match purge {
            Ok(0) => report.purged = true,
            Ok(_) => {
                report.purge_error =
                    Some("the WAL checkpoint is busy: a reader still holds the log".to_owned());
            }
            Err(e) => report.purge_error = Some(e.to_string()),
        }
        Ok(report)
    }

    // WRITE
    async fn erase_dry_run(&self, target: &EraseTarget, now: Timestamp) -> Result<EraseReport> {
        erase::validate(target)?;
        let target = target.clone();
        let registry = Arc::clone(&self.upcaster_registry);
        let dim = self.embed_dim;
        self.block_write(move |c| {
            let tx = c.unchecked_transaction().map_err(StorageError::backend)?;
            let report = erase::erase(&tx, &registry, &target, dim, now)?;
            tx.rollback().map_err(StorageError::backend)?;
            Ok(report)
        })
        .await
    }

    // READ
    async fn is_forgotten(&self, content: &str) -> Result<bool> {
        let content = content.to_owned();
        self.block_read(move |c| tombstones::blocks(c, &content))
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use me_storage::retraction::Retraction;
    use me_types::types::Timestamp;
    use me_types::types::{EraseTarget, FactType, NewFact};

    use super::SqliteBackend;
    use crate::pool::ConnectionPool;
    use crate::store::facts::FactStore;
    use crate::store::upcaster::UpcasterRegistry;

    const DIM: usize = 4;

    fn fact(content: &str) -> NewFact {
        NewFact::builder(content, vec![0.1; DIM], FactType::Semantic)
            .scope_id(1)
            .build()
    }

    fn backend(pool: &Arc<ConnectionPool>) -> SqliteBackend {
        SqliteBackend::from_pool(Arc::clone(pool), Arc::new(UpcasterRegistry::new()))
    }

    /// The fan-in the battery can only seed through the port, checked with SQL: after an
    /// erasure no foreign key dangles.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn erase_leaves_no_dangling_reference() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            let a = store.insert(&fact("a")).unwrap();
            let b = store.insert(&fact("b")).unwrap();
            conn.execute_batch(&format!(
                "INSERT INTO edges (source_fact_id, target_fact_id, relation_type, t_created)
                     VALUES ({a}, {b}, 'r', 't'), ({b}, {a}, 'r', 't');
                 INSERT INTO activities (session_id, tool_name, args_hash, first_seen, last_seen,
                                         promoted_fact_id)
                     VALUES ('s', 'Edit', 'h', 't', 't', {a});
                 INSERT INTO fact_tombstones (fact_id, content_hash, reason, forgotten_at,
                                              prior_t_expired, prior_t_invalid)
                     VALUES ({a}, 'h', 'a was wrong', 't', 't0', 't1');"
            ))
            .unwrap();
        }
        backend(&pool)
            .erase(&EraseTarget::Fact(1), Timestamp::now())
            .await
            .unwrap();
        let conn = pool.write();
        let dangling: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(dangling, 0);
        let stone: (
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT content_hash, fact_id, reason, prior_t_expired, prior_t_invalid
                 FROM fact_tombstones",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            stone,
            ("h".to_owned(), None, None, None, None),
            "the block stays; its link, reason and priors go"
        );
    }

    /// An event whose payload is not JSON is never the machine's, and does not abort.
    #[tokio::test]
    async fn erase_skips_an_event_with_an_invalid_json_payload() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        pool.write()
            .execute_batch(
                "INSERT INTO events (timestamp, event_type, payload, source)
                     VALUES ('t', 'memory_op', 'not json', 'x'),
                            ('t', 'memory_op', '{\"machine\":\"laptop\"}', 'x');",
            )
            .unwrap();
        let report = backend(&pool)
            .erase(&EraseTarget::Machine("laptop".into()), Timestamp::now())
            .await
            .unwrap();
        assert_eq!(report.deleted["events"], 1);
        let left: String = pool
            .write()
            .query_row("SELECT payload FROM events WHERE source = 'x'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, "not json");
    }

    /// A reader holding the log keeps the WAL checkpoint busy: the rows are gone, the purge
    /// is reported as not done, and the same erasure retries it once the reader leaves.
    #[tokio::test]
    async fn erase_reports_not_purged_when_the_checkpoint_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        let pool = Arc::new(ConnectionPool::open(&path, DIM, 1, None).unwrap());
        let id = FactStore::new(&pool.write(), DIM)
            .insert(&fact("purge me"))
            .unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
            .unwrap();
        let be = backend(&pool);
        let report = be
            .erase(&EraseTarget::Fact(id), Timestamp::now())
            .await
            .unwrap();
        assert_eq!(report.erased_facts, vec![id]);
        assert!(!report.purged);
        assert!(report.purge_error.is_some());
        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
        let retry = be
            .erase(&EraseTarget::Fact(id), Timestamp::now())
            .await
            .unwrap();
        assert_eq!(retry.erased_facts, Vec::<i64>::new());
        assert!(retry.purged, "{:?}", retry.purge_error);
    }

    /// Several facts, one purge (#1204): the one `VACUUM` is the whole cost of an erasure on a
    /// large store, so its count per call is the contract.
    #[tokio::test]
    async fn erase_of_several_facts_vacuums_once() {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        let pool = Arc::new(ConnectionPool::open(&path, DIM, 1, None).unwrap());
        let ids: Vec<i64> = ["one", "two", "three"]
            .into_iter()
            .map(|c| FactStore::new(&pool.write(), DIM).insert(&fact(c)).unwrap())
            .collect();
        let vacuums = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&vacuums);
        pool.write()
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |event: TraceEvent<'_>| {
                    if matches!(event, TraceEvent::Stmt(_, sql) if sql.trim() == "VACUUM") {
                        seen.fetch_add(1, Ordering::Relaxed);
                    }
                }),
            )
            .unwrap();
        let be = backend(&pool);
        let report = be
            .erase(&EraseTarget::Facts(ids.clone()), Timestamp::now())
            .await
            .unwrap();
        assert_eq!(report.erased_facts, ids);
        assert!(report.purged, "{:?}", report.purge_error);
        assert_eq!(vacuums.load(Ordering::Relaxed), 1);
        be.erase_dry_run(&EraseTarget::Facts(ids), Timestamp::now())
            .await
            .unwrap();
        assert_eq!(
            vacuums.load(Ordering::Relaxed),
            1,
            "a dry run purges nothing"
        );
    }

    /// A fact forgotten while it waits for its vector (#1021) unforgets like any other and
    /// keeps its queue row: it has no vector to index yet, so the drain's fill indexes it.
    #[tokio::test]
    async fn unforget_restores_a_fact_still_waiting_for_its_vector() {
        use me_types::types::{EventType, NewEvent, UnforgetOutcome};
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let id = crate::test_util::seed_without_vector(&pool.write(), "waiting");
        let be = backend(&pool);
        let record = NewEvent {
            timestamp: Timestamp::now(),
            event_type: EventType::MemoryOp,
            payload: serde_json::json!({}),
            source: "test".into(),
            session_id: None,
            scope_id: 1,
            origin_node_id: "test".into(),
            sequence_id: 0,
            created_at: None,
        };
        be.forget_fact(id, &[1], "wrong", Timestamp::now(), "rec", &record)
            .await
            .unwrap();
        assert_eq!(
            be.unforget_fact(id, Timestamp::now()).await.unwrap(),
            UnforgetOutcome::Restored {
                facts: vec![(id, true)]
            }
        );
        let queued: i64 = pool
            .write()
            .query_row(
                "SELECT COUNT(*) FROM embed_queue WHERE fact_id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(queued, 1, "it still waits for the drain");
    }

    /// Erasing a fact that waits for its vector (#1021), by fact or by machine, takes its
    /// queue row with it: nothing is left for the drain to embed.
    #[tokio::test]
    async fn erase_leaves_no_queue_row_behind() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let by_fact = crate::test_util::seed_without_vector(&pool.write(), "erase me");
        let by_machine = crate::test_util::seed_without_vector(&pool.write(), "laptop's");
        let kept = crate::test_util::seed_without_vector(&pool.write(), "kept");
        pool.write()
            .execute(
                "UPDATE facts SET metadata = '{\"machine\":\"laptop\"}' WHERE id = ?1",
                [by_machine],
            )
            .unwrap();
        let be = backend(&pool);
        for (target, id) in [
            (EraseTarget::Fact(by_fact), by_fact),
            (EraseTarget::Machine("laptop".into()), by_machine),
        ] {
            assert_eq!(
                be.erase(&target, Timestamp::now())
                    .await
                    .unwrap()
                    .erased_facts,
                vec![id]
            );
        }
        let queued: Vec<i64> = pool
            .write()
            .prepare("SELECT fact_id FROM embed_queue")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(queued, vec![kept]);
    }

    /// An embedder may echo its input in its error body (#1021): erasing the fact whose
    /// attempt left the queue's last error or pause error drops that text, by fact or by
    /// machine, and keeps the times and another fact's error.
    #[tokio::test]
    async fn erase_drops_the_queue_errors_its_fact_left() {
        use crate::store::embed_queue::{
            LAST_ERROR, LAST_ERROR_AT, PAUSE_ERROR, PAUSED_SINCE, record_failure,
        };
        use crate::store::schema::get_config;
        use me_types::types::EmbeddingFailure;
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let paused_by = crate::test_util::seed_without_vector(&pool.write(), "alpha");
        let laptop = crate::test_util::seed_without_vector(&pool.write(), "beta");
        let kept = crate::test_util::seed_without_vector(&pool.write(), "gamma");
        pool.write()
            .execute(
                "UPDATE facts SET metadata = '{\"machine\":\"laptop\"}' WHERE id = ?1",
                [laptop],
            )
            .unwrap();
        let fail = |id, error: &str, paused| {
            record_failure(
                &pool.write(),
                id,
                error,
                EmbeddingFailure::Hold { paused },
                Timestamp::now(),
            )
            .unwrap();
        };
        let config = |key| get_config(&pool.write(), key).unwrap();
        let be = backend(&pool);

        fail(paused_by, "401: alpha", true);
        fail(kept, "refused: gamma", false);
        be.erase(&EraseTarget::Fact(paused_by), Timestamp::now())
            .await
            .unwrap();
        assert_eq!(config(PAUSE_ERROR), None);
        assert!(config(PAUSED_SINCE).is_some(), "the key is still rejected");
        assert_eq!(config(LAST_ERROR).as_deref(), Some("refused: gamma"));

        fail(laptop, "refused: beta", false);
        be.erase(&EraseTarget::Machine("laptop".into()), Timestamp::now())
            .await
            .unwrap();
        assert_eq!(config(LAST_ERROR), None);
        assert!(config(LAST_ERROR_AT).is_some());
    }

    /// A read-only handle refuses an erasure before it touches the store's sidecar.
    #[tokio::test]
    async fn a_read_only_erase_keeps_the_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        drop(ConnectionPool::open(&path, DIM, 1, None).unwrap());
        let sidecar = crate::snapshot::snapshot_path(&path);
        std::fs::write(&sidecar, b"snapshot").unwrap();
        let pool = Arc::new(ConnectionPool::open_read_only(&path, DIM, 1).unwrap());
        let err = backend(&pool)
            .erase(&EraseTarget::Fact(1), Timestamp::now())
            .await
            .unwrap_err();
        assert!(
            matches!(err, me_types::error::MemoryError::ReadOnly),
            "{err:?}"
        );
        assert!(sidecar.exists(), "a refused erasure keeps the sidecar");
    }
}
