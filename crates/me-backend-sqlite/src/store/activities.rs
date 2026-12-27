//! Store operations for activity records.

use me_types::error::StorageError;
use rusqlite::{Connection, OptionalExtension, params};

use me_types::error::{MemoryError, Result};
use me_types::types::{Activity, ActivityStatus, NewActivity, OutcomeClass};

use super::{classify, parse_timestamp};

/// The most recent activity a new one repeats, within its window. The `+` keeps the sort from
/// choosing `idx_activities_scope_recent`, which walks every activity of the scope.
const REPEATED: &str = "SELECT id, occurrence_count FROM activities
      WHERE session_id = ?1
        AND tool_name = ?2
        AND args_hash = ?3
        AND outcome_class = ?4
        AND scope_id = ?5
        AND machine IS ?8
        AND status IN ('recorded', 'deduplicated', 'promoted')
        AND julianday(?6) - julianday(last_seen) < ?7 / 86400.0
      ORDER BY +last_seen DESC, id
      LIMIT 1";

/// Store facade for the `activities` table.
pub struct ActivityStore<'a> {
    conn: &'a Connection,
}

impl<'a> ActivityStore<'a> {
    pub(crate) const fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Insert a new activity or deduplicate against an existing one.
    ///
    /// Dedup key: `(session_id, tool_name, args_hash, outcome_class, scope_id, machine)` within
    /// `dedup_window_secs` of the most recent matching activity. A `None` machine matches only
    /// another `None`.
    ///
    /// Returns `(id, was_deduplicated)`.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on SQL failure (e.g. FK violation if
    /// `activity.scope_id` references a non-existent scope).
    pub fn insert_or_dedup(
        &self,
        activity: &NewActivity,
        dedup_window_secs: i64,
    ) -> Result<(i64, bool)> {
        let ts = activity.timestamp.to_rfc3339();

        // Check for existing activity within the dedup window.
        let existing: Option<(i64, i64)> = self
            .conn
            .query_row(
                REPEATED,
                params![
                    activity.session_id,
                    activity.tool_name,
                    activity.args_hash,
                    activity.outcome_class.to_string(),
                    activity.scope_id,
                    ts,
                    dedup_window_secs,
                    activity.machine,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(StorageError::backend)?;

        if let Some((existing_id, count)) = existing {
            self.conn
                .execute(
                    "UPDATE activities
                     SET occurrence_count = ?1,
                         last_seen = ?2,
                         status = CASE WHEN status = 'promoted' THEN 'promoted' ELSE 'deduplicated' END,
                         result_summary = COALESCE(?3, result_summary)
                     WHERE id = ?4",
                    params![count + 1, ts, activity.result_summary, existing_id],
                )
                .map_err(classify)?;
            return Ok((existing_id, true));
        }

        // Insert new activity.
        self.conn
            .execute(
                "INSERT INTO activities
                 (session_id, tool_name, args_hash, args, result_summary,
                  outcome_class, status, occurrence_count, first_seen, last_seen, scope_id, machine)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'recorded', 1, ?7, ?7, ?8, ?9)",
                params![
                    activity.session_id,
                    activity.tool_name,
                    activity.args_hash,
                    activity.args.to_string(),
                    activity.result_summary,
                    activity.outcome_class.to_string(),
                    ts,
                    activity.scope_id,
                    activity.machine,
                ],
            )
            .map_err(classify)?;

        let id = self.conn.last_insert_rowid();
        Ok((id, false))
    }

    /// Get an activity by id.
    ///
    /// Made unconditional (removed `#[cfg(test)]`) so the [`SessionStore`](me_storage::SessionStore) trait
    /// impl can call it in non-test builds (#630).
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::NotFound` if no activity with `id` exists.
    /// Returns `MemoryError::Storage` on SQL failure.
    pub fn get(&self, id: i64) -> Result<Activity> {
        self.conn
            .query_row(
                "SELECT id, session_id, tool_name, args_hash, args, result_summary,
                        outcome_class, status, occurrence_count, first_seen, last_seen,
                        scope_id, promoted_fact_id
                 FROM activities WHERE id = ?1",
                params![id],
                row_to_activity,
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    MemoryError::NotFound(format!("activity {id}"))
                }
                other => StorageError::backend(other).into(),
            })
    }

    /// List activities for a session, most recent first.
    ///
    /// Made unconditional (removed `#[cfg(test)]`) so the [`SessionStore`](me_storage::SessionStore) trait
    /// impl can call it in non-test builds (#630).
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on SQL failure.
    pub fn list_by_session(&self, session_id: &str, limit: Option<usize>) -> Result<Vec<Activity>> {
        let base = "SELECT id, session_id, tool_name, args_hash, args, result_summary,
                        outcome_class, status, occurrence_count, first_seen, last_seen,
                        scope_id, promoted_fact_id
                 FROM activities
                 WHERE session_id = ?1
                 ORDER BY last_seen DESC";
        let limit_i64: i64 = limit.map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX));
        let sql = format!("{base} LIMIT ?2");
        let mut stmt = self.conn.prepare(&sql).map_err(StorageError::backend)?;
        let rows = stmt
            .query_map(params![session_id, limit_i64], row_to_activity)
            .map_err(StorageError::backend)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(|e| StorageError::backend(e).into())
    }

    /// List recent activities for a set of scope IDs, most recent first.
    ///
    /// Uses `idx_activities_scope_recent` for efficient lookup.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Serialization` if the scope-id list cannot be JSON-encoded,
    /// or `MemoryError::Storage` on backend/SQL failure.
    pub fn list_recent_by_scope(&self, scope_ids: &[i64], limit: usize) -> Result<Vec<Activity>> {
        if scope_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids_json = serde_json::to_string(scope_ids).map_err(MemoryError::Serialization)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, session_id, tool_name, args_hash, args, result_summary,
                        outcome_class, status, occurrence_count, first_seen, last_seen,
                        scope_id, promoted_fact_id
                 FROM activities
                 WHERE scope_id IN (SELECT value FROM json_each(?1))
                 ORDER BY last_seen DESC
                 LIMIT ?2",
            )
            .map_err(StorageError::backend)?;
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt
            .query_map(params![ids_json, limit_i64], row_to_activity)
            .map_err(StorageError::backend)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(|e| StorageError::backend(e).into())
    }

    /// Update the status of an activity and optionally link to a promoted fact.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::NotFound` if no activity with `id` exists.
    /// Returns `MemoryError::Storage` on SQL failure.
    pub fn update_status(
        &self,
        id: i64,
        status: ActivityStatus,
        promoted_fact_id: Option<i64>,
    ) -> Result<()> {
        let rows = self
            .conn
            .execute(
                "UPDATE activities SET status = ?1, promoted_fact_id = ?2 WHERE id = ?3",
                params![status.to_string(), promoted_fact_id, id],
            )
            .map_err(StorageError::backend)?;
        if rows == 0 {
            return Err(MemoryError::NotFound(format!("activity {id}")));
        }
        Ok(())
    }

    /// Clear `promoted_fact_id` on every activity that names one of `fact_ids`, so those
    /// facts can be hard-deleted: the column has no `ON DELETE` action. Returns the number
    /// of activities unlinked.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on SQL failure.
    pub fn unlink_promoted_facts(&self, fact_ids: &[i64]) -> Result<usize> {
        if fact_ids.is_empty() {
            return Ok(0);
        }
        let ids_json = serde_json::to_string(fact_ids).map_err(StorageError::backend)?;
        self.conn
            .execute(
                "UPDATE activities SET promoted_fact_id = NULL
                 WHERE promoted_fact_id IN (SELECT value FROM json_each(?1))",
                params![ids_json],
            )
            .map_err(|e| StorageError::backend(e).into())
    }

    /// Count activities in a session.
    ///
    /// Made unconditional (removed `#[cfg(test)]`) so the [`SessionStore`](me_storage::SessionStore) trait
    /// impl can call it in non-test builds (#630).
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on SQL failure.
    pub fn count_by_session(&self, session_id: &str) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM activities WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .map_err(|e| StorageError::backend(e).into())
    }
}

fn row_to_activity(row: &rusqlite::Row<'_>) -> rusqlite::Result<Activity> {
    let status_str: String = row.get("status")?;
    let status = status_str.parse::<ActivityStatus>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            7,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;
    let args_str: String = row.get("args")?;
    let args: serde_json::Value = serde_json::from_str(&args_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;
    let first_seen_str: String = row.get("first_seen")?;
    let last_seen_str: String = row.get("last_seen")?;
    // `OutcomeClass::from_str` is infallible (the open `Other` arm captures any
    // stored string), so any historical `outcome_class` value round-trips losslessly.
    let outcome_class_str: String = row.get("outcome_class")?;
    let Ok(outcome_class) = outcome_class_str.parse::<OutcomeClass>();

    Ok(Activity {
        id: row.get("id")?,
        session_id: row.get("session_id")?,
        tool_name: row.get("tool_name")?,
        args_hash: row.get("args_hash")?,
        args,
        result_summary: row.get("result_summary")?,
        outcome_class,
        status,
        occurrence_count: row.get("occurrence_count")?,
        first_seen: parse_timestamp(&first_seen_str)?,
        last_seen: parse_timestamp(&last_seen_str)?,
        scope_id: row.get("scope_id")?,
        promoted_fact_id: row.get("promoted_fact_id")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use me_types::types::Timestamp;

    fn setup() -> Connection {
        crate::test_util::setup_memory_db()
    }

    /// Every captured tool call runs this lookup, so its cost must not grow with its scope.
    #[test]
    fn the_dedup_lookup_uses_its_index() {
        let conn = setup();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {REPEATED}"))
            .unwrap()
            .query_map(
                params!["s", "Bash", "h", "success", 1, "t", 300, "m"],
                |r| r.get(3),
            )
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_activities_dedup")),
            "{plan:?}"
        );
    }

    #[test]
    fn insert_new_activity() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        let activity = NewActivity {
            session_id: "sess-1".into(),
            tool_name: "Read".into(),
            args_hash: "abc123def456abc123def456abc123de".into(),
            args: serde_json::json!({"path": "/foo/bar.rs"}),
            result_summary: Some("200 lines".into()),
            outcome_class: OutcomeClass::Success,
            timestamp: Timestamp::now(),
            scope_id: 1,
            machine: None,
        };
        let (id, deduped) = store.insert_or_dedup(&activity, 300).unwrap();
        assert!(!deduped);
        assert!(id > 0);

        let fetched = store.get(id).unwrap();
        assert_eq!(fetched.tool_name, "Read");
        assert_eq!(fetched.occurrence_count, 1);
        assert_eq!(fetched.status, ActivityStatus::Recorded);
    }

    #[test]
    fn activities_of_two_machines_never_deduplicate() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        let from = |machine: Option<&str>| NewActivity {
            session_id: "same-session".into(),
            tool_name: "Bash".into(),
            args_hash: "abc123def456abc123def456abc123de".into(),
            args: serde_json::json!({"command": "ls"}),
            result_summary: None,
            outcome_class: OutcomeClass::Success,
            timestamp: Timestamp::now(),
            scope_id: 1,
            machine: machine.map(str::to_owned),
        };

        let (laptop, deduped) = store.insert_or_dedup(&from(Some("laptop")), 300).unwrap();
        assert!(!deduped);
        let (desktop, deduped) = store.insert_or_dedup(&from(Some("desktop")), 300).unwrap();
        assert!(!deduped, "another machine never joins the row");
        assert_ne!(laptop, desktop);
        let (none, deduped) = store.insert_or_dedup(&from(None), 300).unwrap();
        assert!(!deduped, "a keyless call never joins a machine's row");
        assert!(![laptop, desktop].contains(&none));

        let (again, deduped) = store.insert_or_dedup(&from(Some("laptop")), 300).unwrap();
        assert!(deduped, "the same machine still does");
        assert_eq!(again, laptop);
        let (again, deduped) = store.insert_or_dedup(&from(None), 300).unwrap();
        assert!(deduped, "so do keyless calls");
        assert_eq!(again, none);
    }

    /// #485 regression guard: the store setup must run with FK enforcement ON. With
    /// it OFF, an activity whose `scope_id` references a non-existent scope inserts
    /// silently; with it ON, the FK constraint (`activities.scope_id REFERENCES
    /// scopes(id)`) rejects it. This pins the *effective* setting: under the bundled
    /// build (`SQLITE_DEFAULT_FOREIGN_KEYS=1`) it cannot detect a lost pragma line, but it
    /// fails on a non-bundled build that loses it (#1050).
    #[test]
    fn insert_with_dangling_scope_fk_is_rejected() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        let activity = NewActivity {
            session_id: "sess-fk".into(),
            tool_name: "Read".into(),
            args_hash: "ffffffffffffffffffffffffffffffff".into(),
            args: serde_json::json!({}),
            result_summary: None,
            outcome_class: OutcomeClass::Success,
            timestamp: Timestamp::now(),
            scope_id: 999_999, // no such scope → FK violation when enforcement is ON
            machine: None,
        };
        let err = store
            .insert_or_dedup(&activity, 300)
            .expect_err("dangling scope_id FK must be rejected when foreign_keys=ON (#485)");
        // Assert the rejection is the FK constraint *specifically* — not an
        // incidental NOT NULL / UNIQUE / CHECK / JSON error. A bare `is_err()`
        // would pass for the wrong reason if a future schema change made the
        // insert fail some other way, silently masking a lost FK pragma.
        assert!(
            err.to_string().to_lowercase().contains("foreign key"),
            "expected a FOREIGN KEY violation (proof the pragma is ON); got: {err}"
        );
    }

    /// Persist every [`OutcomeClass`] variant through the real `SQLite` `TEXT`
    /// column and read it back, proving the `to_string()` -> column ->
    /// `from_str()` round-trip in [`row_to_activity`] (the entire #347
    /// back-compat justification) holds across the persistence seam — not just
    /// in the isolated `Display`/`FromStr` unit tests.
    #[test]
    fn outcome_class_roundtrips_through_sqlite() {
        let conn = setup();
        let store = ActivityStore::new(&conn);

        // One row per variant. `args_hash` is varied per variant so the dedup
        // index never collapses two inserts (the round-trip, not dedup, is what
        // we are exercising) — each insert is therefore a fresh row.
        let cases = [
            OutcomeClass::Success,
            OutcomeClass::Error,
            OutcomeClass::TestFailure,
            OutcomeClass::Other("vendor-x".into()),
        ];

        for (i, expected) in cases.into_iter().enumerate() {
            let activity = NewActivity {
                session_id: "sess-roundtrip".into(),
                tool_name: "Bash".into(),
                args_hash: format!("hash{i:028}"),
                args: serde_json::json!({"cmd": "cargo test"}),
                result_summary: None,
                outcome_class: expected.clone(),
                timestamp: Timestamp::now(),
                scope_id: 1,
                machine: None,
            };
            let (id, deduped) = store.insert_or_dedup(&activity, 300).unwrap();
            assert!(!deduped, "fresh args_hash must not dedup for {expected:?}");

            let fetched = store.get(id).unwrap();
            assert_eq!(
                fetched.outcome_class, expected,
                "outcome_class did not survive the SQLite round-trip"
            );
        }
    }

    #[test]
    fn dedup_within_window() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        let activity = NewActivity {
            session_id: "sess-1".into(),
            tool_name: "Read".into(),
            args_hash: "abc123def456abc123def456abc123de".into(),
            args: serde_json::json!({"path": "/foo/bar.rs"}),
            result_summary: Some("200 lines".into()),
            outcome_class: OutcomeClass::Success,
            timestamp: Timestamp::now(),
            scope_id: 1,
            machine: None,
        };

        let (id1, deduped1) = store.insert_or_dedup(&activity, 300).unwrap();
        assert!(!deduped1);

        let (id2, deduped2) = store.insert_or_dedup(&activity, 300).unwrap();
        assert!(deduped2);
        assert_eq!(id1, id2);

        let fetched = store.get(id1).unwrap();
        assert_eq!(fetched.occurrence_count, 2);
        assert_eq!(fetched.status, ActivityStatus::Deduplicated);
    }

    #[test]
    fn different_outcome_class_not_deduped() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        let success = NewActivity {
            session_id: "sess-1".into(),
            tool_name: "Bash".into(),
            args_hash: "abc123def456abc123def456abc123de".into(),
            args: serde_json::json!({"cmd": "cargo test"}),
            result_summary: Some("ok".into()),
            outcome_class: OutcomeClass::Success,
            timestamp: Timestamp::now(),
            scope_id: 1,
            machine: None,
        };
        let failure = NewActivity {
            outcome_class: OutcomeClass::Error,
            result_summary: Some("FAILED".into()),
            ..success.clone()
        };

        let (id1, _) = store.insert_or_dedup(&success, 300).unwrap();
        let (id2, deduped) = store.insert_or_dedup(&failure, 300).unwrap();
        assert!(!deduped);
        assert_ne!(id1, id2);
    }

    #[test]
    fn list_by_session() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        for i in 0..5 {
            let a = NewActivity {
                session_id: "sess-1".into(),
                tool_name: format!("Tool{i}"),
                args_hash: format!("hash{i:032}"),
                args: serde_json::json!({}),
                result_summary: None,
                outcome_class: OutcomeClass::Success,
                timestamp: Timestamp::now(),
                scope_id: 1,
                machine: None,
            };
            store.insert_or_dedup(&a, 300).unwrap();
        }
        let list = store.list_by_session("sess-1", Some(3)).unwrap();
        assert_eq!(list.len(), 3);

        let count = store.count_by_session("sess-1").unwrap();
        assert_eq!(count, 5);
    }

    #[test]
    fn list_recent_by_scope() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        for i in 0..3 {
            let a = NewActivity {
                session_id: "sess-1".into(),
                tool_name: format!("Tool{i}"),
                args_hash: format!("hash{i:032}"),
                args: serde_json::json!({}),
                result_summary: None,
                outcome_class: OutcomeClass::Success,
                timestamp: Timestamp::now(),
                scope_id: 1,
                machine: None,
            };
            store.insert_or_dedup(&a, 300).unwrap();
        }
        let list = store.list_recent_by_scope(&[1], 10).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(
            store.list_recent_by_scope(&[1], usize::MAX).unwrap().len(),
            3,
            "a limit past i64::MAX saturates, as in list_by_session"
        );

        let empty = store.list_recent_by_scope(&[], 10).unwrap();
        assert_eq!(empty, []);
    }

    #[test]
    fn update_status() {
        let conn = setup();
        let store = ActivityStore::new(&conn);
        let a = NewActivity {
            session_id: "sess-1".into(),
            tool_name: "Bash".into(),
            args_hash: "abc123def456abc123def456abc123de".into(),
            args: serde_json::json!({"cmd": "git commit"}),
            result_summary: Some("committed".into()),
            outcome_class: OutcomeClass::Success,
            timestamp: Timestamp::now(),
            scope_id: 1,
            machine: None,
        };
        let (id, _) = store.insert_or_dedup(&a, 300).unwrap();

        // Test without a promoted_fact_id (fact FK would require a real fact).
        store
            .update_status(id, ActivityStatus::Promoted, None)
            .unwrap();
        let fetched = store.get(id).unwrap();
        assert_eq!(fetched.status, ActivityStatus::Promoted);
        assert_eq!(fetched.promoted_fact_id, None);
    }
}
