//! Correcting a captured turn's lane (#1215, ADR-0021 section 12).
//!
//! A captured event keeps the lane its client declared, under `project.facts.lane`. A
//! maintenance record appended with the server stopped corrects it: an event with
//! `source = "maintenance"` whose payload is
//! `{"op": "relane", "version": 1, "machine", "event_rows", "lane", "reason", "actor",
//! "legacy_call_links"}`. A reader folds the records in log order over the captured lane, so
//! the log alone gives every event's effective lane again.
//!
//! A tool call recorded by the MCP server has no lane of its own unless its request carried
//! one: it takes the effective lane of the first tool capture linked to it (ADR-0020 section 8).
//! A capture stores that link as [`LINKED_CALL_EVENT`]; a capture written before it did keeps
//! only a receipt, whose link a correction record copies into `legacy_call_links`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::error::{ConflictError, MemoryError, Result};
use crate::limits::check_json_size;
use crate::redact;
use crate::types::lifecycle::{LINKED_CALL_EVENT, OrderKey};
use crate::types::{Event, EventFilter, EventType, Lane, NewEvent, Timestamp, is_dns_label};

use super::MemoryEngine;
use super::lifecycle::{Origin, holds_a_token};

/// The `op` of a lane correction.
const OP: &str = "relane";
/// The only record version there is.
const VERSION: u64 = 1;
/// Events read per page of a scan.
const PAGE: usize = 1000;

/// What [`MemoryEngine::relane`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relaned {
    /// A correction record was appended.
    Appended {
        /// The record's event row ID.
        record: i64,
        /// How many captures it names.
        events: usize,
    },
    /// Every named capture already has the lane asked for: nothing was written.
    Unchanged {
        /// How many captures were checked.
        events: usize,
    },
}

/// The `(machine, event ID)` of a capture row, the delivery key it was stored under. Any other
/// row (an MCP call record, a maintenance record, an event another API appended) has none.
///
/// A live capture and an imported copy of the harness's own record are captures; a receipt-only
/// quarantine or skip stores no row. The writer and the reader both decide with this.
fn capture_key(event: &Event) -> Option<(&str, &str)> {
    let node = event.origin_node_id.as_str();
    if node != Origin::Live.node() && node != Origin::Backfill.node() {
        return None;
    }
    Some((
        event.payload.get("machine")?.as_str()?,
        event.payload.get("event_id")?.as_str()?,
    ))
}

/// The machine of an MCP call record, whose payload names `call`.
fn call_machine(event: &Event) -> Option<&str> {
    if event.source != "mcp" || event.event_type != EventType::MemoryOp {
        return None;
    }
    event.payload.get("call")?.as_str()?;
    event.payload.get("machine")?.as_str()
}

/// The lane an event was captured with: a lane the server accepted is a member of the
/// provenance block's `facts`, and a value it dropped is not there.
fn captured_lane(event: &Event) -> Option<Lane> {
    let text = event
        .payload
        .get(redact::PROVENANCE_KEY)?
        .get("facts")?
        .get("lane")?
        .as_str()?;
    Lane::new(text.to_owned())
}

/// An event's place among the tool captures of one machine (ADR-0020 section 5).
fn order_key(event: &Event) -> OrderKey {
    OrderKey {
        time: event.timestamp,
        seq: event
            .payload
            .get("seq")
            .and_then(Value::as_u64)
            .and_then(|s| u32::try_from(s).ok())
            .unwrap_or_default(),
        event_id: event
            .payload
            .get("event_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// One `relane` record of the machine being read, decoded.
struct Correction {
    record: i64,
    rows: BTreeSet<i64>,
    /// The lane the record sets; `None` clears it.
    lane: Option<Lane>,
    /// `(call row, tool row)` links the record carries as evidence only.
    legacy: Vec<(i64, i64)>,
}

fn malformed(record: i64, why: &str) -> MemoryError {
    MemoryError::Internal(format!(
        "maintenance record {record} is not a valid relane record: {why}"
    ))
}

fn row_id(value: &Value) -> Option<i64> {
    value.as_i64().filter(|id| *id > 0)
}

/// Decode `event` when it is a correction of `machine`: `Ok(None)` for any other record, and an
/// error for a record of this operation that this reader cannot apply, which would otherwise be
/// silently skipped.
fn decode(event: &Event, machine: &str) -> Result<Option<Correction>> {
    let payload = &event.payload;
    if payload.get("op").and_then(Value::as_str) != Some(OP) {
        return Ok(None);
    }
    let id = event.id;
    match payload.get("machine") {
        Some(Value::String(other)) if other != machine => return Ok(None),
        Some(Value::String(_)) => {}
        _ => return Err(malformed(id, "no machine")),
    }
    match payload.get("version").and_then(Value::as_u64) {
        Some(VERSION) => {}
        Some(other) => {
            return Err(malformed(id, &format!("version {other} is not supported")));
        }
        None => return Err(malformed(id, "no version")),
    }
    let rows = payload
        .get("event_rows")
        .and_then(Value::as_array)
        .and_then(|rows| rows.iter().map(row_id).collect::<Option<BTreeSet<_>>>())
        .ok_or_else(|| malformed(id, "event_rows is not a list of row IDs"))?;
    let lane = match payload.get("lane") {
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(
            Lane::new(text.clone()).ok_or_else(|| malformed(id, "the lane is not a valid lane"))?,
        ),
        _ => return Err(malformed(id, "lane is neither a lane nor null")),
    };
    let legacy = payload
        .get("legacy_call_links")
        .and_then(Value::as_array)
        .and_then(|pairs| {
            pairs
                .iter()
                .map(|pair| match pair.as_array()?.as_slice() {
                    [call, tool] => Some((row_id(call)?, row_id(tool)?)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| malformed(id, "legacy_call_links is not a list of row ID pairs"))?;
    Ok(Some(Correction {
        record: id,
        rows,
        lane,
        legacy,
    }))
}

/// The correction records of one machine, in log order.
struct Corrections(Vec<Correction>);

impl Corrections {
    /// The lane of the capture `event` after every record that names it, in log order. A record
    /// applies only to a row stored before it, so one naming a row ID that did not exist yet
    /// (never one this writer made) is inert.
    fn fold(&self, event: &Event) -> Option<Lane> {
        let mut lane = captured_lane(event);
        for c in &self.0 {
            if c.record > event.id && c.rows.contains(&event.id) {
                lane.clone_from(&c.lane);
            }
        }
        lane
    }
}

impl MemoryEngine {
    /// The lane of the event `event_row_id` as it stands now: the lane it was captured with,
    /// corrected by every `relane` maintenance record of its machine that names it, in log order
    /// (ADR-0021 section 12). The captured event is never changed.
    ///
    /// For a capture the answer is the fold over its own records. For a tool call recorded by
    /// the MCP server it is the lane of the request when the request carried one, otherwise the
    /// effective lane of the first tool capture linked to the call by order key, a cleared lane
    /// included; a call no capture links has none. Any other row has the lane it was captured
    /// with, if any.
    ///
    /// # Errors
    ///
    /// `NotFound` when no event has that row ID; `Internal` when a `relane` record of the
    /// event's machine is malformed or of a version this build does not read, so the answer is
    /// never guessed from the records that do decode; `Storage` on a read failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::{EventType, NewEvent};
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// let event = NewEvent {
    ///     timestamp: memory_engine::types::Timestamp::now(),
    ///     event_type: EventType::MemoryOp,
    ///     payload: serde_json::json!({}),
    ///     source: "doc".into(),
    ///     session_id: None,
    ///     scope_id: 1,
    ///     origin_node_id: "doc".into(),
    ///     sequence_id: 0,
    ///     created_at: None,
    /// };
    /// let row = engine.ingest(&event).await?;
    /// // Captured with no lane, never corrected: no lane.
    /// assert_eq!(engine.effective_lane(row).await?, None);
    /// assert!(engine.effective_lane(row + 1).await.is_err());
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn effective_lane(&self, event_row_id: i64) -> Result<Option<Lane>> {
        self.ensure_open()?;
        let event = self.storage.get_upcasted_event(event_row_id).await?;
        if let Some((machine, _)) = capture_key(&event) {
            let corrections = self.corrections(machine).await?;
            return Ok(corrections.fold(&event));
        }
        let Some(machine) = call_machine(&event) else {
            return Ok(captured_lane(&event));
        };
        if let Some(lane) = captured_lane(&event) {
            return Ok(Some(lane));
        }
        let corrections = self.corrections(machine).await?;
        let tool = self
            .first_linked_tool(&event, machine, &corrections)
            .await?;
        Ok(tool.and_then(|tool| corrections.fold(&tool)))
    }

    /// The `relane` records of `machine`, in log order.
    async fn corrections(&self, machine: &str) -> Result<Corrections> {
        let mut found = Vec::new();
        let mut filter = EventFilter {
            event_type: Some(EventType::SystemEvent),
            source: Some("maintenance".to_owned()),
            limit: Some(PAGE),
            order_by_id: true,
            ..EventFilter::default()
        };
        loop {
            let page = self.storage.list_upcasted_events(&filter).await?;
            for event in &page {
                found.extend(decode(event, machine)?);
            }
            match page.last() {
                Some(last) if page.len() == PAGE => filter.id_min = Some(last.id + 1),
                _ => break,
            }
        }
        Ok(Corrections(found))
    }

    /// The tool capture of `machine` that `call` follows first by order key: among the captures
    /// that store their link, the links the correction records copied from receipts, and the
    /// receipts themselves. Every link is verified: a tool capture of the same machine stored
    /// after the call record. A row that fails is an orphan and is ignored.
    async fn first_linked_tool(
        &self,
        call: &Event,
        machine: &str,
        corrections: &Corrections,
    ) -> Result<Option<Event>> {
        let mut tools = BTreeSet::new();
        let mut filter = EventFilter {
            event_type: Some(EventType::ToolCall),
            limit: Some(PAGE),
            id_min: Some(call.id + 1),
            order_by_id: true,
            ..EventFilter::default()
        };
        loop {
            let page = self.storage.list_upcasted_events(&filter).await?;
            for tool in &page {
                if tool.payload.get(LINKED_CALL_EVENT).and_then(Value::as_i64) == Some(call.id)
                    && capture_key(tool).is_some_and(|(m, _)| m == machine)
                {
                    tools.insert(tool.id);
                }
            }
            match page.last() {
                Some(last) if page.len() == PAGE => filter.id_min = Some(last.id + 1),
                _ => break,
            }
        }
        let recorded = corrections
            .0
            .iter()
            .flat_map(|c| &c.legacy)
            .filter(|(linked, _)| *linked == call.id)
            .map(|(_, tool)| *tool);
        let receipted = self
            .storage
            .legacy_call_links(machine, &[call.id])
            .await?
            .into_iter()
            .map(|(_, tool)| tool);
        let mut first: Option<(OrderKey, Event)> = None;
        for id in tools.into_iter().chain(recorded).chain(receipted) {
            let tool = match self.storage.get_upcasted_event(id).await {
                Ok(tool) => tool,
                Err(MemoryError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            let verified = id > call.id
                && tool.event_type == EventType::ToolCall
                && capture_key(&tool).is_some_and(|(m, _)| m == machine);
            let key = order_key(&tool);
            if verified && first.as_ref().is_none_or(|(f, _)| key < *f) {
                first = Some((key, tool));
            }
        }
        Ok(first.map(|(_, tool)| tool))
    }

    /// Correct the lane of the captures `event_ids` of `machine` to `lane` (`None` clears it) by
    /// appending one maintenance record that names them, the `reason` and the `actor` (ADR-0021
    /// section 12). Nothing is written when every capture already has that lane. The captured
    /// events are never changed.
    ///
    /// The batch is all or none: every ID must be the delivery ID of exactly one surviving
    /// capture of `machine`, or nothing is written. The caller holds the store lock, so no
    /// other writer interleaves between the check and the append. The lane keeps its bytes
    /// under the capture rule of a lane (the machine-token rule alone); the reason is fully
    /// redacted and an actor redaction would change is refused. An error names the position of
    /// the argument at fault, never its value.
    ///
    /// # Errors
    ///
    /// `Conflict(PolicyParameter)` for a machine that is not a lowercase DNS label, an
    /// identifier or lane holding a machine token, an invalid lane, a blank reason or actor, an
    /// actor holding a secret, or an ID naming several captures; `NotFound` when an ID names no
    /// surviving capture of `machine`; `ReadOnly` on a read-only engine; `Internal` for a
    /// malformed `relane` record of `machine`; `Storage` on a failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// // No capture `e1` exists on this machine: nothing is written.
    /// let err = engine
    ///     .relane("laptop", &["e1".to_owned()], Some("me-1215"), "wrong lane", "operator")
    ///     .await;
    /// assert!(matches!(err, Err(memory_engine::MemoryError::NotFound(_))));
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn relane(
        &self,
        machine: &str,
        event_ids: &[String],
        lane: Option<&str>,
        reason: &str,
        actor: &str,
    ) -> Result<Relaned> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let (lane, reason, found) =
            checked(machine, event_ids, lane, reason, actor, &self.literals(&[]))?;
        let targets = self.capture_rows(machine, event_ids).await?;
        let corrections = self.corrections(machine).await?;
        if targets.iter().all(|t| corrections.fold(t) == lane) {
            return Ok(Relaned::Unchanged {
                events: targets.len(),
            });
        }
        let rows: Vec<i64> = targets.iter().map(|t| t.id).collect();
        let legacy: Vec<[i64; 2]> = self
            .storage
            .legacy_call_links(machine, &rows)
            .await?
            .into_iter()
            .map(<[i64; 2]>::from)
            .collect();
        let payload = json!({
            "op": OP,
            "version": VERSION,
            "machine": machine,
            "event_rows": rows,
            "lane": lane.as_ref().map(Lane::as_str),
            "reason": reason,
            "actor": actor,
            "legacy_call_links": legacy,
        });
        check_json_size(&payload, "event payload")?;
        let record = me_ingest::ingest(
            self.mem_ctx(),
            &NewEvent {
                timestamp: Timestamp::now(),
                event_type: EventType::SystemEvent,
                payload,
                source: "maintenance".to_owned(),
                session_id: None,
                scope_id: 1,
                origin_node_id: "local".to_owned(),
                sequence_id: 0,
                created_at: None,
            },
        )
        .await?;
        self.tally(found, 0).await;
        Ok(Relaned::Appended {
            record,
            events: targets.len(),
        })
    }

    /// The one surviving capture of `machine` for each of `event_ids`, by row ID, in one scan of
    /// the log: all of them, or an error that writes nothing.
    async fn capture_rows(&self, machine: &str, event_ids: &[String]) -> Result<Vec<Event>> {
        let mut positions: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, id) in event_ids.iter().enumerate() {
            positions.entry(id).or_insert(i + 1);
        }
        let mut found: BTreeMap<&str, Vec<Event>> = BTreeMap::new();
        let mut filter = EventFilter {
            limit: Some(PAGE),
            order_by_id: true,
            ..EventFilter::default()
        };
        loop {
            let page = self.storage.list_upcasted_events(&filter).await?;
            for event in &page {
                if let Some((m, id)) = capture_key(event)
                    && m == machine
                    && let Some((id, _)) = positions.get_key_value(id)
                {
                    found.entry(id).or_default().push(event.clone());
                }
            }
            match page.last() {
                Some(last) if page.len() == PAGE => filter.id_min = Some(last.id + 1),
                _ => break,
            }
        }
        let mut missing: Vec<usize> = positions
            .iter()
            .filter(|(id, _)| !found.contains_key(*id))
            .map(|(_, at)| *at)
            .collect();
        missing.sort_unstable();
        if !missing.is_empty() {
            return Err(MemoryError::NotFound(format!(
                "no surviving capture of this machine for the event ID at position {}",
                missing
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        if let Some((id, _)) = found.iter().find(|(_, events)| events.len() > 1) {
            return Err(refused(format!(
                "the event ID at position {} names more than one capture",
                positions[id]
            )));
        }
        let mut targets: Vec<Event> = found.into_values().flatten().collect();
        targets.sort_by_key(|t| t.id);
        Ok(targets)
    }
}

const fn refused(why: String) -> MemoryError {
    MemoryError::Conflict(ConflictError::PolicyParameter(why))
}

/// The arguments of [`MemoryEngine::relane`] as the record stores them: the lane decoded, the
/// reason redacted (with how many secrets it lost), and every identity value free of a machine
/// token. Nothing here echoes a value.
fn checked(
    machine: &str,
    event_ids: &[String],
    lane: Option<&str>,
    reason: &str,
    actor: &str,
    denylist: &[String],
) -> Result<(Option<Lane>, String, u64)> {
    if !is_dns_label(machine.as_bytes()) || holds_a_token(machine) {
        return Err(refused("the machine is not a lowercase DNS label".into()));
    }
    if event_ids.is_empty() {
        return Err(refused("no event ID was given".into()));
    }
    if let Some(at) = event_ids.iter().position(|id| holds_a_token(id)) {
        return Err(refused(format!(
            "the event ID at position {} holds a machine token",
            at + 1
        )));
    }
    let lane = match lane {
        None => None,
        Some(text) => {
            if holds_a_token(text) {
                return Err(refused("the lane holds a machine token".into()));
            }
            Some(Lane::new(text.to_owned()).ok_or_else(|| {
                refused("the lane is empty, over 256 bytes or holds a control character".into())
            })?)
        }
    };
    if reason.trim().is_empty() || actor.trim().is_empty() {
        return Err(refused("the reason and the actor must not be blank".into()));
    }
    if redact::scrub(actor)? != actor {
        return Err(refused(
            "the actor holds a secret: redaction would change it".into(),
        ));
    }
    let (reason, found) = redact::scrub_with(reason, denylist)?;
    Ok((lane, reason, found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Duration;
    use crate::types::lifecycle::{Actor, Content, Delivery, NeutralRecord, Recorded, ToolOutcome};

    fn t0() -> Timestamp {
        Timestamp::from_ymd_hms(2026, 12, 1, 9, 0, 0).unwrap()
    }

    fn engine() -> MemoryEngine {
        MemoryEngine::builder(4).build().unwrap()
    }

    fn delivery(machine: &str, id: &str, secs: i64, lane: Option<&str>) -> Delivery {
        let facts = lane.map_or_else(|| json!({}), |l| json!({ "lane": l }));
        Delivery {
            machine: machine.into(),
            event_id: id.into(),
            time: t0() + Duration::seconds(secs),
            seq: 1,
            harness: "claude-code".into(),
            client_version: "1".into(),
            body_sha256: *blake3::hash(format!("{machine}/{id}").as_bytes()).as_bytes(),
            body_size: 10,
            received_at: t0(),
            home: "user:u/project:p".into(),
            provenance: json!({ "facts": facts, "dropped": {}, "key": null, "rules": 1 }),
        }
    }

    async fn prompt(e: &MemoryEngine, machine: &str, id: &str, lane: Option<&str>) -> i64 {
        let record = NeutralRecord {
            session_id: "s".into(),
            actor: Actor::Main,
            cwd: None,
            harness_version: None,
            content: Content::Prompt {
                text: Some("hi".into()),
            },
        };
        let delivery = delivery(machine, id, 0, lane);
        let recorded = e
            .record_lifecycle_event(&delivery, Ok(record), &[])
            .await
            .unwrap();
        assert!(matches!(recorded, Recorded::Stored { .. }), "{recorded:?}");
        row_of(e, machine, id).await
    }

    /// A tool capture, `secs` after `t0`, that names `call`.
    async fn tool(
        e: &MemoryEngine,
        machine: &str,
        id: &str,
        secs: i64,
        lane: Option<&str>,
        call: &str,
    ) -> i64 {
        let record = NeutralRecord {
            session_id: "s".into(),
            actor: Actor::Main,
            cwd: None,
            harness_version: None,
            content: Content::ToolUse {
                tool: "Read".into(),
                input: json!({}),
                result: None,
                outcome: ToolOutcome::Success,
                paths: vec![],
                call: Some(call.into()),
                dedup_window_secs: None,
            },
        };
        let delivery = delivery(machine, id, secs, lane);
        e.record_lifecycle_event(&delivery, Ok(record), &[])
            .await
            .unwrap();
        row_of(e, machine, id).await
    }

    async fn all(e: &MemoryEngine) -> Vec<Event> {
        e.storage
            .list_upcasted_events(&EventFilter {
                order_by_id: true,
                ..EventFilter::default()
            })
            .await
            .unwrap()
    }

    async fn row_of(e: &MemoryEngine, machine: &str, id: &str) -> i64 {
        all(e)
            .await
            .iter()
            .find(|ev| capture_key(ev) == Some((machine, id)))
            .unwrap()
            .id
    }

    async fn call_record(e: &MemoryEngine, machine: &str, call: &str, lane: Option<&str>) -> i64 {
        let facts = lane.map_or_else(|| json!({}), |l| json!({ "lane": l }));
        e.ingest(&NewEvent {
            timestamp: t0(),
            event_type: EventType::MemoryOp,
            payload: json!({
                "call": call, "tool": "remember", "machine": machine,
                "project": { "facts": facts, "dropped": {}, "key": null, "rules": 1 },
            }),
            source: "mcp".into(),
            session_id: None,
            scope_id: 1,
            origin_node_id: "mcp".into(),
            sequence_id: 0,
            created_at: None,
        })
        .await
        .unwrap()
    }

    /// Append a maintenance record with the payload as given, `secs` after `t0`.
    async fn append(e: &MemoryEngine, secs: i64, payload: Value) -> i64 {
        e.ingest(&NewEvent {
            timestamp: t0() + Duration::seconds(secs),
            event_type: EventType::SystemEvent,
            payload,
            source: "maintenance".into(),
            session_id: None,
            scope_id: 1,
            origin_node_id: "local".into(),
            sequence_id: 0,
            created_at: None,
        })
        .await
        .unwrap()
    }

    fn relane_record(machine: &str, rows: &[i64], lane: Option<&str>) -> Value {
        json!({
            "op": "relane", "version": 1, "machine": machine, "event_rows": rows,
            "lane": lane, "reason": "r", "actor": "a", "legacy_call_links": [],
        })
    }

    #[allow(clippy::unnecessary_wraps)] // the answer of `effective_lane` to compare with
    fn slug(text: &str) -> Option<Lane> {
        Some(Lane::Slug(text.to_owned()))
    }

    #[tokio::test]
    async fn a_capture_keeps_its_lane_until_a_record_names_it() {
        let e = engine();
        let (a, bare, label) = (
            prompt(&e, "laptop", "a", Some("alpha")).await,
            prompt(&e, "laptop", "b", None).await,
            prompt(&e, "laptop", "c", Some("~ stage 2")).await,
        );
        assert_eq!(e.effective_lane(a).await.unwrap(), slug("alpha"));
        assert_eq!(e.effective_lane(bare).await.unwrap(), None);
        assert_eq!(
            e.effective_lane(label).await.unwrap(),
            Some(Lane::Provisional("~ stage 2".into())),
            "a provisional label is provenance, kept"
        );
        assert!(matches!(
            e.effective_lane(label + 100).await,
            Err(MemoryError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn records_fold_in_log_order_and_a_clear_needs_an_explicit_null() {
        let e = engine();
        let a = prompt(&e, "laptop", "a", Some("alpha")).await;
        let b = prompt(&e, "laptop", "b", None).await;
        // The later record has the earlier timestamp: the log's order decides, not the clock.
        append(&e, 50, relane_record("laptop", &[a, b], Some("beta"))).await;
        append(&e, 10, relane_record("laptop", &[a], Some("gamma"))).await;
        assert_eq!(e.effective_lane(a).await.unwrap(), slug("gamma"));
        assert_eq!(e.effective_lane(b).await.unwrap(), slug("beta"));

        append(&e, 0, relane_record("laptop", &[a], None)).await;
        assert_eq!(
            e.effective_lane(a).await.unwrap(),
            None,
            "a clear wins over the capture"
        );
        assert_eq!(e.effective_lane(b).await.unwrap(), slug("beta"));

        let mut absent = relane_record("laptop", &[a], None);
        absent.as_object_mut().unwrap().remove("lane");
        append(&e, 0, absent).await;
        assert!(
            matches!(e.effective_lane(a).await, Err(MemoryError::Internal(_))),
            "an absent lane is malformed, not a clear"
        );
    }

    #[tokio::test]
    async fn a_record_applies_to_its_machine_its_rows_and_what_it_follows() {
        let e = engine();
        let laptop = prompt(&e, "laptop", "a", Some("alpha")).await;
        let desktop = prompt(&e, "desktop", "a", Some("alpha")).await;
        // Another machine's record naming this row, an unrelated kind and an unrelated op.
        append(&e, 0, relane_record("desktop", &[laptop], Some("x"))).await;
        append(
            &e,
            0,
            json!({ "op": "unforget", "machine": "laptop", "event_rows": [laptop] }),
        )
        .await;
        append(&e, 0, json!({ "op": "erase", "machine": "laptop" })).await;
        // A record naming a row stored after it.
        let next = i64::try_from(all(&e).await.len()).unwrap() + 1;
        append(&e, 0, relane_record("laptop", &[next + 1], Some("early"))).await;
        let late = prompt(&e, "laptop", "late", Some("alpha")).await;
        assert_eq!(late, next + 1);

        assert_eq!(e.effective_lane(laptop).await.unwrap(), slug("alpha"));
        assert_eq!(e.effective_lane(desktop).await.unwrap(), slug("alpha"));
        assert_eq!(e.effective_lane(late).await.unwrap(), slug("alpha"));
        // Applying it to the other machine's row does apply there.
        append(&e, 0, relane_record("desktop", &[desktop], Some("beta"))).await;
        assert_eq!(e.effective_lane(desktop).await.unwrap(), slug("beta"));
        assert_eq!(e.effective_lane(laptop).await.unwrap(), slug("alpha"));
    }

    #[tokio::test]
    async fn a_record_this_reader_cannot_apply_fails_for_its_machine_only() {
        let e = engine();
        let a = prompt(&e, "laptop", "a", Some("alpha")).await;
        let d = prompt(&e, "desktop", "a", Some("alpha")).await;
        for bad in [
            json!({ "op": "relane", "version": 2, "machine": "laptop", "event_rows": [a] }),
            json!({ "op": "relane", "version": 1, "machine": "laptop", "event_rows": "x",
                    "lane": null, "legacy_call_links": [] }),
            json!({ "op": "relane", "version": 1, "machine": "laptop", "event_rows": [a],
                    "lane": "", "legacy_call_links": [] }),
            json!({ "op": "relane", "version": 1, "machine": "laptop", "event_rows": [0],
                    "lane": null, "legacy_call_links": [] }),
            json!({ "op": "relane", "version": 1, "machine": "laptop", "event_rows": [a],
                    "lane": null, "legacy_call_links": [[1]] }),
            json!({ "op": "relane", "version": 1, "event_rows": [a], "lane": null,
                    "legacy_call_links": [] }),
        ] {
            let e2 = engine();
            let a2 = prompt(&e2, "laptop", "a", Some("alpha")).await;
            let d2 = prompt(&e2, "desktop", "a", Some("alpha")).await;
            append(&e2, 0, bad.clone()).await;
            assert!(
                matches!(e2.effective_lane(a2).await, Err(MemoryError::Internal(_))),
                "{bad}"
            );
            if bad.get("machine").is_some() {
                assert_eq!(e2.effective_lane(d2).await.unwrap(), slug("alpha"), "{bad}");
            }
        }
        assert_eq!(e.effective_lane(a).await.unwrap(), slug("alpha"));
        assert_eq!(e.effective_lane(d).await.unwrap(), slug("alpha"));
    }

    #[tokio::test]
    async fn a_call_takes_its_requests_lane_else_the_first_linked_tools() {
        let e = engine();
        let own = call_record(&e, "laptop", "aaaaaaaaaaaaaaaa", Some("own")).await;
        let bare = call_record(&e, "laptop", "bbbbbbbbbbbbbbbb", None).await;
        let lonely = call_record(&e, "laptop", "cccccccccccccccc", None).await;
        let _later = tool(&e, "laptop", "t-late", 30, Some("late"), "bbbbbbbbbbbbbbbb").await;
        let first = tool(
            &e,
            "laptop",
            "t-first",
            10,
            Some("first"),
            "bbbbbbbbbbbbbbbb",
        )
        .await;
        tool(&e, "laptop", "t-own", 5, Some("tool"), "aaaaaaaaaaaaaaaa").await;
        // Another machine's call line links nothing.
        tool(
            &e,
            "desktop",
            "t-other",
            1,
            Some("other"),
            "cccccccccccccccc",
        )
        .await;

        assert_eq!(e.effective_lane(own).await.unwrap(), slug("own"));
        assert_eq!(e.effective_lane(bare).await.unwrap(), slug("first"));
        assert_eq!(e.effective_lane(lonely).await.unwrap(), None);

        // Correcting the chosen tool corrects the call, a clear included: the call does not
        // fall through to the next tool.
        append(&e, 0, relane_record("laptop", &[first], Some("fixed"))).await;
        assert_eq!(e.effective_lane(bare).await.unwrap(), slug("fixed"));
        append(&e, 0, relane_record("laptop", &[first], None)).await;
        assert_eq!(e.effective_lane(bare).await.unwrap(), None);
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[tokio::test]
    async fn relane_appends_one_record_and_repeats_change_nothing() {
        let e = engine();
        let a = prompt(&e, "laptop", "a", Some("alpha")).await;
        let b = prompt(&e, "laptop", "b", None).await;
        let other = prompt(&e, "desktop", "a", Some("alpha")).await;
        let before = all(&e).await.len();

        let done = e
            .relane(
                "laptop",
                &ids(&["b", "a", "a"]),
                Some("beta"),
                "wrong lane",
                "operator",
            )
            .await
            .unwrap();
        let Relaned::Appended { record, events: 2 } = done else {
            panic!("{done:?}");
        };
        assert_eq!(all(&e).await.len(), before + 1);
        let stored = e.storage.get_upcasted_event(record).await.unwrap();
        assert_eq!(
            (stored.source.as_str(), stored.event_type),
            ("maintenance", EventType::SystemEvent)
        );
        assert_eq!(
            stored.payload,
            json!({
                "op": "relane", "version": 1, "machine": "laptop", "event_rows": [a, b],
                "lane": "beta", "reason": "wrong lane", "actor": "operator",
                "legacy_call_links": [],
            })
        );
        assert_eq!(e.effective_lane(a).await.unwrap(), slug("beta"));
        assert_eq!(e.effective_lane(b).await.unwrap(), slug("beta"));
        assert_eq!(e.effective_lane(other).await.unwrap(), slug("alpha"));

        // The lane is already there: a new reason or actor does not append.
        let again = e
            .relane(
                "laptop",
                &ids(&["a"]),
                Some("beta"),
                "other words",
                "someone else",
            )
            .await
            .unwrap();
        assert_eq!(again, Relaned::Unchanged { events: 1 });
        assert_eq!(all(&e).await.len(), before + 1);

        // Clearing, then clearing again.
        let cleared = e
            .relane("laptop", &ids(&["a"]), None, "no lane then", "operator")
            .await
            .unwrap();
        assert!(matches!(cleared, Relaned::Appended { events: 1, .. }));
        assert_eq!(e.effective_lane(a).await.unwrap(), None);
        let again = e
            .relane("laptop", &ids(&["a"]), None, "r", "operator")
            .await
            .unwrap();
        assert_eq!(again, Relaned::Unchanged { events: 1 });
        // A reapplication after another correction changes it back.
        let back = e
            .relane("laptop", &ids(&["a"]), Some("beta"), "again", "operator")
            .await
            .unwrap();
        assert!(matches!(back, Relaned::Appended { .. }));
    }

    #[tokio::test]
    async fn relane_refuses_a_batch_with_any_target_missing_and_writes_nothing() {
        let e = engine();
        prompt(&e, "laptop", "a", Some("alpha")).await;
        prompt(&e, "desktop", "b", Some("alpha")).await;
        let before = all(&e).await.len();
        let err = e
            .relane(
                "laptop",
                &ids(&["zzz-secret-id", "a", "b"]),
                Some("beta"),
                "r",
                "op",
            )
            .await
            .unwrap_err();
        let MemoryError::NotFound(why) = &err else {
            panic!("{err:?}");
        };
        assert!(why.contains("position 1, 3"), "{why}");
        assert!(!why.contains("zzz-secret-id"), "{why}");
        assert_eq!(all(&e).await.len(), before);
    }

    #[tokio::test]
    async fn relane_checks_its_arguments_and_echoes_none_of_them() {
        type Case<'a> = (&'a str, Vec<String>, Option<&'a str>, &'a str, &'a str);
        let e = engine();
        prompt(&e, "laptop", "a", Some("alpha")).await;
        let token = format!("me_{}", "Zq7Xw3Rt9Lp2Vb6Nm4Kc8Hd1Fs5Gj0Ay");
        let secret = format!(
            "api_key={}{}",
            "a3f1b2c4d5e6f7a8".repeat(2),
            "qWeRtYuIoPaSdFgHjKl9876"
        );
        let a = ids(&["a"]);
        let cases: Vec<Case<'_>> = vec![
            ("Laptop", a.clone(), Some("x"), "r", "op"),
            (&token, a.clone(), Some("x"), "r", "op"),
            ("laptop", vec![], Some("x"), "r", "op"),
            ("laptop", ids(&[&token]), Some("x"), "r", "op"),
            ("laptop", a.clone(), Some(&token), "r", "op"),
            ("laptop", a.clone(), Some(""), "r", "op"),
            ("laptop", a.clone(), Some("bad\u{7}lane"), "r", "op"),
            ("laptop", a.clone(), Some("x"), "  ", "op"),
            ("laptop", a.clone(), Some("x"), "r", ""),
            ("laptop", a.clone(), Some("x"), "r", &secret),
        ];
        let before = all(&e).await.len();
        for (machine, event_ids, lane, reason, actor) in cases {
            let err = e
                .relane(machine, &event_ids, lane, reason, actor)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    MemoryError::Conflict(ConflictError::PolicyParameter(_))
                ),
                "{err:?}"
            );
            let said = err.to_string();
            for raw in [&token, &secret] {
                assert!(!said.contains(raw.as_str()), "{said}");
            }
        }
        assert_eq!(all(&e).await.len(), before);
    }

    #[tokio::test]
    async fn relane_redacts_the_reason_and_keeps_the_lane_bytes() {
        let e = engine();
        let a = prompt(&e, "laptop", "a", None).await;
        let long = "a".repeat(200);
        let secret = format!(
            "api_key={}{}",
            "a3f1b2c4d5e6f7a8".repeat(2),
            "qWeRtYuIoPaSdFgHjKl9876"
        );
        let Relaned::Appended { record, .. } = e
            .relane(
                "laptop",
                &ids(&["a"]),
                Some(&long),
                &format!("why {secret}"),
                "op",
            )
            .await
            .unwrap()
        else {
            panic!("expected an append");
        };
        let stored = e.storage.get_upcasted_event(record).await.unwrap();
        assert_eq!(
            stored.payload["lane"],
            long.as_str(),
            "a long slug is kept whole"
        );
        let reason = stored.payload["reason"].as_str().unwrap();
        assert!(
            reason.starts_with("why ") && reason.contains("[REDACTED"),
            "{reason}"
        );
        assert!(!reason.contains("a3f1b2c4"), "{reason}");
        assert_eq!(e.effective_lane(a).await.unwrap(), slug(&long));
    }
}
