use me_types::error::StorageError;
use me_types::types::Timestamp;
use rusqlite::{Connection, params};

use crate::store::classify;
use crate::store::upcaster::UpcasterRegistry;
use me_types::error::{MemoryError, Result};
use me_types::types::{Event, EventType, NewEvent};

// `EventFilter` relocated to `me_types::types` (#629 — the dialect-free storage port
// must not reference a type living inside the SQLite store). Shim preserves the
// original `crate::store::events::EventFilter` path.
pub use me_types::types::EventFilter;

/// Outcome signals per fact and outcome, for the facts in the JSON array `?1`. The event type is a
/// literal so that the partial index `idx_events_outcome` can serve it.
pub(crate) const COUNT_OUTCOME_SIGNALS_BATCH: &str =
    "SELECT json_extract(payload, '$.fact_id') AS fid,
        json_extract(payload, '$.outcome') AS outcome,
        COUNT(*) AS cnt
 FROM events
 WHERE event_type = 'OutcomeSignal'
   AND json_extract(payload, '$.fact_id') IN (SELECT value FROM json_each(?1))
 GROUP BY fid, outcome";

/// Store for the append-only event log.
pub struct EventStore<'a> {
    conn: &'a Connection,
    registry: &'a UpcasterRegistry,
}

#[must_use]
pub const fn event_type_to_str(et: &EventType) -> &'static str {
    match et {
        EventType::Interaction => "Interaction",
        EventType::ToolCall => "ToolCall",
        EventType::MemoryOp => "MemoryOp",
        EventType::SystemEvent => "SystemEvent",
        EventType::OutcomeSignal => "OutcomeSignal",
    }
}

/// Parse an `event_type` string read back from the store into the core
/// [`EventType`].
///
/// Values are written via [`event_type_to_str`], so a token that names no known
/// variant is **data-integrity corruption** (the `event_type` column was tampered
/// with or otherwise corrupted), not a missing row. It maps to
/// [`MemoryError::Internal`] (a terminal "this shouldn't happen" / corrupt state,
/// #560), **not** [`MemoryError::NotFound`] — `NotFound` means "the requested row
/// is absent", a semantically distinct, recoverable condition (#366). The message
/// embeds the offending token verbatim for diagnostics.
///
/// What a *read-path* caller sees, end-to-end: the read site ([`row_to_event`])
/// boxes this `Internal` into `rusqlite::Error::FromSqlConversionFailure`; at the
/// call site `.map_err(StorageError::backend)` stringifies that rusqlite error
/// (whose `Display` embeds the boxed `Internal`'s message) into a
/// `StorageError::Backend`, which `?` then lifts to [`MemoryError::Storage`]
/// (#926). So the surfaced top-level variant is `Storage(StorageError::Backend)` —
/// a backend/data error, and crucially **not** `NotFound`, the conflation #366
/// reported — with the `Internal`'s diagnostic message preserved as a substring of
/// the `Backend` string. The structured `Internal` value here is therefore the
/// directly-observable error only for a *direct* caller; the read path re-classifies
/// it to `Storage(Backend)`. Both surfaced behaviors are covered by tests
/// (`corrupt_event_type_read_path_surfaces_storage_not_notfound` for the end-to-end
/// path, `str_to_event_type_rejects_unknown_as_internal` for the direct call).
fn str_to_event_type(s: &str) -> Result<EventType> {
    match s {
        "Interaction" => Ok(EventType::Interaction),
        "ToolCall" => Ok(EventType::ToolCall),
        "MemoryOp" => Ok(EventType::MemoryOp),
        "SystemEvent" => Ok(EventType::SystemEvent),
        "OutcomeSignal" => Ok(EventType::OutcomeSignal),
        other => Err(MemoryError::Internal(format!(
            "corrupt stored event_type: {other}"
        ))),
    }
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    let timestamp_str: String = row.get("timestamp")?;
    let event_type_str: String = row.get("event_type")?;
    let payload_str: String = row.get("payload")?;

    let timestamp = Timestamp::parse_rfc3339(&timestamp_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?;

    let event_type = str_to_event_type(&event_type_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
    })?;

    let payload: serde_json::Value = serde_json::from_str(&payload_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;

    let created_at_str: Option<String> = row.get("created_at")?;
    let created_at = created_at_str
        .as_deref()
        .map(|s| {
            Timestamp::parse_rfc3339(s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        })
        .transpose()?;

    let event_revision: i64 = row.get("event_revision")?;

    Ok(Event {
        id: row.get("id")?,
        timestamp,
        event_type,
        payload,
        source: row.get("source")?,
        session_id: row.get("session_id")?,
        scope_id: row.get("scope_id")?,
        origin_node_id: row.get("origin_node_id")?,
        sequence_id: row.get("sequence_id")?,
        created_at,
        event_revision: u16::try_from(event_revision).map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                10, // event_revision column index
                rusqlite::types::Type::Integer,
                format!("event_revision {event_revision} out of u16 range").into(),
            )
        })?,
    })
}

impl<'a> EventStore<'a> {
    /// Create a new `EventStore` borrowing the given connection and upcaster registry.
    #[must_use]
    pub(crate) const fn new(conn: &'a Connection, registry: &'a UpcasterRegistry) -> Self {
        Self { conn, registry }
    }

    /// Insert a new event, returning its auto-assigned id.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on insert failure.
    pub fn insert(&self, event: &NewEvent) -> Result<i64> {
        let timestamp_str = event.timestamp.to_rfc3339();
        let event_type_str = event_type_to_str(&event.event_type);
        let payload_str = serde_json::to_string(&event.payload)?;

        let created_at_str = event.created_at.map(|dt| dt.to_rfc3339());

        self.conn
            .execute(
                "INSERT INTO events (timestamp, event_type, payload, source, session_id, scope_id,
                origin_node_id, sequence_id, created_at, event_revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    timestamp_str,
                    event_type_str,
                    payload_str,
                    event.source,
                    event.session_id,
                    event.scope_id,
                    event.origin_node_id,
                    event.sequence_id,
                    created_at_str,
                    i64::from(self.registry.latest_revision(event_type_str)),
                ],
            )
            .map_err(classify)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Get an event by id.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::NotFound` if the id doesn't exist.
    pub fn get(&self, id: i64) -> Result<Event> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, timestamp, event_type, payload, source, session_id, scope_id,
                    origin_node_id, sequence_id, created_at, event_revision
             FROM events WHERE id = ?1",
            )
            .map_err(StorageError::backend)?;
        let mut rows = stmt
            .query_map(params![id], row_to_event)
            .map_err(StorageError::backend)?;
        match rows.next() {
            Some(Ok(event)) => Ok(event),
            Some(Err(e)) => Err(StorageError::backend(e).into()),
            None => Err(MemoryError::NotFound(format!("event {id}"))),
        }
    }

    /// List events matching the filter.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on query failure.
    pub fn list(&self, filter: &EventFilter) -> Result<Vec<Event>> {
        let (sql, values) = build_filter_query(
            "SELECT id, timestamp, event_type, payload, source, session_id, scope_id,
                    origin_node_id, sequence_id, created_at, event_revision FROM events",
            filter,
        );
        let mut stmt = self.conn.prepare(&sql).map_err(StorageError::backend)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), row_to_event)
            .map_err(StorageError::backend)?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row.map_err(StorageError::backend)?);
        }
        Ok(events)
    }

    /// Iterate all events row-by-row, calling `f` for each.
    ///
    /// Unlike [`Self::list`], this never allocates a `Vec` — each event is
    /// deserialized, passed to the callback, and dropped before the next
    /// row is read.  Suitable for streaming serialization of large databases.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on SQL failure, or propagates any
    /// error returned by `f`.
    pub fn for_each<F>(&self, mut f: F) -> Result<()>
    where
        F: FnMut(Event) -> Result<()>,
    {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, timestamp, event_type, payload, source, session_id, scope_id,
                    origin_node_id, sequence_id, created_at, event_revision
             FROM events ORDER BY timestamp ASC",
            )
            .map_err(StorageError::backend)?;
        let mut rows = stmt.query([]).map_err(StorageError::backend)?;
        while let Some(row) = rows.next().map_err(StorageError::backend)? {
            let event = row_to_event(row).map_err(StorageError::backend)?;
            f(event)?;
        }
        Ok(())
    }

    /// Count events matching the filter.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on query failure.
    pub fn count(&self, filter: &EventFilter) -> Result<i64> {
        let (sql, values) = build_filter_query("SELECT COUNT(*) FROM events", filter);
        let mut stmt = self.conn.prepare(&sql).map_err(StorageError::backend)?;
        let count = stmt
            .query_row(rusqlite::params_from_iter(values), |row| row.get(0))
            .map_err(StorageError::backend)?;
        Ok(count)
    }

    /// Get an event by id with upcasted payload.
    ///
    /// Unlike [`Self::get`], this applies the upcaster chain to transform
    /// the payload from its stored revision to the latest revision.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::NotFound` if the id doesn't exist.
    /// Returns `MemoryError::Migration` if upcasting fails.
    pub fn get_upcasted(&self, id: i64) -> Result<Event> {
        let event = self.get(id)?;
        self.apply_upcasting(event)
    }

    /// List events matching the filter with upcasted payloads.
    ///
    /// Unlike [`Self::list`], this applies the upcaster chain to transform
    /// each event's payload from its stored revision to the latest revision.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` on query failure.
    /// Returns `MemoryError::Migration` if upcasting fails.
    pub fn list_upcasted(&self, filter: &EventFilter) -> Result<Vec<Event>> {
        let events = self.list(filter)?;
        events
            .into_iter()
            .map(|e| self.apply_upcasting(e))
            .collect()
    }

    /// Apply the upcaster chain to an event's payload.
    fn apply_upcasting(&self, mut event: Event) -> Result<Event> {
        let event_type_str = event_type_to_str(&event.event_type);
        let (new_payload, new_rev) =
            self.registry
                .upcast(event_type_str, event.event_revision, event.payload)?;
        event.payload = new_payload;
        event.event_revision = new_rev;
        Ok(event)
    }
}

/// Build a filtered SQL query with dynamic WHERE clauses.
/// Returns the SQL string and a Vec of boxed parameter values.
fn build_filter_query(
    base: &str,
    filter: &EventFilter,
) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    let mut idx = 1;

    if let Some(ref since) = filter.since {
        clauses.push(format!("timestamp >= ?{idx}"));
        values.push(Box::new(since.to_rfc3339()));
        idx += 1;
    }
    if let Some(ref until) = filter.until {
        clauses.push(format!("timestamp <= ?{idx}"));
        values.push(Box::new(until.to_rfc3339()));
        idx += 1;
    }
    if let Some(ref session_id) = filter.session_id {
        clauses.push(format!("session_id = ?{idx}"));
        values.push(Box::new(session_id.clone()));
        idx += 1;
    }
    if let Some(ref event_type) = filter.event_type {
        clauses.push(format!("event_type = ?{idx}"));
        values.push(Box::new(event_type_to_str(event_type).to_string()));
        idx += 1;
    }
    if let Some(ref source) = filter.source {
        clauses.push(format!("source = ?{idx}"));
        values.push(Box::new(source.clone()));
        idx += 1;
    }
    if let Some(id_min) = filter.id_min {
        clauses.push(format!("id >= ?{idx}"));
        values.push(Box::new(id_min));
        idx += 1;
    }
    if let Some(id_max) = filter.id_max {
        clauses.push(format!("id <= ?{idx}"));
        values.push(Box::new(id_max));
        idx += 1;
    }

    let mut sql = base.to_string();
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    if filter.order_by_id {
        sql.push_str(" ORDER BY id ASC");
    } else {
        sql.push_str(" ORDER BY timestamp ASC");
    }

    if let Some(limit) = filter.limit {
        use std::fmt::Write;
        let _ = write!(sql, " LIMIT ?{idx}");
        values.push(Box::new(i64::try_from(limit).unwrap_or(i64::MAX)));
    }

    (sql, values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::schema::{init_schema, open_memory};

    fn setup() -> Connection {
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        conn
    }

    fn make_event(source: &str, session_id: Option<&str>) -> NewEvent {
        me_types::test_util::new_event(source, session_id)
    }

    #[test]
    fn insert_returns_id() {
        let conn = setup();
        let registry = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &registry);
        let id = store.insert(&make_event("test", None)).unwrap();
        assert_eq!(id, 1);
        let id2 = store.insert(&make_event("test", None)).unwrap();
        assert_eq!(id2, 2);
    }

    #[test]
    fn get_round_trip() {
        let conn = setup();
        let registry = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &registry);
        let event = make_event("src1", Some("sess-1"));
        let id = store.insert(&event).unwrap();
        let retrieved = store.get(id).unwrap();
        assert_eq!(retrieved.id, id);
        assert_eq!(retrieved.source, "src1");
        assert_eq!(retrieved.session_id, Some("sess-1".into()));
        assert_eq!(retrieved.event_type, EventType::Interaction);
    }

    #[test]
    fn get_not_found() {
        let conn = setup();
        let registry = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &registry);
        let err = store.get(999).unwrap_err();
        assert!(matches!(err, MemoryError::NotFound(_)));
    }

    /// #366 end-to-end (read path): corrupt the stored `event_type` of a real row,
    /// then read it back through the normal `EventStore::get` path and assert the
    /// **actual user-visible** `MemoryError`.
    ///
    /// The isolated [`str_to_event_type_rejects_unknown_as_internal`] test below
    /// only exercises the private helper; the production caller (`row_to_event`)
    /// boxes its error into `rusqlite::Error::FromSqlConversionFailure`, which the
    /// call site maps via `.map_err(StorageError::backend)` and `?` lifts to
    /// [`MemoryError::Storage`] (#926). So the helper's `Internal` never reaches a
    /// read-path caller as the top-level variant.
    ///
    /// What #366 actually demanded — *do not surface [`MemoryError::NotFound`] for
    /// a corrupt enum* — is met end-to-end: the surfaced variant is
    /// `Storage(StorageError::Backend)` (a backend/data error), distinct from
    /// `NotFound`, with `Internal("corrupt stored event_type: …")`'s message
    /// preserved inside the `Backend` string. Unlike `facts`, the
    /// `events.event_type` column has **no** CHECK constraint, so this corruption is
    /// reachable through a plain UPDATE.
    #[test]
    fn corrupt_event_type_read_path_surfaces_storage_not_notfound() {
        let conn = setup();
        let registry = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &registry);
        let id = store.insert(&make_event("p", None)).unwrap();
        conn.execute(
            "UPDATE events SET event_type = 'bogus' WHERE id = ?1",
            params![id],
        )
        .unwrap();

        let err = store.get(id).unwrap_err();
        // The user-visible top-level variant is Storage(Backend): the helper's
        // Internal is boxed by FromSqlConversionFailure, then the call site maps it
        // via StorageError::backend and `?` lifts StorageError into Storage (#926).
        assert!(
            matches!(
                err,
                MemoryError::Storage(me_types::error::StorageError::Backend(_))
            ),
            "read-path corrupt event_type must surface Storage(Backend), got {err:?}"
        );
        // #366's actual harm — surfacing NotFound for a corrupt enum — is gone.
        assert!(
            !matches!(err, MemoryError::NotFound(_)),
            "a corrupt stored event_type must never read back as NotFound (#366), got {err:?}"
        );
        // The diagnostic helper message survives as the boxed source.
        assert!(
            err.to_string().contains("corrupt stored event_type"),
            "the diagnostic message must be preserved through the box, got {err}"
        );
    }

    #[test]
    fn str_to_event_type_rejects_unknown_as_internal() {
        // An `event_type` string read back from the DB that names no known
        // variant is a data-integrity failure (the store wrote it via
        // `event_type_to_str`, so a value that does not parse means the row is
        // corrupt) — NOT a missing-row condition. It must map to
        // `MemoryError::Internal`, never `MemoryError::NotFound` (#366).
        let err = str_to_event_type("Bogus").unwrap_err();
        assert!(
            matches!(err, MemoryError::Internal(_)),
            "expected Internal, got {err:?}"
        );
        // The message stays greppable: it carries the offending token verbatim.
        assert!(
            err.to_string().contains("Bogus"),
            "message must include the offending string, got {err}"
        );
        assert!(
            !matches!(err, MemoryError::NotFound(_)),
            "an unparseable stored enum is not a NotFound condition"
        );
    }

    #[test]
    fn list_with_session_id_filter() {
        let conn = setup();
        let registry = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &registry);
        store.insert(&make_event("a", Some("sess-1"))).unwrap();
        store.insert(&make_event("b", Some("sess-2"))).unwrap();
        store.insert(&make_event("c", Some("sess-1"))).unwrap();

        let filter = EventFilter {
            session_id: Some("sess-1".into()),
            ..EventFilter::default()
        };
        let results = store.list(&filter).unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|e| e.session_id == Some("sess-1".into()))
        );
    }

    #[test]
    fn count_matches_list() {
        let conn = setup();
        let registry = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &registry);
        store.insert(&make_event("a", Some("sess-1"))).unwrap();
        store.insert(&make_event("b", Some("sess-2"))).unwrap();
        store.insert(&make_event("c", Some("sess-1"))).unwrap();

        let filter = EventFilter {
            session_id: Some("sess-1".into()),
            ..EventFilter::default()
        };
        let count = store.count(&filter).unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn json_payload_round_trip() {
        let conn = setup();
        let registry = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &registry);
        let payload = serde_json::json!({
            "nested": {"array": [1, 2, 3]},
            "bool": true,
            "null_val": null
        });
        let event = NewEvent {
            timestamp: Timestamp::now(),
            event_type: EventType::ToolCall,
            payload: payload.clone(),
            source: "test".into(),
            session_id: None,
            scope_id: 1,
            origin_node_id: "local".into(),
            sequence_id: 0,
            created_at: None,
        };
        let id = store.insert(&event).unwrap();
        let retrieved = store.get(id).unwrap();
        assert_eq!(retrieved.payload, payload);
        assert_eq!(retrieved.event_type, EventType::ToolCall);
    }

    #[test]
    fn get_returns_raw_event() {
        let conn = setup();
        // Insert with empty registry → stamped at revision 1
        let empty_reg = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &empty_reg);
        let id = store.insert(&make_event("test", None)).unwrap();

        // Now read with a registry that has upcasters
        let mut registry = UpcasterRegistry::new();
        registry.register("Interaction", 1, |mut v| {
            v["upcasted"] = serde_json::json!(true);
            Ok(v)
        });
        let store2 = EventStore::new(&conn, &registry);

        // Raw get() does NOT apply upcasting — returns stored payload
        let raw = store2.get(id).unwrap();
        assert!(raw.payload.get("upcasted").is_none());
        assert_eq!(raw.event_revision, 1); // stored at revision 1
    }

    #[test]
    fn get_upcasted_transforms_payload() {
        let conn = setup();
        // Insert with empty registry → stored at revision 1
        let empty_reg = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &empty_reg);
        let id = store.insert(&make_event("test", None)).unwrap();

        // Read with upcaster registry
        let mut registry = UpcasterRegistry::new();
        registry.register("Interaction", 1, |mut v| {
            v["upcasted"] = serde_json::json!(true);
            Ok(v)
        });
        let store2 = EventStore::new(&conn, &registry);

        // get_upcasted() applies the chain: revision 1 → 2
        let upcasted = store2.get_upcasted(id).unwrap();
        assert_eq!(upcasted.payload["upcasted"], true);
        assert_eq!(upcasted.event_revision, 2);
    }

    #[test]
    fn list_upcasted_transforms_all() {
        let conn = setup();
        // Insert with empty registry → stored at revision 1
        let empty_reg = UpcasterRegistry::new();
        let store = EventStore::new(&conn, &empty_reg);
        store.insert(&make_event("a", None)).unwrap();
        store.insert(&make_event("b", None)).unwrap();

        // Read with upcaster registry
        let mut registry = UpcasterRegistry::new();
        registry.register("Interaction", 1, |mut v| {
            v["version"] = serde_json::json!("v2");
            Ok(v)
        });
        let store2 = EventStore::new(&conn, &registry);

        let raw = store2.list(&EventFilter::default()).unwrap();
        assert!(raw.iter().all(|e| e.payload.get("version").is_none()));

        let upcasted = store2.list_upcasted(&EventFilter::default()).unwrap();
        assert_eq!(upcasted.len(), 2);
        assert!(upcasted.iter().all(|e| e.payload["version"] == "v2"));
        assert!(upcasted.iter().all(|e| e.event_revision == 2));
    }

    #[test]
    fn insert_stamps_latest_revision() {
        let conn = setup();
        let mut registry = UpcasterRegistry::new();
        // Interaction has upcasters 1→2 and 2→3, so latest = 3
        registry.register("Interaction", 1, Ok);
        registry.register("Interaction", 2, Ok);
        let store = EventStore::new(&conn, &registry);

        let id = store.insert(&make_event("test", None)).unwrap();
        let event = store.get(id).unwrap();
        assert_eq!(event.event_revision, 3); // stamped at latest
    }

    #[test]
    fn serde_event_revision_compat() {
        // Event JSON without event_revision deserializes with default 1
        let json = r#"{
            "id": 1,
            "timestamp": "2024-01-01T00:00:00Z",
            "event_type": "Interaction",
            "payload": {},
            "source": "test",
            "session_id": null,
            "scope_id": 1,
            "origin_node_id": "local",
            "sequence_id": 0,
            "created_at": null
        }"#;
        let event: me_types::types::Event = serde_json::from_str(json).unwrap();
        assert_eq!(event.event_revision, 1);

        // With explicit event_revision
        let json_v3 = r#"{
            "id": 1,
            "timestamp": "2024-01-01T00:00:00Z",
            "event_type": "Interaction",
            "payload": {},
            "source": "test",
            "session_id": null,
            "scope_id": 1,
            "origin_node_id": "local",
            "sequence_id": 0,
            "created_at": null,
            "event_revision": 3
        }"#;
        let event_v3: me_types::types::Event = serde_json::from_str(json_v3).unwrap();
        assert_eq!(event_v3.event_revision, 3);
    }
}
