//! `impl SearchIndex for SqliteBackend` — delegates to the verbatim `search/*`
//! free functions, returning ranked `(fact_id, score)` pairs.
//!
//! D3 (Stage B): `vector_search` now dispatches to HNSW when
//! `should_use_hnsw()` returns true, falling back to brute-force otherwise.
//! The vector score is widened `f32 → f64` (value-exact, order-preserving) to
//! match the trait's `f64` return at both paths.
//!
//! HNSW search is CPU-heavy but in-memory (no DB I/O beyond the filter check
//! per candidate). It runs synchronously inside `block_read` on a blocking
//! thread — matching the engine's sync HNSW dispatch in `query.rs` and avoiding
//! an extra `spawn_blocking` layer for the in-memory work.

use async_trait::async_trait;

use super::{SqliteBackend, convert};
use crate::search::{fts_count_expired, fts_search_filtered, vector_search_filtered};
use me_storage::{FactFilter, SearchIndex};
use me_types::error::Result;
use me_types::types::FactType;

#[async_trait]
impl SearchIndex for SqliteBackend {
    async fn lexical_search(
        &self,
        query: &str,
        filter: &FactFilter,
        k: usize,
    ) -> Result<Vec<(i64, f64)>> {
        // Clone the filter into the blocking closure so the rendered `FilterSql`
        // (with its boxed, non-`Send` bind params) is built and consumed entirely
        // on the pool thread — no params cross the await boundary.
        let filter = filter.clone();
        let query = query.to_owned();
        self.block_read(move |c| {
            let whole = convert::build_filter_sql(&filter, "f.")?;
            let found = convert::home_part(&filter, "f.")?.map_or_else(
                || fts_search_filtered(c, &query, k, &whole, None),
                |home| fts_search_filtered(c, &query, k, &home, Some(&whole)),
            );
            Ok(found?.into_iter().map(|r| (r.fact_id, r.score)).collect())
        })
        .await
    }

    async fn vector_search(
        &self,
        embedding: &[f32],
        filter: &FactFilter,
        k: usize,
    ) -> Result<Vec<(i64, f64)>> {
        let filter = filter.clone();
        let dim = self.embed_dim;
        let q = embedding.to_vec();

        // HNSW dispatch (Stage B): mirrors `engine/mod.rs:should_use_hnsw()` exactly.
        // `hnsw` is stored as `Arc<HnswStrategy>` so we can clone it into the
        // `'static` `block_read` closure without unsafe code. The Arc clone is
        // cheap (pointer copy + refcount bump); no data is copied.
        #[cfg(feature = "ann")]
        if self.should_use_hnsw(&filter) {
            // `should_use_hnsw` already confirmed `self.hnsw.is_some()`.
            let hnsw = std::sync::Arc::clone(
                self.hnsw
                    .as_ref()
                    .expect("should_use_hnsw() is true only when hnsw is Some"),
            );
            // One read connection for the whole search: the batched candidate fetch (one query
            // per widening attempt) uses it. Through `block_read`, a caller that stops waiting
            // gives the read back or stops its SQL (#1266).
            return self
                .block_read(move |conn| {
                    use crate::search::strategy::VectorSearchStrategy as _;
                    let fsql = convert::build_filter_sql(&filter, "")?;
                    let results = hnsw.search(conn, &q, dim, k, &fsql)?;
                    // Widen f32 → f64 at the backend boundary (value-exact, order-preserving).
                    Ok(results
                        .into_iter()
                        .map(|r| (r.fact_id, f64::from(r.score)))
                        .collect::<Vec<_>>())
                })
                .await;
        }

        self.block_read(move |c| {
            // Bare (un-aliased) columns: the vector scan is a single-table `FROM facts`.
            let fsql = convert::build_filter_sql(&filter, "")?;
            Ok(vector_search_filtered(c, &q, dim, k, &fsql)?
                .into_iter()
                .map(|r| (r.fact_id, f64::from(r.score)))
                .collect())
        })
        .await
    }

    async fn lexical_count_expired(
        &self,
        query: &str,
        fact_type: Option<&FactType>,
        scope_ids: Option<&[i64]>,
    ) -> Result<usize> {
        let query = query.to_owned();
        let fact_type = fact_type.copied();
        let scope_ids = scope_ids.map(<[i64]>::to_vec);
        self.block_read(move |c| {
            fts_count_expired(c, &query, fact_type.as_ref(), scope_ids.as_deref())
        })
        .await
    }

    /// Rebuild the in-memory HNSW index after a same-dim reconstruction promote
    /// (#624). With `ann`, delegates to `hnsw_rebuild_from_db`
    /// (itself a no-op when no HNSW index is active). Without `ann`, the brute-force
    /// vector path reads `facts.embedding` directly, so there is nothing to rebuild.
    async fn rebuild_vector_index(&self) -> Result<()> {
        #[cfg(feature = "ann")]
        {
            self.hnsw_rebuild_from_db().await
        }
        #[cfg(not(feature = "ann"))]
        {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use me_types::types::Timestamp;

    use super::super::SqliteBackend;
    use crate::pool::ConnectionPool;
    use crate::search::fts::fts_search;
    use crate::search::fts_count_expired;
    use crate::search::vector::vector_search;
    use crate::store::facts::FactStore;
    use crate::store::upcaster::UpcasterRegistry;
    use me_storage::{FactFilter, SearchIndex};
    use me_types::error::MemoryError;
    use me_types::types::{FactType, NewFact};

    const DIM: usize = 4;

    fn fact(content: &str, embedding: [f32; DIM], expired: bool) -> NewFact {
        NewFact {
            content: content.into(),
            content_hash: String::new(),
            embedding: embedding.to_vec(),
            fact_type: FactType::Episodic,
            t_created: Timestamp::now(),
            t_expired: expired.then(Timestamp::now),
            t_valid: None,
            t_invalid: None,
            source_event_id: None,
            scope_id: 1,
            base_importance: 0.5,
            access_count: 0,
            last_accessed: Timestamp::now(),
            metadata: serde_json::json!({}),
            is_pinned: false,
        }
    }

    /// Build a pool, seed it via the write conn, and return it shared. The backend
    /// and the oracle then operate on the same in-memory DB.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the write guard is intentionally held across the seed loop"
    )]
    fn seeded(facts: &[NewFact]) -> Arc<ConnectionPool> {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            for f in facts {
                store.insert(f).unwrap();
            }
        }
        pool
    }

    fn backend(pool: Arc<ConnectionPool>) -> SqliteBackend {
        SqliteBackend::from_pool(pool, Arc::new(UpcasterRegistry::new()))
    }

    #[tokio::test]
    async fn lexical_parity_default_filter_value_and_order() {
        let pool = seeded(&[
            fact("Rust Rust Rust systems programming", [0.1; DIM], false),
            fact("Python data science", [0.1; DIM], false),
            fact("Rust language", [0.1; DIM], false),
        ]);
        let oracle: Vec<(i64, f64)> = {
            let c = pool.read().unwrap();
            fts_search(&c, "Rust", 10, None, None)
                .unwrap()
                .into_iter()
                .map(|r| (r.fact_id, r.score))
                .collect()
        };
        let got = backend(Arc::clone(&pool))
            .lexical_search("Rust", &FactFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(got, oracle);
        assert_eq!(got.len(), 2);
    }

    #[tokio::test]
    async fn lexical_scope_some_empty_matches_nothing_none_finds() {
        let pool = seeded(&[fact("Rust language", [0.1; DIM], false)]);
        let be = backend(Arc::clone(&pool));
        // None = no scope constraint → finds the row.
        let found = be
            .lexical_search("Rust", &FactFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        // Some(empty) = matches nothing (NOT normalized to "all").
        let none = be
            .lexical_search("Rust", &FactFilter::new().scope_ids(Vec::<i64>::new()), 10)
            .await
            .unwrap();
        assert_eq!(none, []);
    }

    #[tokio::test]
    async fn lexical_malformed_query_is_empty_not_error() {
        let pool = seeded(&[fact("some content", [0.1; DIM], false)]);
        let be = backend(pool);
        let got = be
            .lexical_search("\"unbalanced", &FactFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(got, []);
        let scoped = FactFilter::new()
            .scope_ids([1])
            .temporal(me_storage::TemporalFilter::AsOf(Timestamp::now()));
        let got = be
            .lexical_search("\"unbalanced", &scoped, 10)
            .await
            .unwrap();
        assert_eq!(got, []);
    }

    #[tokio::test]
    async fn lexical_finds_a_fact_without_a_vector_and_vector_skips_it() {
        let pool = seeded(&[fact("embedded memory", [1.0, 0.0, 0.0, 0.0], false)]);
        let waiting = crate::test_util::seed_without_vector(&pool.write(), "waiting memory");
        let be = backend(Arc::clone(&pool));

        let lexical = be
            .lexical_search("waiting", &FactFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(
            lexical.iter().map(|&(id, _)| id).collect::<Vec<_>>(),
            [waiting]
        );
        let vector = be
            .vector_search(&[1.0, 0.0, 0.0, 0.0], &FactFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(vector.len(), 1);
        assert_ne!(vector[0].0, waiting);
    }

    #[tokio::test]
    async fn vector_parity_distinct_scores_value_and_order() {
        let pool = seeded(&[
            fact("a", [1.0, 0.0, 0.0, 0.0], false),
            fact("b", [0.0, 1.0, 0.0, 0.0], false),
            fact("c", [0.9, 0.1, 0.0, 0.0], false),
        ]);
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let oracle: Vec<(i64, f64)> = {
            let c = pool.read().unwrap();
            vector_search(&c, &query, DIM, 10, None, None)
                .unwrap()
                .into_iter()
                .map(|r| (r.fact_id, f64::from(r.score)))
                .collect()
        };
        let got = backend(Arc::clone(&pool))
            .vector_search(&query, &FactFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(got, oracle);
    }

    #[tokio::test]
    async fn vector_wrong_dim_is_embedding_dimension_error() {
        let pool = seeded(&[fact("a", [1.0, 0.0, 0.0, 0.0], false)]);
        let err = backend(pool)
            .vector_search(&[1.0_f32, 0.0, 0.0], &FactFilter::default(), 10)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                MemoryError::EmbeddingDimension {
                    expected: DIM,
                    actual: 3
                }
            ),
            "got {err:?}"
        );
    }

    /// Facts in two Homes and a third scope, tied and untied, of every kind the filters tell apart.
    pub(super) fn homes() -> Arc<ConnectionPool> {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let c = pool.write();
        c.execute_batch(
            "INSERT INTO scopes (id, parent_id, label, depth)
             VALUES (2, 1, 'a', 1), (3, 1, 'b', 1), (4, 1, 'empty', 1);",
        )
        .unwrap();
        let store = FactStore::new(&c, DIM);
        let now = Timestamp::now();
        for i in 0..48_i64 {
            // Two texts and two vectors, so most scores tie.
            let (text, vector) = if i % 2 == 0 {
                ("Rust kestrel", [1.0, 0.0, 0.0, 0.0])
            } else {
                ("Rust", [1.0, 1.0, 0.0, 0.0])
            };
            let mut f = fact(text, vector, i % 11 == 0);
            f.scope_id = 1 + i % 3;
            f.is_pinned = i % 5 == 0;
            if i % 7 == 0 {
                f.fact_type = FactType::Semantic;
            }
            f.metadata = match i % 4 {
                0 => serde_json::json!({"capture": "compaction_summary"}),
                1 => serde_json::json!({"capture": "final_message"}),
                2 => serde_json::json!({"dream_cycle": 1}),
                _ => serde_json::json!({}),
            };
            f.base_importance = if i % 10 < 5 { 0.2 } else { 0.8 };
            // In every scope: a start or an end, before now or after it.
            f.t_valid = (i % 8 == 2).then(|| now + me_types::types::Duration::hours(i - 24));
            if f.t_valid.is_some() {
                // Recorded before its date: a reminder, or `ValidDue` would match nothing.
                f.t_created = now - me_types::types::Duration::hours(30);
            }
            f.t_invalid = (i % 8 == 5).then(|| now + me_types::types::Duration::hours(i - 23));
            store.insert(&f).unwrap();
        }
        drop(c);
        pool
    }

    /// Every shape a filter takes: each temporal variant, scope list, ID list, type, pin,
    /// minimum importance and metadata predicate with each other.
    pub(super) fn filter_shapes(now: Timestamp) -> Vec<FactFilter> {
        use me_storage::{MetadataPredicate, TemporalFilter};
        use me_types::types::Duration;

        let (start, end) = (now - Duration::hours(3), now + Duration::hours(3));
        let no_summary = MetadataPredicate::KeyNotEquals(
            "capture".into(),
            serde_json::json!("compaction_summary"),
        );
        let undreamt = MetadataPredicate::KeyAbsent("dream_cycle".into());
        let mut shapes = vec![FactFilter::new()];
        let mut cross = |variants: Vec<Box<dyn Fn(FactFilter) -> FactFilter>>| {
            shapes = shapes
                .iter()
                .flat_map(|shape| variants.iter().map(|variant| variant(shape.clone())))
                .collect();
        };
        cross(
            [
                TemporalFilter::Active,
                TemporalFilter::IncludeExpired,
                TemporalFilter::AsOf(now),
                TemporalFilter::ValidDue(now),
                TemporalFilter::InPeriod { start, end },
                TemporalFilter::InPeriod {
                    start: end,
                    end: start,
                },
            ]
            .map(|t| -> Box<dyn Fn(FactFilter) -> FactFilter> { Box::new(move |f| f.temporal(t)) })
            .into(),
        );
        cross(vec![
            Box::new(|f| f),
            Box::new(|f| f.scope_ids(vec![])),
            Box::new(|f| f.scope_ids(vec![2])),
            Box::new(|f| f.scope_ids(vec![4])),
            Box::new(|f| f.scope_ids(vec![2, 3])),
        ]);
        cross(vec![
            Box::new(|f| f),
            Box::new(|f| f.ids((1..20).collect::<Vec<i64>>())),
        ]);
        cross(vec![
            Box::new(|f| f),
            Box::new(|f| f.fact_type(FactType::Semantic)),
        ]);
        cross(vec![Box::new(|f| f), Box::new(|f| f.pinned(true))]);
        cross(vec![Box::new(|f| f), Box::new(|f| f.min_importance(0.5))]);
        cross(vec![
            Box::new(|f| f),
            Box::new(move |f| f.with_metadata(no_summary.clone())),
            Box::new(move |f| f.with_metadata(undreamt.clone())),
        ]);
        shapes
    }

    /// The Home index changes how a filter finds its facts, never which or in what order: every
    /// shape answers as the same query without it, and none is refused because `INDEXED BY` names
    /// an index its filter cannot use (#1228).
    #[tokio::test]
    async fn every_filter_shape_answers_as_without_the_index() {
        use super::super::convert::build_filter_sql;
        use crate::search::fts::fts_search_filtered;
        use crate::search::vector::vector_search_filtered;
        use me_storage::FactGraph;
        use std::collections::HashSet;

        const TEXT: &str = "Rust OR kestrel";
        const VECTOR: [f32; DIM] = [1.0, 0.5, 0.0, 0.0];
        let pool = homes();
        let be = backend(Arc::clone(&pool));
        let mut by_home = 0;
        for filter in filter_shapes(Timestamp::now()) {
            // The same filter, told not to use the index.
            let plain = |prefix| {
                let mut sql = build_filter_sql(&filter, prefix).unwrap();
                sql.by_home = false;
                sql
            };
            by_home += usize::from(build_filter_sql(&filter, "").unwrap().by_home);

            let text = be.lexical_search(TEXT, &filter, 7).await.unwrap();
            let expected =
                fts_search_filtered(&pool.read().unwrap(), TEXT, 7, &plain("f."), None).unwrap();
            let expected: Vec<_> = expected.iter().map(|r| (r.fact_id, r.score)).collect();
            assert_eq!(text, expected, "full text, {filter:?}");

            let vector = be.vector_search(&VECTOR, &filter, 7).await.unwrap();
            let expected =
                vector_search_filtered(&pool.read().unwrap(), &VECTOR, DIM, 7, &plain("")).unwrap();
            let expected: Vec<_> = expected
                .iter()
                .map(|r| (r.fact_id, f64::from(r.score)))
                .collect();
            assert_eq!(vector, expected, "vector, {filter:?}");

            let listing = be
                .list_filtered_facts_by_importance(&filter, 7)
                .await
                .unwrap();
            let expected = FactStore::new(&pool.read().unwrap(), DIM)
                .list_by_importance_filter(7, &HashSet::new(), &plain(""), None)
                .unwrap();
            let ids = |facts: &[me_types::types::Fact]| -> Vec<i64> {
                facts.iter().map(|f| f.id).collect()
            };
            assert_eq!(ids(&listing), ids(&expected), "listing, {filter:?}");
        }
        // Three temporal shapes, four scope lists, no IDs, 2 types × 2 pins × 2 floors × 3 metadata.
        assert_eq!(by_home, 3 * 4 * 24, "the index served the shapes it can");
    }

    /// Finding a Home's full-text matches reads the Home index and the full-text index, never a
    /// fact: on a cold store each fact row costs a disk read, and common words match most of them
    /// (#1228). Proved by pointing `facts` at an empty table, which a query that reads a fact
    /// cannot survive. A path in the filter that stops matching the index's fails here too.
    #[tokio::test]
    async fn a_home_full_text_search_reads_no_fact_row() {
        use me_storage::{MetadataPredicate, TemporalFilter};

        let pool = homes();
        let be = backend(Arc::clone(&pool));
        let filters = [None, Some(FactType::Semantic)].map(|fact_type| FactFilter {
            fact_type,
            scope_ids: Some(vec![2, 3]),
            metadata: vec![
                MetadataPredicate::KeyNotEquals(
                    "capture".into(),
                    serde_json::json!("compaction_summary"),
                ),
                MetadataPredicate::KeyNotEquals("source".into(), serde_json::json!("memory-dir")),
            ],
            ..FactFilter::new()
        });
        let search = |filter: FactFilter| {
            let be = &be;
            async move { be.lexical_search("Rust OR kestrel", &filter, 60).await }
        };
        let mut before = Vec::new();
        for filter in &filters {
            before.push(search(filter.clone()).await.unwrap());
        }
        // What the index does not hold is tested on the ranked facts, never to find them (#1243):
        // the session among them, which a start that goes on leaves out (#1382).
        let on_the_row = filters[0]
            .clone()
            .temporal(TemporalFilter::AsOf(Timestamp::now()))
            .pinned(true)
            .min_importance(0.1)
            .with_metadata(MetadataPredicate::KeyNotEquals(
                "session_id".into(),
                serde_json::json!("s1"),
            ));
        before.push(search(on_the_row.clone()).await.unwrap());
        assert!(before.iter().all(|found| !found.is_empty()));

        pool.write()
            .execute_batch(
                "CREATE TABLE hollow AS SELECT * FROM facts LIMIT 0;
                 PRAGMA writable_schema = ON;
                 UPDATE sqlite_master SET rootpage =
                     (SELECT rootpage FROM sqlite_master WHERE name = 'hollow')
                  WHERE name = 'facts';
                 PRAGMA writable_schema = RESET;",
            )
            .unwrap();

        for (filter, before) in filters.iter().zip(before) {
            assert_eq!(search(filter.clone()).await.unwrap(), before);
        }
        assert_eq!(search(on_the_row).await.unwrap(), []);
        let unscoped = search(FactFilter::new()).await;
        assert!(
            unscoped.is_err() || unscoped.is_ok_and(|found| found.is_empty()),
            "the swap hides the facts from a search that reads them"
        );
    }

    /// A listing reads no memory but those it may return: a start outside a project lists a bucket
    /// that holds hundreds of captured messages and next to nothing else, and on a cold store
    /// each one costs a disk read. Only the rows it may read are left in the table: the index
    /// finds them without any other, or `SQLite` reports a row that is missing.
    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the plan is read while its statement and connection are held"
    )]
    async fn a_listing_reads_only_the_rows_it_may_return() {
        use me_storage::{FactGraph as _, MetadataPredicate, TemporalFilter};

        let pool = homes();
        let be = backend(Arc::clone(&pool));
        let not = |key: &str, value: &str| {
            MetadataPredicate::KeyNotEquals(key.into(), serde_json::json!(value))
        };
        let filter = FactFilter {
            temporal: TemporalFilter::AsOf(Timestamp::now()),
            scope_ids: Some(vec![2, 3]),
            metadata: vec![
                not("capture", "compaction_summary"),
                not("capture", "final_message"),
                not("source", "memory-dir"),
            ],
            ..FactFilter::new()
        };
        let before = be.list_filtered_facts_by_importance(&filter, 60).await;
        let ids = |facts: &[me_types::types::Fact]| facts.iter().map(|f| f.id).collect::<Vec<_>>();
        let before = ids(&before.unwrap());
        let kept = {
            let conn = pool.write();
            let (held, kept): (i64, i64) = conn
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM facts WHERE t_expired IS NULL
                                AND scope_id IN (2, 3)),
                            (SELECT COUNT(*) FROM facts WHERE t_expired IS NULL
                                AND scope_id IN (2, 3)
                                AND json_extract(metadata, '$.capture') IS NOT 'final_message'
                                AND json_extract(metadata, '$.capture') IS NOT 'compaction_summary'
                                AND json_extract(metadata, '$.source') IS NOT 'memory-dir')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert!(
                kept > 0 && kept < held,
                "{kept} of {held} memories may be listed"
            );
            let table: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = 'facts'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute_batch(&table.replacen("facts", "hollow", 1))
                .unwrap();
            conn.execute_batch(
                "INSERT INTO hollow SELECT * FROM facts
                  WHERE json_extract(metadata, '$.capture') IS NOT 'final_message'
                    AND json_extract(metadata, '$.capture') IS NOT 'compaction_summary'
                    AND json_extract(metadata, '$.source') IS NOT 'memory-dir';
                 PRAGMA writable_schema = ON;
                 UPDATE sqlite_master SET rootpage =
                     (SELECT rootpage FROM sqlite_master WHERE name = 'hollow')
                  WHERE name = 'facts';
                 PRAGMA writable_schema = RESET;",
            )
            .unwrap();
            kept
        };
        let after = be.list_filtered_facts_by_importance(&filter, 60).await;
        assert_eq!(ids(&after.unwrap()), before);
        // What the index hands over is what is read: the memories that may be listed, no more.
        let home = super::super::convert::home_part(&filter, "")
            .unwrap()
            .unwrap();
        let sql = format!(
            "SELECT COUNT(*) FROM facts{} WHERE {}",
            home.home_index(),
            home.where_clause
        );
        let read: i64 = pool
            .read()
            .unwrap()
            .query_row(&sql, rusqlite::params_from_iter(home.bind_refs()), |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(read, kept);
        // And each is looked up by its ID: a scan of the table would meet no missing row above.
        let whole = super::super::convert::build_filter_sql(&filter, "").unwrap();
        let plan: Vec<String> = {
            let conn = pool.read().unwrap();
            let sql = FactStore::by_importance_sql(&whole, Some(&home));
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.raw_query()
                .mapped(|r| r.get(3))
                .map(Result::unwrap)
                .collect()
        };
        assert!(
            plan.iter()
                .any(|step| step.starts_with("SEARCH facts USING INTEGER PRIMARY KEY")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN facts")),
            "{plan:?}"
        );
    }

    #[tokio::test]
    async fn count_expired_parity() {
        let pool = seeded(&[
            fact("Rust active", [0.1; DIM], false),
            fact("Rust expired one", [0.1; DIM], true),
            fact("Rust expired two", [0.1; DIM], true),
        ]);
        let oracle = {
            let c = pool.read().unwrap();
            fts_count_expired(&c, "Rust", None, None).unwrap()
        };
        let got = backend(Arc::clone(&pool))
            .lexical_count_expired("Rust", None, None)
            .await
            .unwrap();
        assert_eq!(got, oracle);
        assert_eq!(got, 2);
    }

    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "oracle read guard intentionally spans prepare + query_map"
    )]
    async fn lexical_include_expired_returns_active_and_expired() {
        use me_storage::TemporalFilter;
        let pool = seeded(&[
            fact("Rust active", [0.1; DIM], false),
            fact("Rust expired", [0.1; DIM], true),
        ]);
        // Oracle: every "Rust" match regardless of expiry, BM25-ordered.
        let oracle: Vec<i64> = {
            let c = pool.read().unwrap();
            let mut stmt = c
                .prepare(
                    "SELECT f.id FROM facts_fts JOIN facts AS f ON f.id = facts_fts.rowid \
                     WHERE facts_fts MATCH ?1 ORDER BY bm25(facts_fts)",
                )
                .unwrap();
            stmt.query_map(["Rust"], |r| r.get::<_, i64>(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let got = backend(Arc::clone(&pool))
            .lexical_search(
                "Rust",
                &FactFilter::new().temporal(TemporalFilter::IncludeExpired),
                10,
            )
            .await
            .unwrap();
        let got_ids: Vec<i64> = got.iter().map(|(id, _)| *id).collect();
        assert_eq!(got_ids, oracle);
        assert_eq!(
            got_ids.len(),
            2,
            "IncludeExpired must surface the expired row"
        );
    }

    /// Lexical-search ids restricted to `ids`, BM25-ordered, against a raw oracle.
    async fn lexical_ids(pool: &Arc<ConnectionPool>, filter: &FactFilter) -> Vec<i64> {
        backend(Arc::clone(pool))
            .lexical_search("Rust", filter, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// Seed a metadata/pinned/valid-window-bearing fact (the base `fact` helper
    /// fixes those to empty/false/none).
    fn fact_meta(content: &str, metadata: serde_json::Value, pinned: bool) -> NewFact {
        let mut f = fact(content, [0.1; DIM], false);
        f.metadata = metadata;
        f.is_pinned = pinned;
        f
    }

    #[tokio::test]
    async fn lexical_ids_filter_restricts_to_listed_ids() {
        let pool = seeded(&[
            fact("Rust one", [0.1; DIM], false),
            fact("Rust two", [0.1; DIM], false),
        ]);
        let first = {
            let c = pool.read().unwrap();
            c.query_row("SELECT MIN(id) FROM facts", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let got = lexical_ids(&pool, &FactFilter::new().ids(vec![first])).await;
        assert_eq!(got, vec![first], "ids filter must keep only the listed id");
    }

    #[tokio::test]
    async fn lexical_pinned_filter_partitions_pinned_and_unpinned() {
        let pool = seeded(&[
            fact_meta("Rust pinned", serde_json::json!({}), true),
            fact_meta("Rust loose", serde_json::json!({}), false),
        ]);
        let pinned = lexical_ids(&pool, &FactFilter::new().pinned(true)).await;
        let unpinned = lexical_ids(&pool, &FactFilter::new().pinned(false)).await;
        assert_eq!(pinned.len(), 1, "pinned(true) keeps only the pinned row");
        assert_eq!(
            unpinned.len(),
            1,
            "pinned(false) keeps only the unpinned row"
        );
        assert_ne!(pinned[0], unpinned[0]);
    }

    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "oracle read guard intentionally spans prepare + query_map"
    )]
    async fn lexical_metadata_absent_present_split_matches_store_idiom() {
        use me_storage::MetadataPredicate;
        let pool = seeded(&[
            fact_meta("Rust marked", serde_json::json!({"dream_cycle": 1}), false),
            fact_meta("Rust unmarked", serde_json::json!({}), false),
        ]);
        // Oracle: the store's own json_type-absence idiom.
        let oracle_absent: Vec<i64> = {
            let c = pool.read().unwrap();
            let mut stmt = c
                .prepare(
                    "SELECT f.id FROM facts_fts JOIN facts AS f ON f.id = facts_fts.rowid \
                     WHERE facts_fts MATCH ?1 AND f.t_expired IS NULL \
                       AND json_type(f.metadata, '$.dream_cycle') IS NULL ORDER BY bm25(facts_fts)",
                )
                .unwrap();
            stmt.query_map(["Rust"], |r| r.get::<_, i64>(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let absent = lexical_ids(
            &pool,
            &FactFilter::new().with_metadata(MetadataPredicate::KeyAbsent("dream_cycle".into())),
        )
        .await;
        let present = lexical_ids(
            &pool,
            &FactFilter::new().with_metadata(MetadataPredicate::KeyPresent("dream_cycle".into())),
        )
        .await;
        assert_eq!(
            absent, oracle_absent,
            "KeyAbsent must match the json_type oracle"
        );
        assert_eq!(absent.len(), 1);
        assert_eq!(present.len(), 1, "KeyPresent is the complement");
        assert_ne!(absent[0], present[0]);
    }

    #[tokio::test]
    async fn lexical_metadata_key_equals_binds_scalar_and_path() {
        use me_storage::MetadataPredicate;
        // Verifies the empirically-uncertain bit: a *parameter-bound* JSON path
        // (`json_extract(metadata, ?)`) plus a scalar value bind.
        let pool = seeded(&[
            fact_meta("Rust hot", serde_json::json!({"score": 42}), false),
            fact_meta("Rust cold", serde_json::json!({"score": 7}), false),
        ]);
        let got = lexical_ids(
            &pool,
            &FactFilter::new().with_metadata(MetadataPredicate::KeyEquals(
                "score".into(),
                serde_json::json!(42),
            )),
        )
        .await;
        assert_eq!(got.len(), 1, "KeyEquals(42) keeps only the score=42 row");
    }

    #[tokio::test]
    async fn lexical_metadata_key_not_equals_keeps_absent_and_other_values() {
        use me_storage::MetadataPredicate;
        let pool = seeded(&[
            fact_meta(
                "Rust summary",
                serde_json::json!({"capture": "compaction_summary"}),
                false,
            ),
            fact_meta(
                "Rust message",
                serde_json::json!({"capture": "final_message"}),
                false,
            ),
            fact_meta("Rust remembered", serde_json::json!({}), false),
        ]);
        let got = lexical_ids(
            &pool,
            &FactFilter::new().with_metadata(MetadataPredicate::KeyNotEquals(
                "capture".into(),
                serde_json::json!("compaction_summary"),
            )),
        )
        .await;
        assert_eq!(got.len(), 2, "every fact but the summary: {got:?}");
        let all = lexical_ids(&pool, &FactFilter::new()).await;
        assert_eq!(
            all.iter().filter(|id| !got.contains(id)).count(),
            1,
            "the summary alone is dropped"
        );
    }

    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "oracle read guard intentionally spans prepare + query_map"
    )]
    async fn vector_asof_matches_temporal_window_oracle() {
        use me_storage::TemporalFilter;
        use me_types::types::{Duration, Timestamp};
        let now = Timestamp::now();
        // valid: [now-1h, now+1h) — visible at `now`.
        let mut in_window = fact("a", [1.0, 0.0, 0.0, 0.0], false);
        in_window.t_valid = Some(now - Duration::hours(1));
        in_window.t_invalid = Some(now + Duration::hours(1));
        // valid only in the future: [now+1h, ..) — NOT visible at `now`.
        let mut future = fact("b", [0.9, 0.1, 0.0, 0.0], false);
        future.t_valid = Some(now + Duration::hours(1));
        let pool = seeded(&[in_window, future]);
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        // Oracle: the store's AsOf shape (facts.rs `list_active_at`).
        let oracle: Vec<i64> = {
            let c = pool.read().unwrap();
            let mut stmt = c
                .prepare(
                    "SELECT id FROM facts WHERE t_expired IS NULL \
                       AND (t_valid IS NULL OR t_valid <= ?1) \
                       AND (t_invalid IS NULL OR t_invalid > ?1) ORDER BY id",
                )
                .unwrap();
            stmt.query_map([now.to_rfc3339()], |r| r.get::<_, i64>(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let mut got: Vec<i64> = backend(Arc::clone(&pool))
            .vector_search(
                &query,
                &FactFilter::new().temporal(TemporalFilter::AsOf(now)),
                10,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        got.sort_unstable();
        assert_eq!(got, oracle, "AsOf must honor the valid-window oracle");
        assert_eq!(got.len(), 1, "only the in-window fact is visible at `now`");
    }

    #[tokio::test]
    async fn metadata_key_with_special_chars_is_a_valid_json_path() {
        use me_storage::MetadataPredicate;
        // A hyphenated key must not break the JSON path (`$.user-id` is a SQLite
        // path syntax error — the key has to be quoted + escaped).
        let pool = seeded(&[
            fact_meta("Rust tagged", serde_json::json!({"user-id": 1}), false),
            fact_meta("Rust untagged", serde_json::json!({}), false),
        ]);
        let got = lexical_ids(
            &pool,
            &FactFilter::new().with_metadata(MetadataPredicate::KeyPresent("user-id".into())),
        )
        .await;
        assert_eq!(
            got.len(),
            1,
            "hyphenated metadata key must match, not error"
        );
    }

    #[tokio::test]
    async fn key_equals_null_matches_present_null_only() {
        use me_storage::MetadataPredicate;
        // KeyEquals(k, null) means "k present and explicitly JSON null" — it must
        // match {"k": null} but NOT an absent key nor a non-null value.
        let pool = seeded(&[
            fact_meta("Rust isnull", serde_json::json!({"k": null}), false),
            fact_meta("Rust hasval", serde_json::json!({"k": 5}), false),
            fact_meta("Rust absent", serde_json::json!({}), false),
        ]);
        let got = lexical_ids(
            &pool,
            &FactFilter::new().with_metadata(MetadataPredicate::KeyEquals(
                "k".into(),
                serde_json::Value::Null,
            )),
        )
        .await;
        assert_eq!(
            got.len(),
            1,
            "KeyEquals(null) matches only the present-null row"
        );
    }

    #[tokio::test]
    async fn asof_excludes_expired_rows_even_inside_their_valid_window() {
        use me_storage::TemporalFilter;
        use me_types::types::Timestamp;
        // Both facts have an open valid window (t_valid/t_invalid = None), so the
        // only thing that may exclude the expired one is the system-time guard
        // `t_expired IS NULL` — the store's `list_active_at` keeps it; AsOf must too.
        let pool = seeded(&[
            fact("Rust active", [0.1; DIM], false),
            fact("Rust expired", [0.1; DIM], true),
        ]);
        let got = lexical_ids(
            &pool,
            &FactFilter::new().temporal(TemporalFilter::AsOf(Timestamp::now())),
        )
        .await;
        assert_eq!(
            got.len(),
            1,
            "AsOf must NOT surface soft-deleted (expired) rows; got {got:?}"
        );
    }

    /// #624: a backend with no active in-process index — no `search_config` (so no
    /// HNSW even with `ann`) or the `ann` feature off entirely — treats
    /// `rebuild_vector_index` as a no-op, and the brute-force vector path still ranks
    /// correctly afterward. Runs under both feature configs.
    #[tokio::test]
    async fn rebuild_vector_index_is_noop_without_active_index() {
        let pool = seeded(&[
            fact("a", [1.0, 0.0, 0.0, 0.0], false),
            fact("b", [0.0, 1.0, 0.0, 0.0], false),
        ]);
        let be = backend(Arc::clone(&pool));
        be.rebuild_vector_index().await.unwrap();
        let got = be
            .vector_search(&[1.0, 0.0, 0.0, 0.0], &FactFilter::default(), 1)
            .await
            .unwrap();
        assert_eq!(
            got.len(),
            1,
            "brute-force search still ranks after a no-op rebuild"
        );
    }
}

// =============================================================================
// Stage B — HNSW dispatch tests (feature = "ann" only)
// =============================================================================

#[cfg(all(test, feature = "ann"))]
mod hnsw_tests {
    use std::sync::Arc;

    use me_types::types::Timestamp;

    use super::super::SqliteBackend;
    use crate::pool::ConnectionPool;
    use crate::search::strategy::SearchConfig;
    use crate::store::facts::FactStore;
    use crate::store::upcaster::UpcasterRegistry;
    use me_storage::graph::FactGraph;
    use me_storage::{FactFilter, SearchIndex, TemporalFilter};
    use me_types::types::{EmbeddingFingerprint, FactType, NewFact};

    const DIM: usize = 4;

    fn fact(content: &str, embedding: [f32; DIM]) -> NewFact {
        NewFact {
            content: content.into(),
            content_hash: String::new(),
            embedding: embedding.to_vec(),
            fact_type: FactType::Semantic,
            t_created: Timestamp::now(),
            t_expired: None,
            t_valid: None,
            t_invalid: None,
            source_event_id: None,
            scope_id: 1,
            base_importance: 0.5,
            access_count: 0,
            last_accessed: Timestamp::now(),
            metadata: serde_json::json!({}),
            is_pinned: false,
        }
    }

    /// Seed facts via the write connection and return the shared pool.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard intentionally held across the seed loop"
    )]
    fn seeded(facts: &[NewFact]) -> Arc<ConnectionPool> {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        {
            let conn = pool.write();
            let store = FactStore::new(&conn, DIM);
            for f in facts {
                store.insert(f).unwrap();
            }
        }
        pool
    }

    /// Build a backend with HNSW enabled at the given threshold.
    fn backend_with_ann(pool: Arc<ConnectionPool>, threshold: usize) -> SqliteBackend {
        SqliteBackend::from_pool(pool, Arc::new(UpcasterRegistry::new()))
            .with_search_config(SearchConfig {
                ann_threshold: threshold,
            })
            .unwrap()
    }

    /// Build a backend without any search config (always brute-force).
    fn backend_no_config(pool: Arc<ConnectionPool>) -> SqliteBackend {
        SqliteBackend::from_pool(pool, Arc::new(UpcasterRegistry::new()))
    }

    // -------------------------------------------------------------------------
    // B1 — HNSW vs brute-force recall parity on a small exact corpus
    // -------------------------------------------------------------------------

    /// With `ann_threshold = 0` (always-ANN), HNSW and brute-force must return
    /// the same top-k ids and ordering for an exact-match corpus.
    #[tokio::test]
    async fn hnsw_vs_brute_recall_parity_top2() {
        let facts = vec![
            fact("north", [1.0, 0.0, 0.0, 0.0]),
            fact("near-north", [0.9, 0.1, 0.0, 0.0]),
            fact("east", [0.0, 1.0, 0.0, 0.0]),
        ];
        let pool = seeded(&facts);

        // Brute-force oracle (no search config).
        let brute = backend_no_config(Arc::clone(&pool));
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let oracle: Vec<(i64, f64)> = brute
            .vector_search(&query, &FactFilter::default(), 2)
            .await
            .unwrap();
        assert_eq!(oracle.len(), 2, "oracle must return 2 results");

        // HNSW backend: threshold=0 ⇒ active_count (3) >= 0 ⇒ HNSW always active.
        let hnsw_be = backend_with_ann(Arc::clone(&pool), 0);
        let hnsw_result: Vec<(i64, f64)> = hnsw_be
            .vector_search(&query, &FactFilter::default(), 2)
            .await
            .unwrap();
        assert_eq!(hnsw_result.len(), 2, "HNSW must return 2 results");

        // IDs and scores must match exactly (HNSW exact-rescores via the batched fetch).
        assert_eq!(
            hnsw_result.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            oracle.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            "HNSW top-k ids must match brute-force"
        );
        for ((_, hs), (_, bs)) in hnsw_result.iter().zip(oracle.iter()) {
            assert!(
                (hs - bs).abs() < 1e-6,
                "HNSW score {hs} must equal brute-force score {bs} (f32→f64 widening)"
            );
        }
    }

    // -------------------------------------------------------------------------
    // B2 — ann_threshold boundary: below ⇒ brute-force, at/above ⇒ HNSW
    // -------------------------------------------------------------------------

    /// With 3 active facts, threshold=4 ⇒ `active_count` (3) < 4 ⇒ brute-force.
    /// Both paths must return the same results.
    #[tokio::test]
    async fn threshold_above_active_count_uses_brute_force() {
        let facts = vec![
            fact("a", [1.0, 0.0, 0.0, 0.0]),
            fact("b", [0.9, 0.1, 0.0, 0.0]),
            fact("c", [0.0, 1.0, 0.0, 0.0]),
        ];
        let pool = seeded(&facts);
        // threshold=4 > active_count(3) → should_use_hnsw() = false → brute-force.
        let be = backend_with_ann(Arc::clone(&pool), 4);
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let got = be
            .vector_search(&query, &FactFilter::default(), 2)
            .await
            .unwrap();
        // Must still return correct results via brute-force.
        assert_eq!(got.len(), 2);
        // First result must be the [1,0,0,0] fact (exact match).
        let all_facts = {
            let c = pool.read().unwrap();
            FactStore::new(&c, DIM).list_all().unwrap()
        };
        let north_id = all_facts.iter().find(|f| f.content == "a").unwrap().id;
        assert_eq!(
            got[0].0, north_id,
            "first result must be the exact-match fact"
        );
    }

    /// With 3 facts, threshold=3 ⇒ `active_count` (3) >= 3 ⇒ HNSW activates.
    #[tokio::test]
    async fn threshold_equal_active_count_activates_hnsw() {
        let facts = vec![
            fact("a", [1.0, 0.0, 0.0, 0.0]),
            fact("b", [0.9, 0.1, 0.0, 0.0]),
            fact("c", [0.0, 1.0, 0.0, 0.0]),
        ];
        let pool = seeded(&facts);
        // threshold=3, active_count=3 → 3 >= 3 → HNSW.
        let be = backend_with_ann(Arc::clone(&pool), 3);
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let got = be
            .vector_search(&query, &FactFilter::default(), 2)
            .await
            .unwrap();
        assert_eq!(got.len(), 2, "HNSW at threshold must return 2 results");
    }

    // -------------------------------------------------------------------------
    // B3 — search_config == None ⇒ never HNSW (always brute-force)
    // -------------------------------------------------------------------------

    /// A backend with no `search_config` must never activate HNSW, even with lots
    /// of facts. This validates the `#630` edge case.
    #[tokio::test]
    async fn no_search_config_always_brute_force() {
        let facts = vec![
            fact("a", [1.0, 0.0, 0.0, 0.0]),
            fact("b", [0.9, 0.1, 0.0, 0.0]),
            fact("c", [0.0, 1.0, 0.0, 0.0]),
        ];
        let pool = seeded(&facts);
        // No search config → should_use_hnsw() always false.
        let be = backend_no_config(Arc::clone(&pool));
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let got = be
            .vector_search(&query, &FactFilter::default(), 2)
            .await
            .unwrap();
        // Must return correct results via brute-force.
        assert_eq!(got.len(), 2);
        let all_facts = {
            let c = pool.read().unwrap();
            FactStore::new(&c, DIM).list_all().unwrap()
        };
        let north_id = all_facts.iter().find(|f| f.content == "a").unwrap().id;
        assert_eq!(
            got[0].0, north_id,
            "no-config backend must still rank correctly"
        );
    }

    // -------------------------------------------------------------------------
    // B4 — index maintenance: insert/expire reflected in HNSW results
    // -------------------------------------------------------------------------

    /// A forget drops the fact from the live HNSW index and an unforget puts it back. The
    /// query sits nearest the fact and asks for one hit, so the brute-force fallback (which
    /// runs only when fewer than `limit` candidates survive) cannot mask a stale index.
    #[tokio::test]
    async fn forget_and_unforget_keep_the_hnsw_index_in_step() {
        use me_storage::retraction::Retraction;
        async fn top(be: &SqliteBackend) -> Option<i64> {
            be.vector_search(&[1.0, 0.0, 0.0, 0.0], &FactFilter::default(), 1)
                .await
                .unwrap()
                .first()
                .map(|(id, _)| *id)
        }
        let pool = seeded(&[
            fact("target", [1.0, 0.0, 0.0, 0.0]),
            fact("runner-up", [0.8, 0.2, 0.0, 0.0]),
            fact("far", [0.0, 1.0, 0.0, 0.0]),
        ]);
        let be = backend_with_ann(Arc::clone(&pool), 0);
        let target = top(&be).await.unwrap();
        let record = me_types::types::NewEvent {
            timestamp: me_types::types::Timestamp::now(),
            event_type: me_types::types::EventType::MemoryOp,
            payload: serde_json::json!({}),
            source: "test".into(),
            session_id: None,
            scope_id: 1,
            origin_node_id: "test".into(),
            sequence_id: 0,
            created_at: None,
        };
        be.forget_fact(
            target,
            &[1],
            "r",
            me_types::types::Timestamp::now(),
            "rec",
            &record,
        )
        .await
        .unwrap();
        assert_ne!(top(&be).await, Some(target), "a forgotten fact leaves HNSW");
        be.unforget_fact(target, me_types::types::Timestamp::now())
            .await
            .unwrap();
        assert_eq!(
            top(&be).await,
            Some(target),
            "an unforgotten fact is back in HNSW"
        );
    }

    /// A fact forgotten while it waits for its vector (#1021, #1023) is still embedded, and
    /// HNSW holds it exactly while it is active: unforgotten before its vector, the fill
    /// indexes it; filled while forgotten, the unforget does.
    #[tokio::test]
    async fn a_waiting_fact_joins_hnsw_once_it_is_both_filled_and_unforgotten() {
        use me_storage::retraction::Retraction;
        async fn top(be: &SqliteBackend, query: [f32; DIM]) -> Option<i64> {
            be.vector_search(&query, &FactFilter::default(), 1)
                .await
                .unwrap()
                .first()
                .map(|(id, _)| *id)
        }
        let pool = seeded(&[fact("far", [0.0, 0.0, 0.0, 1.0])]);
        let early = crate::test_util::seed_without_vector(&pool.write(), "unforgotten first");
        let late = crate::test_util::seed_without_vector(&pool.write(), "filled first");
        let be = backend_with_ann(Arc::clone(&pool), 0);
        let fp = EmbeddingFingerprint::new("test-model", "tei", DIM);
        let record = me_types::types::NewEvent {
            timestamp: Timestamp::now(),
            event_type: me_types::types::EventType::MemoryOp,
            payload: serde_json::json!({}),
            source: "test".into(),
            session_id: None,
            scope_id: 1,
            origin_node_id: "test".into(),
            sequence_id: 0,
            created_at: None,
        };
        for id in [early, late] {
            be.forget_fact(id, &[1], "r", Timestamp::now(), "rec", &record)
                .await
                .unwrap();
        }

        be.unforget_fact(early, Timestamp::now()).await.unwrap();
        be.complete_embedding(early, &[1.0, 0.0, 0.0, 0.0], &fp, DIM, Timestamp::now())
            .await
            .unwrap();
        assert_eq!(top(&be, [1.0, 0.0, 0.0, 0.0]).await, Some(early));

        be.complete_embedding(late, &[0.0, 1.0, 0.0, 0.0], &fp, DIM, Timestamp::now())
            .await
            .unwrap();
        assert_ne!(
            top(&be, [0.0, 1.0, 0.0, 0.0]).await,
            Some(late),
            "filled while forgotten, it stays out of HNSW"
        );
        be.unforget_fact(late, Timestamp::now()).await.unwrap();
        assert_eq!(top(&be, [0.0, 1.0, 0.0, 0.0]).await, Some(late));
    }

    /// After `insert_fact` the newly inserted fact must appear in HNSW results.
    #[tokio::test]
    async fn notify_insert_via_insert_fact_makes_fact_findable() {
        let pool = seeded(&[
            fact("a", [1.0, 0.0, 0.0, 0.0]),
            fact("b", [0.0, 1.0, 0.0, 0.0]),
        ]);
        // threshold=0 so HNSW is always active.
        let be = backend_with_ann(Arc::clone(&pool), 0);

        // Insert a new fact close to [1,0,0,0] via the FactGraph write path.
        let new_id = be
            .insert_fact(&fact("new-close", [0.99, 0.01, 0.0, 0.0]))
            .await
            .unwrap();

        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let results = be
            .vector_search(&query, &FactFilter::default(), 3)
            .await
            .unwrap();
        let found_ids: Vec<i64> = results.iter().map(|(id, _)| *id).collect();
        assert!(
            found_ids.contains(&new_id),
            "newly inserted fact must appear in HNSW results; got {found_ids:?}"
        );
    }

    /// After `expire_fact` the expired fact must NOT appear in HNSW results.
    #[tokio::test]
    async fn notify_expire_via_expire_fact_removes_fact_from_results() {
        let pool = seeded(&[
            fact("north", [1.0, 0.0, 0.0, 0.0]),
            fact("near-north", [0.9, 0.1, 0.0, 0.0]),
            fact("east", [0.0, 1.0, 0.0, 0.0]),
        ]);
        let be = backend_with_ann(Arc::clone(&pool), 0);

        // Find the id of "north".
        let north_id = be
            .list_all_facts()
            .await
            .unwrap()
            .into_iter()
            .find(|f| f.content == "north")
            .unwrap()
            .id;

        // Expire it.
        be.expire_fact(north_id, Timestamp::now()).await.unwrap();

        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let results = be
            .vector_search(&query, &FactFilter::default(), 3)
            .await
            .unwrap();
        assert!(
            !results.iter().any(|(id, _)| *id == north_id),
            "expired fact must not appear in HNSW results; got {results:?}"
        );
    }

    /// After `insert_fact_atomic` the inserted fact must appear in HNSW results.
    #[tokio::test]
    async fn notify_insert_via_insert_fact_atomic() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend_with_ann(Arc::clone(&pool), 0);
        let fp = EmbeddingFingerprint::new("test-model", "tei", DIM);

        let new_id = be
            .insert_fact_atomic(&fact("atomic", [0.95, 0.05, 0.0, 0.0]), &fp, DIM)
            .await
            .unwrap();

        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let results = be
            .vector_search(&query, &FactFilter::default(), 3)
            .await
            .unwrap();
        let found_ids: Vec<i64> = results.iter().map(|(id, _)| *id).collect();
        assert!(
            found_ids.contains(&new_id),
            "atomically inserted fact must appear in HNSW results; got {found_ids:?}"
        );
    }

    /// After `insert_facts_batch_atomic` all inserted facts appear in HNSW results.
    #[tokio::test]
    async fn notify_insert_via_insert_facts_batch_atomic() {
        let pool = Arc::new(ConnectionPool::open_memory(DIM).unwrap());
        let be = backend_with_ann(Arc::clone(&pool), 0);
        let fp = EmbeddingFingerprint::new("test-model", "tei", DIM);

        let batch = vec![
            fact("batch-a", [1.0, 0.0, 0.0, 0.0]),
            fact("batch-b", [0.9, 0.1, 0.0, 0.0]),
        ];
        let paths: Vec<Option<String>> = vec![None, None];
        let (ids, _) = be
            .insert_facts_batch_atomic(&batch, &paths, &fp, DIM)
            .await
            .unwrap();

        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let results = be
            .vector_search(&query, &FactFilter::default(), 5)
            .await
            .unwrap();
        let found_ids: Vec<i64> = results.iter().map(|(id, _)| *id).collect();
        for id in &ids {
            assert!(
                found_ids.contains(id),
                "batch-inserted fact {id} must appear in HNSW results; got {found_ids:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // B5 — HNSW applies the whole filter (#1243)
    // -------------------------------------------------------------------------

    /// Every search names a valid time, and HNSW serves it: the fact written behind the index's
    /// back is one only the exact scan can find.
    #[tokio::test]
    async fn hnsw_serves_a_search_that_names_a_valid_time() {
        use me_types::types::Duration;

        let now = Timestamp::now();
        let mut ended = fact("ended", [1.0, 0.0, 0.0, 0.0]);
        ended.t_invalid = Some(now - Duration::hours(1));
        let pool = seeded(&[ended]);
        let insert = |f: &NewFact| FactStore::new(&pool.write(), DIM).insert(f).unwrap();
        let current = insert(&fact("current", [0.9, 0.3, 0.0, 0.0]));
        let be = backend_with_ann(Arc::clone(&pool), 0);
        let unindexed = insert(&fact("unindexed", [0.9, 0.1, 0.0, 0.0]));

        let period = TemporalFilter::InPeriod {
            start: now,
            end: now + Duration::hours(1),
        };
        for temporal in [TemporalFilter::AsOf(now), period] {
            let filter = FactFilter::new().temporal(temporal);
            let nearest = async |k| -> Vec<i64> {
                be.vector_search(&[1.0, 0.0, 0.0, 0.0], &filter, k)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect()
            };
            assert_eq!(nearest(1).await, [current], "{temporal:?}");
            // The index holds one admitted fact, so the exact scan answers, under the same filter.
            assert_eq!(nearest(2).await, [unindexed, current], "{temporal:?}");
        }
    }

    /// Under every shape of filter, HNSW returns as many facts as the exact scan, each one
    /// admitted. Not the same ones: most scores here tie, and HNSW does not order ties by id.
    #[tokio::test]
    async fn hnsw_answers_every_filter_shape_in_full() {
        let pool = super::tests::homes();
        let exact = backend_no_config(Arc::clone(&pool));
        let be = backend_with_ann(Arc::clone(&pool), 0);
        let query = [1.0_f32, 0.5, 0.0, 0.0];
        for filter in super::tests::filter_shapes(Timestamp::now()) {
            let found = be.vector_search(&query, &filter, 7).await.unwrap();
            let expected = exact.vector_search(&query, &filter, 7).await.unwrap();
            assert_eq!(found.len(), expected.len(), "{filter:?}");
            let ids: Vec<i64> = found.iter().map(|&(id, _)| id).collect();
            let admitted = exact.get_facts(&ids, &filter).await.unwrap();
            assert_eq!(admitted.len(), ids.len(), "{filter:?}");
        }
    }

    /// A pinned search returns the pinned fact alone.
    #[tokio::test]
    async fn a_pinned_filter_admits_the_pinned_fact_alone() {
        let mut pinned_fact = fact("pinned-north", [1.0, 0.0, 0.0, 0.0]);
        pinned_fact.is_pinned = true;
        let pool = seeded(&[pinned_fact, fact("unpinned", [0.9, 0.1, 0.0, 0.0])]);

        let be = backend_with_ann(Arc::clone(&pool), 0);
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let got = be
            .vector_search(&query, &FactFilter::new().pinned(true), 5)
            .await
            .unwrap();
        assert_eq!(
            got.len(),
            1,
            "pinned filter must restrict to the single pinned fact; got {got:?}"
        );
        let all_facts = {
            let c = pool.read().unwrap();
            FactStore::new(&c, DIM).list_all().unwrap()
        };
        let pinned_id = all_facts.iter().find(|f| f.is_pinned).unwrap().id;
        assert_eq!(got[0].0, pinned_id, "result must be the pinned fact");
    }

    // -------------------------------------------------------------------------
    // B6 — snapshot round-trip
    // -------------------------------------------------------------------------

    /// `hnsw_snapshot` + `load_hnsw_snapshot` must produce an index that gives the
    /// same top-k results as the original (rebuilt from the same DB data).
    #[tokio::test]
    async fn snapshot_round_trip_preserves_search_results() {
        let facts = vec![
            fact("north", [1.0, 0.0, 0.0, 0.0]),
            fact("near-north", [0.9, 0.1, 0.0, 0.0]),
            fact("east", [0.0, 1.0, 0.0, 0.0]),
        ];
        let pool = seeded(&facts);
        let cfg = SearchConfig { ann_threshold: 0 };

        // Original backend.
        let orig = backend_with_ann(Arc::clone(&pool), 0);
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let original_results = orig
            .vector_search(&query, &FactFilter::default(), 2)
            .await
            .unwrap();

        // Take a snapshot.
        let snap = orig.hnsw_snapshot().unwrap().expect("HNSW must be active");

        // Build a fresh backend and load the snapshot.
        let mut restored =
            SqliteBackend::from_pool(Arc::clone(&pool), Arc::new(UpcasterRegistry::new()))
                .with_search_config(cfg)
                .unwrap();
        restored.load_hnsw_snapshot(&snap).unwrap();

        let restored_results = restored
            .vector_search(&query, &FactFilter::default(), 2)
            .await
            .unwrap();

        // Same ids in same order.
        assert_eq!(
            restored_results
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            original_results
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            "snapshot round-trip must preserve top-k result order"
        );
    }

    // -------------------------------------------------------------------------
    // #624 — rebuild_vector_index (same-dim live HNSW rebuild on promote)
    // -------------------------------------------------------------------------

    /// After the stored vectors are swapped (as a same-dim promote does), a rebuild
    /// makes `vector_search` reflect the NEW vectors, and leaves a clean index (no
    /// tombstones — the white-box guard, since at this corpus size re-scoring would
    /// mask staleness in the query result alone).
    #[tokio::test]
    #[allow(
        clippy::significant_drop_tightening,
        reason = "write guard intentionally held across the two UPDATEs"
    )]
    async fn rebuild_vector_index_reflects_swapped_vectors() {
        use crate::store::serialize_embedding;

        let pool = seeded(&[
            fact("a", [1.0, 0.0, 0.0, 0.0]),
            fact("b", [0.0, 1.0, 0.0, 0.0]),
            fact("c", [0.0, 0.0, 1.0, 0.0]),
        ]);
        let be = backend_with_ann(Arc::clone(&pool), 0);

        let ids: std::collections::HashMap<String, i64> = {
            let c = pool.read().unwrap();
            FactStore::new(&c, DIM)
                .list_all()
                .unwrap()
                .into_iter()
                .map(|f| (f.content, f.id))
                .collect()
        };
        let (a_id, c_id) = (ids["a"], ids["c"]);

        // Baseline: query e0 → fact "a".
        let base = be
            .vector_search(&[1.0, 0.0, 0.0, 0.0], &FactFilter::default(), 1)
            .await
            .unwrap();
        assert_eq!(base[0].0, a_id);

        // Simulate a same-dim promote: swap stored vectors so "c" becomes the e0 match.
        {
            let conn = pool.write();
            conn.execute(
                "UPDATE facts SET embedding = ?1 WHERE id = ?2",
                rusqlite::params![serialize_embedding(&[0.0_f32, 0.0, 1.0, 0.0]), a_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE facts SET embedding = ?1 WHERE id = ?2",
                rusqlite::params![serialize_embedding(&[1.0_f32, 0.0, 0.0, 0.0]), c_id],
            )
            .unwrap();
        }

        be.rebuild_vector_index().await.unwrap();

        // White-box: a genuine rebuild leaves no tombstones.
        assert_eq!(be.hnsw.as_ref().unwrap().tombstone_count(), 0);
        // Behavioral: query e0 now returns "c".
        let after = be
            .vector_search(&[1.0, 0.0, 0.0, 0.0], &FactFilter::default(), 1)
            .await
            .unwrap();
        assert_eq!(
            after[0].0, c_id,
            "after rebuild, the fact swapped to e0 is nearest"
        );
    }

    /// Concurrent `rebuild_vector_index` and `vector_search` are deadlock-free and
    /// every search observes a complete index (the atomic off-/under-lock swap).
    ///
    /// The no-lost-update guarantee against concurrent inserts is a type-level
    /// property (`rebuild_from_db` holds the same write lock `notify_insert` takes,
    /// serializing a concurrent insert into the scan or after the swap — see its
    /// docs), so this test focuses on the read/rebuild interplay (deadlock + torn-read
    /// freedom) which is what the locking actually has to get right at runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rebuild_vector_index_concurrent_with_search_is_consistent() {
        let pool = seeded(&[
            fact("north", [1.0, 0.0, 0.0, 0.0]),
            fact("near", [0.9, 0.1, 0.0, 0.0]),
            fact("east", [0.0, 1.0, 0.0, 0.0]),
        ]);
        let be = Arc::new(backend_with_ann(Arc::clone(&pool), 0));

        let mut handles = Vec::new();
        {
            let be = Arc::clone(&be);
            handles.push(tokio::spawn(async move {
                for _ in 0..10 {
                    be.rebuild_vector_index().await.unwrap();
                }
            }));
        }
        for _ in 0..3 {
            let be = Arc::clone(&be);
            handles.push(tokio::spawn(async move {
                for _ in 0..20 {
                    let got = be
                        .vector_search(&[1.0_f32, 0.0, 0.0, 0.0], &FactFilter::default(), 2)
                        .await
                        .unwrap();
                    // A complete index always yields the full top-k for this corpus.
                    assert_eq!(got.len(), 2, "search saw a partial/torn index");
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        assert_eq!(be.hnsw.as_ref().unwrap().active_count(), 3);
        assert_eq!(be.hnsw.as_ref().unwrap().tombstone_count(), 0);
    }

    /// The owner's decision on a nightly proposal reaches the vector index: after each `apply` and
    /// each revert it holds the active memories and no other. A search would not tell: the store
    /// filters what the index offers, and answers alone when that is too little.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the write guard is held for the transaction it owns"
    )]
    #[tokio::test]
    async fn a_nightly_decision_reaches_the_index() {
        use me_storage::ConsolidationStore as _;
        use me_types::types::cycle_report::CycleDelta;
        use me_types::types::nightly::{ProposalAct, ReportedDelta, UnitRecord};
        use me_types::types::{EmbeddingFingerprint, PromotionProvenance};

        let mut copy = fact("Use  ninja", [1.0, 0.0, 0.0, 0.0]);
        copy.metadata = serde_json::json!({ "capture": "final_message" });
        let pool = seeded(&[
            fact("use ninja", [1.0, 0.0, 0.0, 0.0]),
            copy,
            fact("squash the merge", [0.0, 0.0, 1.0, 0.0]),
        ]);
        let now = Timestamp::now();
        let provenance = PromotionProvenance {
            source_count: 3,
            session_count: 1,
            date_range_start: now,
            date_range_end: now,
            confidence: 1.0,
            method_version: "test".into(),
            representative_ids: vec![3],
        };
        let held = [
            CycleDelta::Supersede {
                old_id: 2,
                new_id: 1,
            },
            CycleDelta::Promote {
                fact_id: 3,
                provenance,
            },
        ]
        .map(|delta| ReportedDelta {
            delta,
            ground: "test".into(),
            before: None,
        });
        let record = UnitRecord {
            run: "2026-12-31T01:00:00.000000Z".into(),
            home: 1,
            backend: "test".into(),
            started_at: now,
            ended_at: now,
            failed: None,
            read: Vec::new(),
            more: false,
            segments: Vec::new(),
            no_summary: Vec::new(),
            applied: Vec::new(),
            held: held.into(),
            refused: Vec::new(),
            observed: Vec::new(),
            observed_total: 0,
            pairs_complete: true,
        };
        let unit = {
            let conn = pool.write();
            let model = EmbeddingFingerprint::new("mock", "test", DIM);
            let tx = conn.unchecked_transaction().unwrap();
            crate::store::embedding_meta::record_if_absent(&tx, &model, DIM).unwrap();
            let unit = crate::store::nightly::insert_unit(&tx, &record).unwrap();
            tx.commit().unwrap();
            unit
        };
        let be = backend_with_ann(pool, 0);
        let decide = async |position, act| {
            let decided = be.decide_nightly_proposal(unit, position, act, DIM).await;
            decided.unwrap().decision.made
        };
        let indexed = || {
            let (_, slots) = be.hnsw.as_ref().unwrap().mapping_snapshot();
            let mut ids: Vec<i64> = slots.into_keys().collect();
            ids.sort_unstable();
            ids
        };

        assert_eq!(indexed(), [1, 2, 3]);
        decide(0, ProposalAct::Apply).await;
        assert_eq!(indexed(), [1, 3]);
        decide(0, ProposalAct::Revert).await;
        assert_eq!(indexed(), [1, 2, 3]);

        let pinned = decide(1, ProposalAct::Apply).await.unwrap();
        assert_eq!(indexed(), [1, 2, 3, pinned]);
        decide(1, ProposalAct::Revert).await;
        assert_eq!(indexed(), [1, 2, 3]);
    }
}
