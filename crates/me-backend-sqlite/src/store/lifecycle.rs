//! The lifecycle route's tables (#1025, ADR-0020 §3, §5): one delivery's receipt, event and
//! effects in one transaction, the session segments it steps, and the idle sweep.
//!
//! An upload's deliveries share one transaction, committed or rolled back whole (#1026).
//!
//! Every time written is the delivery's `received_at` or the sweep's `now`, as RFC 3339 with
//! microseconds and `Z`, so its text sorts like the instant it names. Every statement's error
//! goes through [`classify`], so a store that cannot take the write now is `Unavailable`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use me_types::types::{Duration as TimeDelta, Timestamp};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;

use super::activities::ActivityStore;
use super::events::{EventStore, event_type_to_str};
use super::scopes::ScopeStore;
use super::upcaster::UpcasterRegistry;
use super::{
    classify, embed_queue, memory_folder, parse_optional_timestamp, parse_timestamp, tombstones,
};
use me_types::error::{MemoryError, Result, StorageError};
use me_types::types::inspect::{LifecycleReceiptSnapshot, LifecycleSegmentSnapshot};
use me_types::types::lifecycle::{
    Applied, Batch, BatchMode, CaptureWrite, DeliveryWrite, EndedBy, Injection, InjectionStanding,
    Keyed, Kind, LINKED_CALL_EVENT, MemoryWrite, OrderKey, SegmentState, Step, preview_digest,
    step,
};
use me_types::types::nightly::{NoSummary, SegmentWork};
use me_types::types::{EventType, machine_bucket};

/// The idempotency key of one delivery, with the digest of its body and the time it arrived.
pub(crate) struct ReceiptKey<'a> {
    pub machine: &'a str,
    pub event_id: &'a str,
    pub body_sha256: &'a [u8; 32],
    pub received_at: Timestamp,
}

fn text(time: Timestamp) -> String {
    time.to_utc_micros()
}

/// Record the delivery `key` and what `write` carries, in one transaction that takes the write
/// lock first (`BEGIN IMMEDIATE`): `Ok` means committed whole, `Err` means nothing changed.
///
/// # Errors
///
/// `Storage(Unavailable)` when the store is busy, locked, full, failing I/O or cannot be
/// opened; `Storage(Backend)` for any other SQL failure; the scope, event and fact stores'
/// own errors.
pub(crate) fn record_delivery(
    conn: &rusqlite::Connection,
    registry: &UpcasterRegistry,
    embed_dim: usize,
    key: &ReceiptKey<'_>,
    write: &DeliveryWrite,
) -> Result<Applied> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(classify)?;
    let applied = apply_one(&tx, registry, embed_dim, key, write, None, named_home)?;
    tx.commit().map_err(classify)?;
    Ok(applied)
}

/// Record an upload's `items` in one transaction that takes the write lock first, and commit it
/// only for a [`BatchMode::Write`] whose preview is the batch's and that met no collision.
///
/// Before any item, it reads once per session of the captures its first live event and the
/// other imports holding it on `machine`; each capture then yields as [`yields`] says.
///
/// # Errors
///
/// As [`record_delivery`]; nothing is written on any error.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_deliveries(
    conn: &rusqlite::Connection,
    registry: &UpcasterRegistry,
    embed_dim: usize,
    machine: &str,
    received_at: Timestamp,
    items: &[Keyed],
    context: &[u8; 32],
    mode: BatchMode,
) -> Result<Batch> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(classify)?;
    let sessions: BTreeSet<(&str, &str)> = items
        .iter()
        .filter_map(|item| match &item.write {
            DeliveryWrite::Capture(capture) => {
                Some((capture.session_id.as_str(), capture.event.source.as_str()))
            }
            _ => None,
        })
        .collect();
    let mut live_since = BTreeMap::new();
    let mut held_by: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut held = BTreeMap::new();
    for (session, source) in sessions {
        if !live_since.contains_key(session)
            && let Some(start) = first_live_event(&tx, machine, session)?
        {
            live_since.insert(session.to_owned(), start);
        }
        let holders = held_by.entry(session.to_owned()).or_default();
        if live_since.contains_key(session) {
            holders.insert("lifecycle".to_owned());
        }
        let mut kinds = BTreeSet::new();
        for (other, actor, kind) in other_imports(&tx, machine, session, source)? {
            holders.insert(other);
            if let (Some(actor), Some(kind)) = (actor, kind) {
                kinds.insert((actor, kind));
            }
        }
        held.insert((session, source), kinds);
    }
    held_by.retain(|_, holders| !holders.is_empty());
    let mut applied = Vec::with_capacity(items.len());
    for item in items {
        let key = ReceiptKey {
            machine,
            event_id: &item.event_id,
            body_sha256: &item.body_sha256,
            received_at,
        };
        let answer = match &item.write {
            DeliveryWrite::Capture(capture) => yields(
                capture,
                live_since.get(&capture.session_id),
                held.get(&(capture.session_id.as_str(), capture.event.source.as_str())),
            ),
            _ => None,
        };
        applied.push(apply_one(
            &tx,
            registry,
            embed_dim,
            &key,
            &item.write,
            answer,
            home_or_root,
        )?);
    }
    let preview = preview_digest(context, items, &applied);
    let committed = match mode {
        BatchMode::DryRun => false,
        BatchMode::Write { preview: reviewed } => {
            reviewed == preview && !applied.contains(&Applied::Collision)
        }
    };
    if committed {
        tx.commit().map_err(classify)?;
    } else {
        tx.rollback().map_err(classify)?;
    }
    Ok(Batch {
        committed,
        preview,
        applied,
        live_since,
        held_by,
    })
}

/// How long before a session's first live event a copy's capture already yields to it: the
/// offset between a plugin's hook clock and live capture's for the same event (#1117).
const LIVE_SLACK: TimeDelta = TimeDelta::seconds(60);

/// What a batch's capture writes instead of itself, given its session's first live event and
/// the `(actor, kind)`s other imports hold of the session; `None` when it is written.
///
/// A capture at or after the first live event is [`Applied::LiveOverlap`] (#1026). A plugin
/// store's copy yields from [`LIVE_SLACK`] before it, and otherwise is [`Applied::Superseded`]
/// when another import holds its actor and kind in the session (#1117). A copy never yields
/// to its own store's rows, and nothing yields to a copy.
fn yields(
    capture: &CaptureWrite,
    live_since: Option<&OrderKey>,
    held: Option<&BTreeSet<(String, String)>>,
) -> Option<Applied> {
    if !capture.copy {
        return live_since
            .is_some_and(|live| capture.key >= *live)
            .then_some(Applied::LiveOverlap);
    }
    if live_since.is_some_and(|live| capture.key.time >= live.time - LIVE_SLACK) {
        return Some(Applied::LiveOverlap);
    }
    let actor = capture.event.payload.get("actor").and_then(Value::as_str)?;
    let pair = (actor.to_owned(), capture.kind.as_str().to_owned());
    held.is_some_and(|held| held.contains(&pair))
        .then_some(Applied::Superseded)
}

/// What a stored event says of its recording rather than of what happened: where and by which
/// client it was read, the `agentId`, which Claude Code gives a subagent's entry anew in each of the
/// two files that record it, and the call link this store adds at the insert (#1187).
const RECORDING: [&str; 6] = [
    "agent_id",
    "client_version",
    "cwd",
    "project",
    "seq",
    LINKED_CALL_EVENT,
];

/// Whether an imported subagent `capture` is the event its key already holds, read from another file:
/// the stored payloads are equal, both redacted and cut, but for [`RECORDING`]. A live capture keys on
/// its own request body, so it never asks.
fn is_the_held_copy(
    tx: &Transaction<'_>,
    key: &ReceiptKey<'_>,
    write: &DeliveryWrite,
) -> Result<bool> {
    let DeliveryWrite::Capture(capture) = write else {
        return Ok(false);
    };
    let new = &capture.event;
    if new.source == "lifecycle" || new.payload["actor"] != "subagent" {
        return Ok(false);
    }
    let held: Option<String> = tx
        .query_row(
            "SELECT e.payload FROM lifecycle_receipts r JOIN events e ON e.id = r.event_row
              WHERE r.machine = ?1 AND r.event_id = ?2 AND e.source = ?3",
            params![key.machine, key.event_id, new.source],
            |r| r.get(0),
        )
        .optional()
        .map_err(classify)?;
    let what_happened = |payload: &Value| {
        let mut members = payload.as_object().cloned().unwrap_or_default();
        for name in RECORDING {
            members.remove(name);
        }
        members
    };
    Ok(held
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|held| what_happened(&held) == what_happened(&new.payload)))
}

/// The scope node of the home a delivery names, created when it is new.
fn named_home(scopes: &ScopeStore<'_>, home: &str) -> Result<i64> {
    scopes.ensure_path(home)
}

/// [`named_home`], or the root for an import that names none (#1172): one into a store of its
/// owner's, never the server's, whose homes all have a path.
fn home_or_root(scopes: &ScopeStore<'_>, home: &str) -> Result<i64> {
    if home.is_empty() {
        return Ok(ROOT);
    }
    named_home(scopes, home)
}

/// The root scope's id.
const ROOT: i64 = 1;

/// Apply one delivery inside `tx`: the key is read first, and a held key answers
/// [`Applied::Duplicate`] (same digest, or a subagent's entry read from its other file) or
/// [`Applied::Collision`] (another) and writes nothing.
/// Then a capture `answer`ed by [`yields`] writes nothing and answers that.
fn apply_one(
    tx: &Transaction<'_>,
    registry: &UpcasterRegistry,
    embed_dim: usize,
    key: &ReceiptKey<'_>,
    write: &DeliveryWrite,
    answer: Option<Applied>,
    home: fn(&ScopeStore<'_>, &str) -> Result<i64>,
) -> Result<Applied> {
    let held: Option<Vec<u8>> = tx
        .query_row(
            "SELECT body_sha256 FROM lifecycle_receipts WHERE machine = ?1 AND event_id = ?2",
            params![key.machine, key.event_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(classify)?;
    if let Some(digest) = held {
        let duplicate = digest[..] == key.body_sha256[..] || is_the_held_copy(tx, key, write)?;
        return Ok(if duplicate {
            Applied::Duplicate
        } else {
            Applied::Collision
        });
    }
    match write {
        DeliveryWrite::Check => Ok(Applied::Absent),
        // The capture contract does not keep it (#1171): nothing is applied, no key is held, and
        // the one durable fact is the store-wide skip total, raised in this same transaction.
        DeliveryWrite::Skip(reason) => {
            count_skip(tx, reason)?;
            Ok(Applied::Skipped(reason))
        }
        DeliveryWrite::Quarantine(record) => {
            insert_receipt(tx, key, None, None, Some(&record.to_string()))?;
            Ok(Applied::Quarantined)
        }
        DeliveryWrite::Capture(capture) => {
            let leaf = || home(&ScopeStore::new(tx), &capture.home);
            answer.map_or_else(
                || capture_event(tx, registry, embed_dim, key, capture, leaf()?),
                Ok,
            )
        }
        DeliveryWrite::Memory(memory) => {
            let leaf = home(&ScopeStore::new(tx), &memory.home)?;
            memory_event(tx, registry, embed_dim, key, memory, leaf)
        }
    }
}

/// The live events of one session and machine; the payload reads are guarded by `json_valid`,
/// and `session_id` is the key of `idx_events_session`. It reads the whole session, as
/// [`OTHER_IMPORTS`] does: an upload runs each once for a session, never for an event.
const LIVE_EVENTS: &str = "SELECT timestamp,
            CASE WHEN json_valid(payload) THEN json_extract(payload, '$.seq') END,
            CASE WHEN json_valid(payload) THEN json_extract(payload, '$.event_id') END
       FROM events
      WHERE session_id = ?1 AND source = 'lifecycle'
        AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.machine') END = ?2";

/// The other imports' events of one session and machine: their sources, and the actor and
/// kind each holds, read only when they are text. `session_id` is the key of
/// `idx_events_session`.
const OTHER_IMPORTS: &str = "SELECT DISTINCT source,
            CASE WHEN json_valid(payload) AND json_type(payload, '$.actor') = 'text'
                 THEN json_extract(payload, '$.actor') END,
            CASE WHEN json_valid(payload) AND json_type(payload, '$.kind') = 'text'
                 THEN json_extract(payload, '$.kind') END
       FROM events
      WHERE session_id = ?1 AND source NOT IN (?3, 'lifecycle')
        AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.machine') END = ?2";

/// An event's `source`, and its actor and kind when it has them.
type Holder = (String, Option<String>, Option<String>);

/// The holders of `session` and `machine` that neither live capture nor `own_source` wrote,
/// once each: an event with no actor or kind names its source alone.
fn other_imports(
    tx: &Transaction<'_>,
    machine: &str,
    session: &str,
    own_source: &str,
) -> Result<Vec<Holder>> {
    let mut stmt = tx.prepare_cached(OTHER_IMPORTS).map_err(classify)?;
    let rows = stmt
        .query_map(params![session, machine, own_source], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(classify)?;
    Ok(rows.collect::<rusqlite::Result<_>>().map_err(classify)?)
}

/// The order key of the first event of `session` that `machine` delivered live, if any.
fn first_live_event(
    tx: &Transaction<'_>,
    machine: &str,
    session: &str,
) -> Result<Option<OrderKey>> {
    let mut stmt = tx.prepare_cached(LIVE_EVENTS).map_err(classify)?;
    let mut rows = stmt.query(params![session, machine]).map_err(classify)?;
    let mut first: Option<OrderKey> = None;
    while let Some(row) = rows.next().map_err(classify)? {
        let time: String = row.get(0).map_err(classify)?;
        let seq: Option<i64> = row.get(1).map_err(classify)?;
        let event_id: Option<String> = row.get(2).map_err(classify)?;
        let key = OrderKey {
            time: parse_timestamp(&time).map_err(classify)?,
            seq: seq.and_then(|s| u32::try_from(s).ok()).unwrap_or_default(),
            event_id: event_id.unwrap_or_default(),
        };
        if first.as_ref().is_none_or(|f| key < *f) {
            first = Some(key);
        }
    }
    Ok(first)
}

fn insert_receipt(
    tx: &Transaction<'_>,
    key: &ReceiptKey<'_>,
    event_row: Option<i64>,
    call_event: Option<i64>,
    quarantine: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO lifecycle_receipts
             (machine, event_id, body_sha256, received_at, event_row, call_event, quarantine)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            key.machine,
            key.event_id,
            &key.body_sha256[..],
            text(key.received_at),
            event_row,
            call_event,
            quarantine
        ],
    )
    .map_err(classify)?;
    Ok(())
}

fn capture_event(
    tx: &Transaction<'_>,
    registry: &UpcasterRegistry,
    embed_dim: usize,
    key: &ReceiptKey<'_>,
    capture: &CaptureWrite,
    leaf: i64,
) -> Result<Applied> {
    let call_event = match &capture.call {
        Some(call) => linked_call(tx, call, key.machine)?,
        None => None,
    };
    let mut event = capture.event.clone();
    event.scope_id = leaf;
    if let (Some(call_event), Some(payload)) = (call_event, event.payload.as_object_mut()) {
        payload.insert(LINKED_CALL_EVENT.to_owned(), call_event.into());
    }
    let event_row = EventStore::new(tx, registry).insert(&event)?;
    if let Some(prompt) = &capture.prompt {
        super::prompts::insert(
            tx,
            event_row,
            leaf,
            key.machine,
            &capture.session_id,
            capture.event.timestamp,
            prompt,
            key.received_at,
        )?;
        // As a memory stored before its vector does: a store whose only rows are prompts must
        // still open for the commands that need its dimension, an export among them. The
        // identity stays the memories' own.
        super::embedding_meta::record_dim_if_unknown(tx, embed_dim)?;
    }
    if let Some((activity, window)) = &capture.activity {
        let mut activity = activity.clone();
        activity.scope_id = leaf;
        ActivityStore::new(tx).insert_or_dedup(&activity, *window)?;
    }
    let fact_row = match &capture.fact {
        Some(fact) if !tombstones::blocks(tx, &fact.content)? => {
            let mut fact = fact.clone();
            fact.scope_id = leaf;
            fact.source_event_id = Some(event_row);
            Some(embed_queue::queue(tx, &fact, embed_dim, key.received_at)?)
        }
        _ => None,
    };
    let seen = Seen {
        kind: capture.kind,
        completed_stop: capture.kind == Kind::Stop
            && capture.main_turn
            && capture.event.payload.get("outcome").and_then(Value::as_str) == Some("completed"),
        main_turn: capture.main_turn,
        boundary: capture.boundary,
        final_message: capture.final_message,
        fact: fact_row,
    };
    step_segments(tx, key, &capture.session_id, &capture.key, &seen)?;
    insert_receipt(tx, key, Some(event_row), call_event, None)?;
    if capture.kind == Kind::SessionEnd
        && capture.event.source == "lifecycle"
        && capture.home == machine_bucket(key.machine)
    {
        memory_folder::count_end_without_project(tx, key.machine)?;
    }
    Ok(Applied::Stored {
        event: event_row,
        fact: fact_row,
        reinforced: false,
        chain: ScopeStore::new(tx).chain(leaf)?,
    })
}

/// An imported memory with its event and receipt: no segment step, no activity.
fn memory_event(
    tx: &Transaction<'_>,
    registry: &UpcasterRegistry,
    embed_dim: usize,
    key: &ReceiptKey<'_>,
    memory: &MemoryWrite,
    leaf: i64,
) -> Result<Applied> {
    let mut event = memory.event.clone();
    event.scope_id = leaf;
    let event_row = EventStore::new(tx, registry).insert(&event)?;
    let mut fact = memory.fact.clone();
    fact.scope_id = leaf;
    fact.source_event_id = Some(event_row);
    let (fact_row, reinforced) =
        embed_queue::queue_or_reinforce(tx, &fact, embed_dim, key.received_at)?;
    insert_receipt(tx, key, Some(event_row), None, None)?;
    Ok(Applied::Stored {
        event: event_row,
        fact: fact_row,
        reinforced,
        chain: ScopeStore::new(tx).chain(leaf)?,
    })
}

/// The call record of one machine by call ID. Both payload reads are guarded by `json_valid`,
/// and the first is the expression of `idx_events_mcp_call`.
const LINKED_CALL: &str = "SELECT id FROM events
      WHERE source = 'mcp' AND event_type = ?3
        AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.call') END = ?1
        AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.machine') END = ?2
      ORDER BY id LIMIT 1";

/// The call record of `machine` whose payload names `call`; any other call line links nothing.
fn linked_call(tx: &Transaction<'_>, call: &str, machine: &str) -> Result<Option<i64>> {
    let id = tx
        .query_row(
            LINKED_CALL,
            params![call, machine, event_type_to_str(&EventType::MemoryOp)],
            |r| r.get(0),
        )
        .optional()
        .map_err(classify)?;
    Ok(id)
}

/// The calls of `machine` that `rows` touch: `rows` that are its call records, and the calls its
/// captures' receipts name. A receipt's call is a link verified when it was written, so a
/// receipt of another machine never names one here.
const TOUCHED_CALLS: &str = "SELECT c.id FROM events c
      WHERE c.id = ?2 AND c.source = 'mcp' AND c.event_type = ?3
        AND CASE WHEN json_valid(c.payload) THEN json_extract(c.payload, '$.machine') END = ?1
      UNION
     SELECT r.call_event FROM lifecycle_receipts r
      WHERE r.machine = ?1 AND r.event_row = ?2 AND r.call_event IS NOT NULL";

/// The tool captures of `machine` that a receipt links to the call `?2`, stored after it and
/// holding no link in their own payload. `idx_lifecycle_receipts_call` is the key.
const LEGACY_TOOL_EVENTS: &str = "SELECT e.id, e.timestamp,
            CASE WHEN json_valid(e.payload) THEN json_extract(e.payload, '$.seq') END,
            CASE WHEN json_valid(e.payload) THEN json_extract(e.payload, '$.event_id') END
       FROM lifecycle_receipts r JOIN events e ON e.id = r.event_row
      WHERE r.machine = ?1 AND r.call_event = ?2 AND e.id > ?2 AND e.event_type = ?3
        AND CASE WHEN json_valid(e.payload)
                 THEN json_type(e.payload, '$.linked_call_event') END IS NULL";

/// The earliest legacy tool capture of every call `rows` touch (see
/// [`me_storage::lifecycle::Lifecycle::legacy_call_links`]).
///
/// # Errors
///
/// `Storage(Unavailable)` when the store is busy, `Storage(Backend)` for any other SQL failure.
pub(crate) fn legacy_call_links(
    conn: &rusqlite::Connection,
    machine: &str,
    rows: &[i64],
) -> Result<Vec<(i64, i64)>> {
    let mut touched = BTreeSet::new();
    let mut find = conn.prepare_cached(TOUCHED_CALLS).map_err(classify)?;
    for row in rows {
        let calls = find
            .query_map(
                params![machine, row, event_type_to_str(&EventType::MemoryOp)],
                |r| r.get::<_, i64>(0),
            )
            .map_err(classify)?;
        for call in calls {
            touched.insert(call.map_err(classify)?);
        }
    }
    let mut stmt = conn.prepare_cached(LEGACY_TOOL_EVENTS).map_err(classify)?;
    let mut links = Vec::new();
    for call in touched {
        let mut found = stmt
            .query(params![
                machine,
                call,
                event_type_to_str(&EventType::ToolCall)
            ])
            .map_err(classify)?;
        let mut first: Option<(OrderKey, i64)> = None;
        while let Some(row) = found.next().map_err(classify)? {
            let time: String = row.get(1).map_err(classify)?;
            let seq: Option<i64> = row.get(2).map_err(classify)?;
            let event_id: Option<String> = row.get(3).map_err(classify)?;
            let key = OrderKey {
                time: parse_timestamp(&time).map_err(classify)?,
                seq: seq.and_then(|s| u32::try_from(s).ok()).unwrap_or_default(),
                event_id: event_id.unwrap_or_default(),
            };
            let tool: i64 = row.get(0).map_err(classify)?;
            if first.as_ref().is_none_or(|(f, _)| key < *f) {
                first = Some((key, tool));
            }
        }
        links.extend(first.map(|(_, tool)| (call, tool)));
    }
    Ok(links)
}

/// Record `injection` unless its `(machine, event_id)` is held: `true` when it was written. The
/// first read wins, so a held key changes nothing (ADR-0020 section 3).
///
/// # Errors
///
/// `Storage(Unavailable)` when the store is busy, `Storage(Backend)` for any other SQL failure.
pub(crate) fn record_injection(conn: &rusqlite::Connection, injection: &Injection) -> Result<bool> {
    let json = |value: &Value| value.to_string();
    let changed = conn
        .execute(
            "INSERT INTO recall_injections
                 (machine, event_id, session_id, source, project_key, start_key, read_at,
                  duration_ms, settings, candidates, items, block_bytes, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(machine, event_id) DO NOTHING",
            params![
                injection.machine,
                injection.event_id,
                injection.session_id,
                injection.source,
                injection.project_key,
                injection.start.to_text(),
                text(injection.read_at),
                i64::try_from(injection.duration_ms).map_err(StorageError::backend)?,
                json(&injection.settings),
                json(&injection.candidates),
                json(&injection.items),
                i64::try_from(injection.block_bytes).map_err(StorageError::backend)?,
                injection.status,
            ],
        )
        .map_err(classify)?;
    Ok(changed == 1)
}

/// Whether `(machine, event_id)` has an injection row, and how many of `facts` are expired, not
/// valid now or gone: one statement, so one snapshot.
///
/// # Errors
///
/// `Storage(Backend)` on a read failure.
pub(crate) fn injection_standing(
    conn: &rusqlite::Connection,
    machine: &str,
    event_id: &str,
    facts: &[i64],
) -> Result<InjectionStanding> {
    let facts: BTreeSet<i64> = facts.iter().copied().collect();
    let (held, holding): (bool, i64) = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM recall_injections WHERE machine = ?1 AND event_id = ?2),
                    (SELECT COUNT(*) FROM facts
                      WHERE id IN (SELECT value FROM json_each(?3))
                        AND t_expired IS NULL
                        AND (t_valid IS NULL OR t_valid <= ?4)
                        AND (t_invalid IS NULL OR t_invalid > ?4))",
            params![
                machine,
                event_id,
                serde_json::to_string(&facts)?,
                Timestamp::now().to_rfc3339()
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(classify)?;
    Ok(InjectionStanding {
        held,
        stale: facts
            .len()
            .saturating_sub(usize::try_from(holding).unwrap_or(0)),
    })
}

/// What the segment step needs of the delivered event.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent rule of the segment step"
)]
struct Seen {
    kind: Kind,
    /// A main-agent stop whose outcome is `completed`: it gets an uptake row (ADR-0020 section 9).
    completed_stop: bool,
    main_turn: bool,
    boundary: bool,
    final_message: bool,
    fact: Option<i64>,
}

/// A session's latest segment, as `step` and the update need it.
struct Latest {
    id: i64,
    number: i64,
    state: SegmentState,
    final_key: Option<String>,
    final_fact: Option<i64>,
}

fn latest_segment(tx: &Transaction<'_>, machine: &str, session_id: &str) -> Result<Option<Latest>> {
    let row = tx
        .query_row(
            "SELECT id, number, start_key, last_key, ended_by IS NOT NULL, final_key, final_fact
               FROM lifecycle_segments WHERE machine = ?1 AND session_id = ?2
              ORDER BY number DESC LIMIT 1",
            params![machine, session_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, bool>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                ))
            },
        )
        .optional()
        .map_err(classify)?;
    let Some((id, number, start, last, ended, final_key, final_fact)) = row else {
        return Ok(None);
    };
    let corrupt = || MemoryError::Internal(format!("lifecycle segment {id} holds a malformed key"));
    Ok(Some(Latest {
        id,
        number,
        state: SegmentState {
            start: OrderKey::from_text(&start).ok_or_else(corrupt)?,
            last: OrderKey::from_text(&last).ok_or_else(corrupt)?,
            ended,
        },
        final_key,
        final_fact,
    }))
}

/// The main-agent completed stops of `session` on `machine`: their order keys, rebuilt from the
/// event's time and its payload's sequence and event ID (the pattern of [`LIVE_EVENTS`]), whatever
/// capture origin wrote them. `session_id` is the key of `idx_events_session`.
///
/// Only the events dated from `?3` to `?4`, both to the second, however the second is spelled: this
/// runs under the write lock, and a long session has tens of thousands of others (#1398). The outer
/// `CASE` makes sure that no payload is parsed before its date is tested; the order of terms joined
/// by `AND` is the planner's.
const COMPLETED_STOPS: &str = "SELECT timestamp,
            CASE WHEN json_valid(payload) THEN json_extract(payload, '$.seq') END,
            CASE WHEN json_valid(payload) THEN json_extract(payload, '$.event_id') END
       FROM events
      WHERE session_id = ?1
        AND CASE WHEN substr(timestamp, 1, 19) BETWEEN substr(?3, 1, 19) AND substr(?4, 1, 19) THEN
                CASE WHEN json_valid(payload)
                     THEN json_extract(payload, '$.machine') = ?2
                      AND json_extract(payload, '$.kind') = 'stop'
                      AND json_extract(payload, '$.actor') = 'main'
                      AND json_extract(payload, '$.outcome') = 'completed' END
            END";

/// The uptake row of one main-agent completed stop (ADR-0020 section 9): the injection of its
/// session whose session start has the greatest order key below the stop's, among those held now,
/// or none. A stop has one row, written once and never rewritten.
fn write_uptake(
    tx: &Transaction<'_>,
    machine: &str,
    session_id: &str,
    stop: &OrderKey,
    now: &str,
) -> Result<()> {
    let stop_key = stop.to_text();
    tx.execute(
        "INSERT INTO recall_uptake
             (machine, stop_event_id, session_id, stop_key, injection_event, written_at)
         VALUES (?1, ?2, ?3, ?4,
                 (SELECT event_id FROM recall_injections
                   WHERE machine = ?1 AND session_id = ?3 AND start_key < ?4
                   ORDER BY start_key DESC LIMIT 1),
                 ?5)
         ON CONFLICT(machine, stop_event_id) DO NOTHING",
        params![machine, stop.event_id, session_id, stop_key, now],
    )
    .map_err(classify)?;
    Ok(())
}

/// The order key of a row whose first three columns are an event's timestamp and its payload's
/// sequence and event ID.
fn rebuilt_key(row: &rusqlite::Row<'_>) -> Result<OrderKey> {
    let time: String = row.get(0).map_err(classify)?;
    let seq: Option<i64> = row.get(1).map_err(classify)?;
    let event_id: Option<String> = row.get(2).map_err(classify)?;
    Ok(OrderKey {
        time: parse_timestamp(&time).map_err(classify)?,
        seq: seq.and_then(|s| u32::try_from(s).ok()).unwrap_or_default(),
        event_id: event_id.unwrap_or_default(),
    })
}

/// Write the uptake rows of the completed stops whose keys lie in `[start, last]`.
fn write_segment_uptake(
    tx: &Transaction<'_>,
    machine: &str,
    session_id: &str,
    range: (&OrderKey, &OrderKey),
    now: &str,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(COMPLETED_STOPS).map_err(classify)?;
    // To the second only: the keys themselves are compared below.
    let dated = (range.0.time.to_rfc3339(), range.1.time.to_rfc3339());
    let mut rows = stmt
        .query(params![session_id, machine, dated.0, dated.1])
        .map_err(classify)?;
    let mut stops = Vec::new();
    while let Some(row) = rows.next().map_err(classify)? {
        let stop = rebuilt_key(row)?;
        if *range.0 <= stop && stop <= *range.1 {
            stops.push(stop);
        }
    }
    drop(rows);
    for stop in &stops {
        write_uptake(tx, machine, session_id, stop, now)?;
    }
    Ok(())
}

/// Whose a segment is, and the order keys it spans.
struct Bounds {
    machine: String,
    session_id: String,
    start: OrderKey,
    last: OrderKey,
}

fn segment_bounds(conn: &rusqlite::Connection, id: i64) -> Result<Bounds> {
    let (machine, session_id, start, last): (String, String, String, String) = conn
        .query_row(
            "SELECT machine, session_id, start_key, last_key
               FROM lifecycle_segments WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(classify)?
        .ok_or_else(|| MemoryError::NotFound(format!("lifecycle segment {id}")))?;
    let corrupt = || MemoryError::Internal(format!("lifecycle segment {id} holds a malformed key"));
    Ok(Bounds {
        machine,
        session_id,
        start: OrderKey::from_text(&start).ok_or_else(corrupt)?,
        last: OrderKey::from_text(&last).ok_or_else(corrupt)?,
    })
}

/// End segment `id` when it is open, and write the uptake rows of its completed stops in the
/// same transaction, so a segment never ends without them (ADR-0020 sections 5 and 9).
fn end_segment(tx: &Transaction<'_>, id: i64, by: EndedBy, at: &str) -> Result<()> {
    let ended = tx
        .execute(
            "UPDATE lifecycle_segments SET ended_by = ?1, ended_at = ?2
              WHERE id = ?3 AND ended_by IS NULL",
            params![by.as_str(), at, id],
        )
        .map_err(classify)?;
    if ended == 0 {
        return Ok(());
    }
    let segment = segment_bounds(tx, id)?;
    write_segment_uptake(
        tx,
        &segment.machine,
        &segment.session_id,
        (&segment.start, &segment.last),
        at,
    )
}

/// ADR-0020 §5: apply `step`'s verdict on `order` to the session's segments, then end the
/// segment the event is in when it is a session end. Every end is a conditional update, so a
/// segment ends once.
fn step_segments(
    tx: &Transaction<'_>,
    key: &ReceiptKey<'_>,
    session_id: &str,
    order: &OrderKey,
    seen: &Seen,
) -> Result<()> {
    let now = text(key.received_at);
    let latest = latest_segment(tx, key.machine, session_id)?;
    let verdict = step(latest.as_ref().map(|l| &l.state), order, seen.boundary);
    let order_text = order.to_text();
    let kind = seen.kind.as_str();
    let (final_key, final_fact) = (seen.final_message)
        .then_some((&order_text, seen.fact))
        .unzip();
    let segment = match (verdict, latest) {
        (Step::Late, latest) => {
            if seen.completed_stop {
                // A late completed stop gets its row when it is applied (ADR-0020 section 9).
                write_uptake(tx, key.machine, session_id, order, &now)?;
            }
            if let Some(open) = latest.filter(|l| !l.state.ended) {
                tx.execute(
                    "UPDATE lifecycle_segments SET received_at = ?1
                      WHERE id = ?2 AND ended_by IS NULL",
                    params![now, open.id],
                )
                .map_err(classify)?;
            }
            return Ok(());
        }
        (Step::Join, Some(latest)) => {
            let last = latest.state.last.clone().max(order.clone());
            let takes_final = final_key.is_some_and(|k| {
                latest
                    .final_key
                    .as_deref()
                    .is_none_or(|current| k.as_str() > current)
            });
            let (final_key, final_fact) = if takes_final {
                (final_key.cloned(), final_fact.flatten())
            } else {
                (latest.final_key, latest.final_fact)
            };
            tx.execute(
                "UPDATE lifecycle_segments
                    SET last_key = ?1, received_at = ?2,
                        counts = json_set(counts, '$.' || ?3,
                                          COALESCE(json_extract(counts, '$.' || ?3), 0) + 1),
                        main_turns = main_turns + ?4, final_key = ?5, final_fact = ?6
                  WHERE id = ?7",
                params![
                    last.to_text(),
                    now,
                    kind,
                    i64::from(seen.main_turn),
                    final_key,
                    final_fact,
                    latest.id
                ],
            )
            .map_err(classify)?;
            latest.id
        }
        (Step::Open { ends_latest }, latest) => {
            let number = latest.as_ref().map_or(1, |l| l.number + 1);
            if let (Some(latest), Some(by)) = (&latest, ends_latest) {
                end_segment(tx, latest.id, by, &now)?;
            }
            tx.execute(
                "INSERT INTO lifecycle_segments
                     (machine, session_id, number, start_key, last_key, received_at, counts,
                      main_turns, final_key, final_fact)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5, json_object(?6, 1), ?7, ?8, ?9)",
                params![
                    key.machine,
                    session_id,
                    number,
                    order_text,
                    now,
                    kind,
                    i64::from(seen.main_turn),
                    final_key,
                    final_fact.flatten()
                ],
            )
            .map_err(classify)?;
            tx.last_insert_rowid()
        }
        (Step::Join, None) => {
            return Err(MemoryError::Internal(
                "a session with no segment cannot be joined".to_owned(),
            ));
        }
    };
    if seen.kind == Kind::SessionEnd {
        end_segment(tx, segment, EndedBy::SessionEnd, &now)?;
    }
    Ok(())
}

/// The `config` key a skip total lives under (#1171): one per reason, so a report can name it.
const SKIP_PREFIX: &str = "skip.";

/// Raise `reason`'s skip total by one, in the delivery's own transaction.
fn count_skip(tx: &Transaction<'_>, reason: &'static str) -> Result<()> {
    let key = format!("{SKIP_PREFIX}{reason}");
    tx.execute(
        "INSERT INTO config (key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        params![key],
    )
    .map_err(classify)?;
    Ok(())
}

/// Every skip total the store holds, by reason, in key order (#1171).
///
/// # Errors
///
/// `Storage(Backend)` on a read failure or a total that is not a count.
pub fn read_skips(tx: &Transaction<'_>) -> Result<BTreeMap<String, u64>> {
    let mut statement = tx
        .prepare("SELECT key, value FROM config WHERE substr(key, 1, 5) = ?1 ORDER BY key")
        .map_err(classify)?;
    let rows = statement
        .query_map(params![SKIP_PREFIX], |r| {
            let key: String = r.get(0)?;
            let value: String = r.get(1)?;
            Ok((key, value))
        })
        .map_err(classify)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(classify)?;
    let mut totals = BTreeMap::new();
    for (key, value) in rows {
        let total = value.parse::<u64>().map_err(StorageError::backend)?;
        totals.insert(key[SKIP_PREFIX.len()..].to_owned(), total);
    }
    Ok(totals)
}

/// How many quarantine records the store holds.
///
/// # Errors
///
/// `Storage(Backend)` on a read failure.
pub fn count_quarantined(conn: &rusqlite::Connection) -> Result<u64> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM lifecycle_receipts WHERE quarantine IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .map_err(classify)?;
    Ok(u64::try_from(count).unwrap_or_default())
}

/// Every receipt, in key order, one at a time (the JSON export).
///
/// # Errors
///
/// `Storage(Backend)` on a read failure, or what `f` returns.
pub fn for_each_receipt(
    conn: &rusqlite::Connection,
    f: &mut dyn FnMut(LifecycleReceiptSnapshot) -> Result<()>,
) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "SELECT machine, event_id, body_sha256, received_at, event_row, call_event, quarantine
               FROM lifecycle_receipts ORDER BY machine, event_id",
        )
        .map_err(classify)?;
    let mut rows = stmt.query([]).map_err(classify)?;
    while let Some(row) = rows.next().map_err(classify)? {
        let digest: Vec<u8> = row.get(2).map_err(classify)?;
        let received_at: String = row.get(3).map_err(classify)?;
        let quarantine: Option<String> = row.get(6).map_err(classify)?;
        f(LifecycleReceiptSnapshot {
            machine: row.get(0).map_err(classify)?,
            event_id: row.get(1).map_err(classify)?,
            body_sha256: digest.iter().fold(String::new(), |mut hex, b| {
                let _ = write!(hex, "{b:02x}");
                hex
            }),
            received_at: parse_timestamp(&received_at).map_err(classify)?,
            event_row: row.get(4).map_err(classify)?,
            call_event: row.get(5).map_err(classify)?,
            quarantine: quarantine
                .map(|text| serde_json::from_str(&text))
                .transpose()
                .map_err(StorageError::backend)?,
        })?;
    }
    Ok(())
}

/// Every segment, in id order, one at a time (the JSON export).
///
/// # Errors
///
/// `Storage(Backend)` on a read failure, or what `f` returns.
pub fn for_each_segment(
    conn: &rusqlite::Connection,
    f: &mut dyn FnMut(LifecycleSegmentSnapshot) -> Result<()>,
) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "SELECT id, machine, session_id, number, start_key, last_key, received_at, counts,
                    main_turns, final_key, final_fact, ended_by, ended_at
               FROM lifecycle_segments ORDER BY id",
        )
        .map_err(classify)?;
    let mut rows = stmt.query([]).map_err(classify)?;
    while let Some(row) = rows.next().map_err(classify)? {
        let received_at: String = row.get(6).map_err(classify)?;
        let counts: String = row.get(7).map_err(classify)?;
        let ended_at: Option<String> = row.get(12).map_err(classify)?;
        f(LifecycleSegmentSnapshot {
            id: row.get(0).map_err(classify)?,
            machine: row.get(1).map_err(classify)?,
            session_id: row.get(2).map_err(classify)?,
            number: row.get(3).map_err(classify)?,
            start_key: row.get(4).map_err(classify)?,
            last_key: row.get(5).map_err(classify)?,
            received_at: parse_timestamp(&received_at).map_err(classify)?,
            counts: serde_json::from_str(&counts).map_err(StorageError::backend)?,
            main_turns: row.get(8).map_err(classify)?,
            final_key: row.get(9).map_err(classify)?,
            final_fact: row.get(10).map_err(classify)?,
            ended_by: row.get(11).map_err(classify)?,
            ended_at: parse_optional_timestamp(ended_at.as_deref()).map_err(classify)?,
        })?;
    }
    Ok(())
}

/// End, as idle, every open segment whose latest event was received before `idle_before`, in one
/// transaction; returns how many.
///
/// # Errors
///
/// As [`record_delivery`].
pub(crate) fn end_idle_segments(
    conn: &rusqlite::Connection,
    idle_before: Timestamp,
    now: Timestamp,
) -> Result<usize> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(classify)?;
    let idle: Vec<i64> = {
        let mut stmt = tx
            .prepare(
                "SELECT id FROM lifecycle_segments WHERE ended_by IS NULL AND received_at < ?1",
            )
            .map_err(classify)?;
        stmt.query_map(params![text(idle_before)], |r| r.get(0))
            .map_err(classify)?
            .collect::<rusqlite::Result<_>>()
            .map_err(classify)?
    };
    let now = text(now);
    for id in &idle {
        end_segment(&tx, *id, EndedBy::Idle, &now)?;
    }
    tx.commit().map_err(classify)?;
    Ok(idle.len())
}

/// The IDs of the ended segments the nightly job has not marked (#1289), in ID order.
///
/// # Errors
///
/// `Storage(Unavailable)` when the store is busy, `Storage(Backend)` for any other SQL failure.
pub(crate) fn pending_segments(conn: &rusqlite::Connection) -> Result<Vec<i64>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id FROM lifecycle_segments
              WHERE ended_by IS NOT NULL AND dreamt_at IS NULL ORDER BY id",
        )
        .map_err(classify)?;
    let ids = stmt.query_map([], |r| r.get(0)).map_err(classify)?;
    Ok(ids.collect::<rusqlite::Result<_>>().map_err(classify)?)
}

/// The events of one session and machine: the key's three columns (see [`rebuilt_key`]), the
/// row, its scope, the kind of a main-agent event, its outcome, and whether its message is a
/// non-empty text. `session_id` is the key of `idx_events_session`.
const SEGMENT_EVENTS: &str = "SELECT timestamp,
            CASE WHEN json_valid(payload) THEN json_extract(payload, '$.seq') END,
            CASE WHEN json_valid(payload) THEN json_extract(payload, '$.event_id') END,
            id, scope_id,
            CASE WHEN json_valid(payload) AND json_extract(payload, '$.actor') = 'main'
                 THEN json_extract(payload, '$.kind') END,
            CASE WHEN json_valid(payload) THEN json_extract(payload, '$.outcome') END,
            CASE WHEN json_valid(payload) AND json_type(payload, '$.message') = 'text'
                 THEN json_extract(payload, '$.message') <> '' END
       FROM events
      WHERE session_id = ?1
        AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.machine') END = ?2";

/// The active memories made from the events `?1` (a JSON array of rows): those that name one of
/// them, or the call record one of their receipts links. The `+` keeps the planner off
/// `idx_facts_expired`, which would read every active memory of the store.
const SEGMENT_MEMORIES: &str = "SELECT id, scope_id FROM facts
      WHERE +t_expired IS NULL
        AND source_event_id IN (
            SELECT value FROM json_each(?1)
             UNION ALL
            SELECT call_event FROM lifecycle_receipts
             WHERE event_row IN (SELECT value FROM json_each(?1)))";

/// How the last main-agent prompt, tool call, turn end or compaction of a segment leaves it
/// without a summary (#1289, decision 7).
fn no_summary(kind: &str, outcome: Option<&str>, has_message: bool) -> Option<NoSummary> {
    match (kind, outcome) {
        ("compact", _) => None,
        ("stop", Some("completed")) if has_message => None,
        ("stop", Some("api_error")) => Some(NoSummary::Error),
        _ => Some(NoSummary::WentOn),
    }
}

/// The segments of `?3` (a JSON array of IDs) that belong to one machine's session, in ID order.
const SESSION_SEGMENTS: &str = "SELECT id FROM lifecycle_segments
      WHERE machine = ?1 AND session_id = ?2
        AND id IN (SELECT value FROM json_each(?3))
      ORDER BY id";

/// What the segments of `listed` that belong to the session of segment `id` ask of the nightly
/// job (see [`me_storage::lifecycle::Lifecycle::session_work`]).
///
/// # Errors
///
/// `NotFound` when no segment has this ID; `Storage(Unavailable)` when the store is busy,
/// `Storage(Backend)` for any other SQL failure.
pub(crate) fn session_work(
    conn: &rusqlite::Connection,
    id: i64,
    listed: &[i64],
) -> Result<Vec<SegmentWork>> {
    session_work_by(conn, id, listed, rebuilt_key)
}

/// One segment's share of its session's events, as the one pass gathers it.
struct Gathered {
    id: i64,
    bounds: Bounds,
    events: Vec<i64>,
    homes: BTreeSet<i64>,
    last_turn: Option<(OrderKey, Option<NoSummary>)>,
}

/// [`session_work`] over the reader of an event's key, called once for each event row read: a
/// test counts it (#1397). The session's events are read once, whatever the number of its
/// segments; a row goes to every segment whose bounds hold its key.
fn session_work_by(
    conn: &rusqlite::Connection,
    id: i64,
    listed: &[i64],
    mut key_of: impl FnMut(&rusqlite::Row<'_>) -> Result<OrderKey>,
) -> Result<Vec<SegmentWork>> {
    let session = segment_bounds(conn, id)?;
    let ids: Vec<i64> = {
        let mut stmt = conn.prepare_cached(SESSION_SEGMENTS).map_err(classify)?;
        let rows = stmt
            .query_map(
                params![
                    session.machine,
                    session.session_id,
                    serde_json::to_string(listed)?
                ],
                |r| r.get(0),
            )
            .map_err(classify)?;
        rows.collect::<rusqlite::Result<_>>().map_err(classify)?
    };
    let mut segments = Vec::with_capacity(ids.len());
    for id in ids {
        segments.push(Gathered {
            id,
            bounds: segment_bounds(conn, id)?,
            events: Vec::new(),
            homes: BTreeSet::new(),
            last_turn: None,
        });
    }

    let mut stmt = conn.prepare_cached(SEGMENT_EVENTS).map_err(classify)?;
    let mut rows = stmt
        .query(params![session.session_id, session.machine])
        .map_err(classify)?;
    while let Some(row) = rows.next().map_err(classify)? {
        let key = key_of(row)?;
        let within = |segment: &Gathered| segment.bounds.start <= key && key <= segment.bounds.last;
        // An event of no listed segment is not read further, as before: its other fields may
        // hold anything.
        if !segments.iter().any(within) {
            continue;
        }
        let event: i64 = row.get(3).map_err(classify)?;
        let home: i64 = row.get(4).map_err(classify)?;
        let kind: Option<String> = row.get(5).map_err(classify)?;
        // The outcome and the message are read only for a turn that is the last so far of one
        // of its segments, as before: an older turn's may hold anything.
        let latest = |segment: &Gathered| {
            within(segment)
                && segment
                    .last_turn
                    .as_ref()
                    .is_none_or(|(last, _)| *last < key)
        };
        let turn = match kind.as_deref() {
            Some(kind @ ("prompt" | "tool_use" | "stop" | "compact"))
                if segments.iter().any(latest) =>
            {
                let outcome: Option<String> = row.get(6).map_err(classify)?;
                let message: Option<bool> = row.get(7).map_err(classify)?;
                Some(no_summary(kind, outcome.as_deref(), message == Some(true)))
            }
            _ => None,
        };
        for segment in &mut segments {
            if key < segment.bounds.start || segment.bounds.last < key {
                continue;
            }
            segment.events.push(event);
            segment.homes.insert(home);
            if let Some(verdict) = turn
                && segment
                    .last_turn
                    .as_ref()
                    .is_none_or(|(last, _)| *last < key)
            {
                segment.last_turn = Some((key.clone(), verdict));
            }
        }
    }

    let mut stmt = conn.prepare_cached(SEGMENT_MEMORIES).map_err(classify)?;
    let mut works = Vec::with_capacity(segments.len());
    for mut segment in segments {
        let mut memories = Vec::new();
        let mut rows = stmt
            .query(params![serde_json::to_string(&segment.events)?])
            .map_err(classify)?;
        while let Some(row) = rows.next().map_err(classify)? {
            memories.push(row.get(0).map_err(classify)?);
            segment.homes.insert(row.get(1).map_err(classify)?);
        }
        works.push(SegmentWork {
            segment: segment.id,
            start: segment.bounds.start.to_text(),
            homes: segment.homes.into_iter().collect(),
            waiting: !embed_queue::waiting_among(conn, &memories)?.is_empty(),
            no_summary: segment.last_turn.and_then(|(_, verdict)| verdict),
        });
    }
    Ok(works)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use me_types::types::Duration;
    use rusqlite::Connection;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_util::tables;
    use me_types::types::{EmbeddingFailure, EmbeddingFingerprint, FactType, NewEvent, NewFact};

    fn t0() -> Timestamp {
        Timestamp::from_ymd_hms(2026, 11, 21, 9, 0, 0).unwrap()
    }

    fn key(secs: i64, id: &str) -> OrderKey {
        OrderKey {
            time: t0() + Duration::seconds(secs),
            seq: 1,
            event_id: id.to_owned(),
        }
    }

    fn event(session: &str) -> NewEvent {
        NewEvent {
            timestamp: t0(),
            event_type: EventType::Interaction,
            payload: json!({}),
            source: "lifecycle".into(),
            session_id: Some(session.to_owned()),
            scope_id: 1,
            origin_node_id: "lifecycle".into(),
            sequence_id: 0,
            created_at: None,
        }
    }

    fn vectorless(content: &str) -> NewFact {
        NewFact::builder(content, Vec::new(), FactType::Episodic)
            .scope_id(1)
            .build()
    }

    /// One row of `lifecycle_segments`, without its ids.
    #[derive(Debug, Clone, PartialEq)]
    struct Segment {
        number: i64,
        start: String,
        last: String,
        counts: Value,
        main_turns: i64,
        final_key: Option<String>,
        final_fact: Option<i64>,
        ended_by: Option<String>,
        ended_at: Option<String>,
        received_at: String,
    }

    struct Harness {
        conn: Connection,
        registry: UpcasterRegistry,
        arrivals: Cell<i64>,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                conn: crate::test_util::setup_memory_db(),
                registry: UpcasterRegistry::new(),
                arrivals: Cell::new(0),
            }
        }

        /// Deliver one event of `session` as `laptop`, `secs` after `t0` on the client's clock;
        /// each delivery arrives one second after the previous one.
        fn deliver(
            &self,
            id: &str,
            session: &str,
            secs: i64,
            kind: Kind,
            tweak: impl FnOnce(&mut CaptureWrite),
        ) -> Applied {
            self.deliver_as("laptop", id, session, secs, kind, tweak)
        }

        fn deliver_as(
            &self,
            machine: &str,
            id: &str,
            session: &str,
            secs: i64,
            kind: Kind,
            tweak: impl FnOnce(&mut CaptureWrite),
        ) -> Applied {
            self.arrivals.set(self.arrivals.get() + 1);
            let mut capture = CaptureWrite {
                home: "p".to_owned(),
                event: event(session),
                session_id: session.to_owned(),
                key: key(secs, id),
                kind,
                main_turn: matches!(kind, Kind::Prompt | Kind::Stop),
                boundary: false,
                final_message: false,
                activity: None,
                fact: None,
                call: None,
                copy: false,
                prompt: None,
            };
            tweak(&mut capture);
            let receipt = ReceiptKey {
                machine,
                event_id: id,
                body_sha256: &[7; 32],
                received_at: t0() + Duration::seconds(10_000 + self.arrivals.get()),
            };
            record_delivery(
                &self.conn,
                &self.registry,
                4,
                &receipt,
                &DeliveryWrite::Capture(Box::new(capture)),
            )
            .unwrap()
        }

        fn segments(&self, session: &str) -> Vec<Segment> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT number, start_key, last_key, counts, main_turns, final_key, final_fact,
                            ended_by, ended_at, received_at
                       FROM lifecycle_segments WHERE session_id = ?1 ORDER BY number",
                )
                .unwrap();
            stmt.query_map([session], |r| {
                Ok(Segment {
                    number: r.get(0)?,
                    start: r.get(1)?,
                    last: r.get(2)?,
                    counts: serde_json::from_str(&r.get::<_, String>(3)?).unwrap(),
                    main_turns: r.get(4)?,
                    final_key: r.get(5)?,
                    final_fact: r.get(6)?,
                    ended_by: r.get(7)?,
                    ended_at: r.get(8)?,
                    received_at: r.get(9)?,
                })
            })
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect()
        }
    }

    /// #1339: a kept prompt commits with its event, once, whether its text is blocked or not.
    #[test]
    fn a_prompt_commits_with_its_event() {
        let h = Harness::new();
        let asked = "why does the heron wade";
        let keep = |c: &mut CaptureWrite| c.prompt = Some(asked.to_owned());
        let stored = h.deliver("a", "s", 10, Kind::Prompt, keep);
        let Applied::Stored { event, .. } = stored else {
            panic!("stored: {stored:?}");
        };
        let rows = || -> Vec<(i64, i64, String, String, String)> {
            h.conn
                .prepare("SELECT event_id, scope_id, machine, session_id, content FROM prompts")
                .unwrap()
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap()
                .map(std::result::Result::unwrap)
                .collect()
        };
        let leaf: i64 = h
            .conn
            .query_row("SELECT scope_id FROM events WHERE id = ?1", [event], |r| {
                r.get(0)
            })
            .unwrap();
        let kept = vec![(
            event,
            leaf,
            "laptop".to_owned(),
            "s".to_owned(),
            asked.to_owned(),
        )];
        assert_eq!(rows(), kept);
        assert_eq!(
            crate::store::embedding_meta::load_recorded(&h.conn).unwrap(),
            me_types::types::RecordedEmbedding::Dimension(4)
        );

        // A repeated delivery is a duplicate and adds none.
        assert_eq!(
            h.deliver("a", "s", 10, Kind::Prompt, keep),
            Applied::Duplicate
        );
        assert_eq!(rows(), kept);
        // A prompt with no searchable text keeps its event and no row.
        h.deliver("b", "s", 20, Kind::Prompt, |_| {});
        assert_eq!(rows(), kept);

        // A blocked text still gets its row: every read filters.
        h.conn
            .execute(
                "INSERT INTO fact_tombstones (content_hash, forgotten_at)
                 VALUES (?1, '2026-01-01T00:00:00Z')",
                [crate::store::facts::content_hash(
                    "a text that was forgotten",
                )],
            )
            .unwrap();
        h.deliver("c", "s", 30, Kind::Prompt, |c| {
            c.prompt = Some("a text that was forgotten".to_owned());
        });
        assert_eq!(rows().len(), 2);
    }

    fn final_message(fact: &str) -> impl FnOnce(&mut CaptureWrite) {
        let fact = vectorless(fact);
        move |c| {
            c.final_message = true;
            c.fact = Some(fact);
        }
    }

    fn fact_of(applied: &Applied) -> i64 {
        match applied {
            Applied::Stored {
                fact: Some(fact), ..
            } => *fact,
            other => panic!("expected a stored fact, got {other:?}"),
        }
    }

    #[test]
    fn segments_follow_the_order_key() {
        let h = Harness::new();
        let boundary = |c: &mut CaptureWrite| c.boundary = true;

        // Open, then join: counts, main turns, the last key and the final message.
        h.deliver("a", "s", 0, Kind::SessionStart, boundary);
        h.deliver("b", "s", 10, Kind::Prompt, |_| {});
        let done = h.deliver("c", "s", 30, Kind::Stop, final_message("done"));
        let done = fact_of(&done);
        let seg = &h.segments("s")[0];
        assert_eq!(seg.start, key(0, "a").to_text());
        assert_eq!(seg.last, key(30, "c").to_text());
        assert_eq!(
            seg.counts,
            json!({ "session_start": 1, "prompt": 1, "stop": 1 })
        );
        assert_eq!(seg.main_turns, 2);
        assert_eq!(
            seg.final_key.as_deref(),
            Some(key(30, "c").to_text().as_str())
        );
        assert_eq!(seg.final_fact, Some(done));
        assert_eq!(seg.ended_by, None);

        // Out of order inside the range: joins; a final message with a smaller key is stored
        // and its memory made, but the segment's final message stays the greater key's.
        h.deliver("d", "s", 20, Kind::Prompt, |_| {});
        h.deliver("e", "s", 25, Kind::Stop, final_message("earlier"));
        let seg = &h.segments("s")[0];
        assert_eq!(
            seg.last,
            key(30, "c").to_text(),
            "the last key is the greatest"
        );
        assert_eq!(seg.main_turns, 4);
        assert_eq!(
            seg.final_key.as_deref(),
            Some(key(30, "c").to_text().as_str())
        );
        assert_eq!(seg.final_fact, Some(done));

        // A boundary after the last event ends the segment and opens the next.
        h.deliver("f", "s", 40, Kind::SessionStart, boundary);
        let ended_by_start = h.segments("s")[0].clone();
        assert_eq!(ended_by_start.ended_by.as_deref(), Some("session_start"));
        assert!(ended_by_start.ended_at.is_some());
        assert_eq!(h.segments("s")[1].start, key(40, "f").to_text());

        // A session end ends the segment it joins, with no main turn: no checkpoint.
        h.deliver("g", "s", 50, Kind::SessionEnd, |_| {});
        let ended_by_end = h.segments("s")[1].clone();
        assert_eq!(ended_by_end.ended_by.as_deref(), Some("session_end"));
        assert_eq!(
            ended_by_end.last,
            key(50, "g").to_text(),
            "the end is the last key"
        );
        assert_eq!(ended_by_end.main_turns, 0);

        // A late event is stored and changes no row, and a late resume opens nothing.
        let late = h.deliver("h", "s", 45, Kind::Prompt, |_| {});
        assert!(matches!(late, Applied::Stored { .. }));
        h.deliver("i", "s", 5, Kind::SessionStart, boundary);
        let rows = h.segments("s");
        assert_eq!(rows, [ended_by_start, ended_by_end.clone()]);

        // After an ended segment, the next event opens another.
        h.deliver("j", "s", 60, Kind::Prompt, |_| {});
        let rows = h.segments("s");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], ended_by_end);
        assert_eq!(
            (
                rows[2].number,
                rows[2].main_turns,
                rows[2].ended_by.as_deref()
            ),
            (3, 1, None)
        );
    }

    #[test]
    fn a_client_gap_over_the_threshold_ends_the_segment_as_a_gap() {
        let h = Harness::new();
        h.deliver("a", "g", 0, Kind::Prompt, |_| {});
        h.deliver("b", "g", 1800, Kind::Prompt, |_| {});
        assert_eq!(h.segments("g").len(), 1, "exactly 30 minutes joins");

        h.deliver("c", "g", 1800 + 1801, Kind::Prompt, |_| {});

        let rows = h.segments("g");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].ended_by.as_deref(), Some("gap"));
        assert_eq!(rows[1].start, key(3601, "c").to_text());
    }

    #[test]
    fn a_late_event_only_refreshes_an_open_segment_receipt_time() {
        let h = Harness::new();
        h.deliver("a", "o", 100, Kind::Prompt, |_| {});
        let before = h.segments("o")[0].clone();

        h.deliver("b", "o", 50, Kind::Prompt, |_| {});

        let after = h.segments("o")[0].clone();
        assert!(after.received_at > before.received_at);
        assert_eq!(
            Segment {
                received_at: before.received_at.clone(),
                ..after
            },
            before
        );
    }

    fn call_record(h: &Harness, source: &str, call: &str, machine: &str) -> i64 {
        let mut record = event("");
        record.event_type = EventType::MemoryOp;
        record.source = source.to_owned();
        record.payload = json!({ "call": call, "tool": "recall", "machine": machine });
        EventStore::new(&h.conn, &h.registry)
            .insert(&record)
            .unwrap()
    }

    fn linked(h: &Harness, machine: &str, id: &str, call: &str) -> Option<i64> {
        let Applied::Stored { event, .. } = h.deliver_as(machine, id, "s", 0, Kind::ToolUse, |c| {
            c.event.event_type = EventType::ToolCall;
            c.event.payload = json!({"machine": machine, "event_id": id, "seq": 1});
            c.call = Some(call.to_owned());
        }) else {
            panic!("expected a stored tool event");
        };
        let (receipt, stored): (Option<i64>, Option<i64>) = h
            .conn
            .query_row(
                "SELECT r.call_event, json_extract(e.payload, '$.linked_call_event')
                   FROM lifecycle_receipts r JOIN events e ON e.id = r.event_row
                  WHERE r.machine = ?1 AND r.event_id = ?2 AND e.id = ?3",
                params![machine, id, event],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, receipt, "the capture and its receipt agree");
        receipt
    }

    #[test]
    fn a_call_links_only_the_same_machines_record() {
        let h = Harness::new();
        let (laptop, desktop) = ("aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb");
        let laptop_row = call_record(&h, "mcp", laptop, "laptop");
        let desktop_row = call_record(&h, "mcp", desktop, "desktop");
        call_record(&h, "lifecycle", "dddddddddddddddd", "laptop");
        // A malformed payload never fails an insert or a lookup.
        h.conn
            .execute(
                "INSERT INTO events (timestamp, event_type, payload, source)
                 VALUES ('t', 'memory_op', 'not json', 'mcp')",
                [],
            )
            .unwrap();

        assert_eq!(linked(&h, "laptop", "e1", laptop), Some(laptop_row));
        assert_eq!(linked(&h, "desktop", "e2", desktop), Some(desktop_row));
        assert_eq!(
            linked(&h, "desktop", "e3", laptop),
            None,
            "another machine's call"
        );
        assert_eq!(
            linked(&h, "laptop", "e4", desktop),
            None,
            "another machine's call"
        );
        assert_eq!(
            linked(&h, "laptop", "e5", "cccccccccccccccc"),
            None,
            "a forged line"
        );
        assert_eq!(
            linked(&h, "laptop", "e6", "dddddddddddddddd"),
            None,
            "not an MCP record"
        );
    }

    /// #1187: only an imported subagent's capture is compared with the event its key holds, and only
    /// what happened counts: not the agent's ID, nor the link to an MCP call the first insert added.
    #[test]
    fn a_subagents_capture_read_from_its_other_file_is_a_duplicate() {
        let h = Harness::new();
        let call = "aaaaaaaaaaaaaaaa";
        call_record(&h, "mcp", call, "laptop");
        let deliver = |id: &str, source: &str, actor: &str, digest: u8, result: &str| {
            let mut event = event("s");
            event.event_type = EventType::ToolCall;
            event.source = source.to_owned();
            event.payload = json!({
                "machine": "laptop", "event_id": id, "seq": digest, "actor": actor,
                "agent_id": format!("a-{digest}"), "result": result,
            });
            let capture = CaptureWrite {
                home: "p".to_owned(),
                event,
                session_id: "s".to_owned(),
                key: key(0, id),
                kind: Kind::ToolUse,
                main_turn: false,
                boundary: false,
                final_message: false,
                activity: None,
                fact: None,
                call: Some(call.to_owned()),
                copy: false,
                prompt: None,
            };
            let receipt = ReceiptKey {
                machine: "laptop",
                event_id: id,
                body_sha256: &[digest; 32],
                received_at: t0(),
            };
            let write = DeliveryWrite::Capture(Box::new(capture));
            record_delivery(&h.conn, &h.registry, 4, &receipt, &write).unwrap()
        };

        for (id, source, actor) in [
            ("import", "backfill", "subagent"),
            ("main", "backfill", "main"),
            ("live", "lifecycle", "subagent"),
        ] {
            let first = deliver(id, source, actor, 1, "same");
            assert!(matches!(first, Applied::Stored { .. }), "{id}: {first:?}");
        }
        let links: i64 = h
            .conn
            .query_row(
                "SELECT count(*) FROM events WHERE json_extract(payload, '$.linked_call_event') > 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(links, 3, "each stored event gained its link");
        for (id, source, actor, result, want) in [
            ("import", "backfill", "subagent", "same", Applied::Duplicate),
            (
                "import",
                "backfill",
                "subagent",
                "other",
                Applied::Collision,
            ),
            ("main", "backfill", "main", "same", Applied::Collision),
            ("live", "lifecycle", "subagent", "same", Applied::Collision),
        ] {
            let second = deliver(id, source, actor, 2, result);
            assert_eq!(second, want, "{id}, with the {result} result");
        }
    }

    /// A tool capture of `machine` linked to `call`, with the client time `secs`.
    fn tool_capture(h: &Harness, machine: &str, id: &str, secs: i64, call: &str) -> i64 {
        let Applied::Stored { event, .. } =
            h.deliver_as(machine, id, "s", secs, Kind::ToolUse, |c| {
                c.event.timestamp = t0() + Duration::seconds(secs);
                c.event.event_type = EventType::ToolCall;
                c.event.payload = json!({"machine": machine, "event_id": id, "seq": 1});
                c.call = Some(call.to_owned());
            })
        else {
            panic!("expected a stored tool event");
        };
        event
    }

    #[test]
    fn a_legacy_link_is_the_earliest_capture_whose_payload_keeps_no_link() {
        let h = Harness::new();
        let call = "aaaaaaaaaaaaaaaa";
        let call_row = call_record(&h, "mcp", call, "laptop");
        let other_row = call_record(&h, "mcp", "bbbbbbbbbbbbbbbb", "laptop");
        let late = tool_capture(&h, "laptop", "late", 30, call);
        let early = tool_capture(&h, "laptop", "early", 10, call);
        let kept = tool_capture(&h, "laptop", "kept", 5, call);
        let other = tool_capture(&h, "laptop", "other", 1, "bbbbbbbbbbbbbbbb");
        let foreign = tool_capture(&h, "desktop", "foreign", 2, call);
        let unlinked = tool_capture(&h, "laptop", "unlinked", 3, "cccccccccccccccc");
        // The captures written before the payload kept its link have none.
        h.conn
            .execute(
                "UPDATE events SET payload = json_remove(payload, '$.linked_call_event')
                  WHERE id IN (?1, ?2, ?3)",
                params![late, early, other],
            )
            .unwrap();

        let links = |rows: &[i64]| legacy_call_links(&h.conn, "laptop", rows).unwrap();
        let want = vec![(call_row, early)];
        assert_eq!(links(&[late]), want, "the earliest, not the one asked");
        assert_eq!(links(&[call_row]), want, "asked by the call");
        assert_eq!(links(&[late, early, call_row]), want, "each call once");
        assert_eq!(
            links(&[late, other]),
            vec![(call_row, early), (other_row, other)],
            "in call order"
        );
        assert_eq!(
            links(&[kept]),
            want,
            "a capture that keeps its link touches the call"
        );
        assert_eq!(links(&[foreign, unlinked]), [], "no call of this machine");
        assert_eq!(links(&[]), []);
        assert_eq!(
            legacy_call_links(&h.conn, "desktop", &[foreign]).unwrap(),
            [],
            "a call record of another machine"
        );
    }

    /// A dry run leaves every table as it was, the scope tree and the queue included, and a
    /// write of the same batch then commits exactly what the dry run showed.
    #[test]
    fn a_dry_run_leaves_every_table_as_it_was() {
        let h = Harness::new();
        h.deliver("live", "s", 100, Kind::Prompt, |c| {
            c.event.payload = json!({ "machine": "laptop", "seq": 1, "event_id": "live" });
        });
        let mut memory_event = event("s");
        memory_event.session_id = None;
        let items = vec![
            Keyed {
                event_id: "a".into(),
                body_sha256: [1; 32],
                write: DeliveryWrite::Capture(Box::new(CaptureWrite {
                    home: "new/home".into(),
                    event: event("s"),
                    session_id: "s".into(),
                    key: key(0, "a"),
                    kind: Kind::Stop,
                    main_turn: true,
                    boundary: false,
                    final_message: true,
                    activity: Some((
                        me_types::types::NewActivity {
                            session_id: "s".into(),
                            tool_name: "Bash".into(),
                            args_hash: "h".into(),
                            args: json!({}),
                            result_summary: None,
                            outcome_class: me_types::types::OutcomeClass::Success,
                            timestamp: t0(),
                            scope_id: 1,
                            machine: Some("laptop".into()),
                        },
                        300,
                    )),
                    fact: Some(vectorless("made")),
                    call: None,
                    copy: false,
                    prompt: None,
                })),
            },
            Keyed {
                event_id: "m".into(),
                body_sha256: [1; 32],
                write: DeliveryWrite::Memory(Box::new(MemoryWrite {
                    home: "other/home".into(),
                    event: memory_event,
                    fact: vectorless("remembered"),
                })),
            },
            Keyed {
                event_id: "late".into(),
                body_sha256: [1; 32],
                write: DeliveryWrite::Capture(Box::new(CaptureWrite {
                    key: key(200, "late"),
                    ..prompt_write("s", 200, "late")
                })),
            },
        ];
        let before = tables(&h.conn);
        let at = t0() + Duration::days(1);

        let dry = record_deliveries(
            &h.conn,
            &h.registry,
            4,
            "laptop",
            at,
            &items,
            &[0; 32],
            BatchMode::DryRun,
        )
        .unwrap();

        assert!(!dry.committed);
        assert_eq!(tables(&h.conn), before);
        assert!(matches!(dry.applied[2], Applied::LiveOverlap));
        let write = record_deliveries(
            &h.conn,
            &h.registry,
            4,
            "laptop",
            at,
            &items,
            &[0; 32],
            BatchMode::Write {
                preview: dry.preview,
            },
        )
        .unwrap();
        assert!(write.committed);
        assert_eq!(
            write.applied, dry.applied,
            "the same outcomes, row ids included"
        );
        assert_ne!(tables(&h.conn), before);
    }

    fn prompt_write(session: &str, secs: i64, id: &str) -> CaptureWrite {
        CaptureWrite {
            home: "p".to_owned(),
            event: event(session),
            session_id: session.to_owned(),
            key: key(secs, id),
            kind: Kind::Prompt,
            main_turn: true,
            boundary: false,
            final_message: false,
            activity: None,
            fact: None,
            call: None,
            copy: false,
            prompt: None,
        }
    }

    #[test]
    fn the_live_lookup_reads_the_session_index() {
        let conn = crate::test_util::setup_memory_db();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {LIVE_EVENTS}"))
            .unwrap()
            .query_map(["s", "laptop"], |r| r.get(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|step| step.contains("idx_events_session")),
            "{plan:?}"
        );
    }

    #[test]
    fn the_origin_lookup_reads_the_session_index() {
        let conn = crate::test_util::setup_memory_db();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {OTHER_IMPORTS}"))
            .unwrap()
            .query_map(["s", "laptop", "claude-mem"], |r| r.get(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|step| step.contains("idx_events_session")),
            "{plan:?}"
        );
    }

    #[test]
    fn the_call_lookup_reads_its_expression_index() {
        let conn = crate::test_util::setup_memory_db();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {LINKED_CALL}"))
            .unwrap()
            .query_map(["x", "laptop", "MemoryOp"], |r| r.get(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|step| step.contains("idx_events_mcp_call")),
            "{plan:?}"
        );
    }

    #[test]
    fn the_segment_memory_lookup_reads_the_source_event_index() {
        let conn = crate::test_util::setup_memory_db();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {SEGMENT_MEMORIES}"))
            .unwrap()
            .query_map(["[1]"], |r| r.get(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_facts_source_event")),
            "{plan:?}"
        );
        // The receipts are looked up by their event too: a scan would be paid once a segment.
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_lifecycle_receipts_event")),
            "{plan:?}"
        );
    }

    /// A stop as the engine writes it: its payload names the machine, the event, the key's
    /// sequence, the kind, the actor and the outcome, and the event is stamped with the client's
    /// time, so the uptake query can rebuild the order key.
    fn stop_as(actor: &'static str, outcome: &'static str) -> impl FnOnce(&mut CaptureWrite) {
        move |c| {
            c.event.timestamp = c.key.time;
            c.event.payload = json!({
                "machine": "laptop",
                "event_id": c.key.event_id,
                "seq": c.key.seq,
                "kind": "stop",
                "actor": actor,
                "outcome": outcome,
            });
            c.main_turn = actor == "main";
        }
    }

    fn held_injection(h: &Harness, secs: i64, id: &str, session: &str) {
        record_injection(
            &h.conn,
            &Injection {
                machine: "laptop".into(),
                event_id: id.into(),
                session_id: session.into(),
                source: None,
                project_key: None,
                start: key(secs, id),
                read_at: t0(),
                duration_ms: 1,
                settings: json!({}),
                candidates: json!([]),
                items: json!([]),
                block_bytes: 0,
                status: "memory: OK".into(),
            },
        )
        .unwrap();
    }

    /// How many of `facts` a read about to serve them learns are stale.
    fn stale(h: &Harness, facts: &[i64]) -> usize {
        injection_standing(&h.conn, "laptop", "e1", facts)
            .unwrap()
            .stale
    }

    /// Each way a memory can stop holding counts it as stale, once, and one that holds does not.
    #[test]
    fn a_standing_counts_the_facts_that_no_longer_hold() {
        let h = Harness::new();
        let kept = fact_of(&h.deliver("a", "s", 0, Kind::Stop, final_message("kept")));
        let changed = |id: &str, column: &str, value: String| {
            let fact = fact_of(&h.deliver(id, "s", 10, Kind::Stop, final_message(id)));
            h.conn
                .execute(
                    &format!("UPDATE facts SET {column} = ?1 WHERE id = ?2"),
                    params![value, fact],
                )
                .unwrap();
            fact
        };
        let day = TimeDelta::days(1);
        let forgotten = changed("b", "t_expired", Timestamp::now().to_rfc3339());
        let ended = changed("c", "t_invalid", t0().to_rfc3339());
        let future = changed("d", "t_valid", (Timestamp::now() + day).to_rfc3339());

        assert_eq!(stale(&h, &[]), 0);
        assert_eq!(stale(&h, &[kept, kept]), 0);
        for gone in [forgotten, ended, future, 9_999] {
            assert_eq!(stale(&h, &[kept, gone, gone]), 1, "{gone}");
        }
        assert_eq!(stale(&h, &[forgotten, ended, future, 9_999]), 4);
    }

    /// `(stop event ID, injection event ID)` of every uptake row, in stop order.
    fn uptake(h: &Harness) -> Vec<(String, Option<String>)> {
        let mut stmt = h
            .conn
            .prepare("SELECT stop_event_id, injection_event FROM recall_uptake ORDER BY stop_key")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect()
    }

    fn pair(stop: &str, injection: Option<&str>) -> (String, Option<String>) {
        (stop.to_owned(), injection.map(str::to_owned))
    }

    #[test]
    fn uptake_names_the_injection_below_each_completed_stop() {
        let h = Harness::new();
        held_injection(&h, 0, "i0", "s");
        held_injection(&h, 100, "i1", "s");
        held_injection(&h, 0, "other", "another-session");
        h.deliver("p", "s", 50, Kind::Stop, stop_as("main", "completed"));
        h.deliver("q", "s", 150, Kind::Stop, stop_as("main", "completed"));
        h.deliver(
            "sub",
            "s",
            160,
            Kind::Stop,
            stop_as("subagent", "completed"),
        );
        h.deliver("err", "s", 170, Kind::Stop, stop_as("main", "api_error"));
        assert!(uptake(&h).is_empty(), "the segment is still open");

        h.deliver("end", "s", 200, Kind::SessionEnd, |_| {});

        assert_eq!(
            uptake(&h),
            [pair("p", Some("i0")), pair("q", Some("i1"))],
            "one row per main-agent completed stop, naming the injection below it"
        );
    }

    #[test]
    fn uptake_names_no_injection_when_none_is_held() {
        let h = Harness::new();
        held_injection(&h, 100, "after", "s");
        h.deliver("p", "s", 50, Kind::Stop, stop_as("main", "completed"));
        h.deliver("end", "s", 60, Kind::SessionEnd, |_| {});
        assert_eq!(uptake(&h), [pair("p", None)]);
    }

    #[test]
    fn a_segment_ended_by_the_next_start_writes_its_uptake() {
        let h = Harness::new();
        held_injection(&h, 0, "i0", "s");
        h.deliver("p", "s", 50, Kind::Stop, stop_as("main", "completed"));
        h.deliver("next", "s", 100, Kind::SessionStart, |c| c.boundary = true);
        assert_eq!(uptake(&h), [pair("p", Some("i0"))]);
    }

    #[test]
    fn an_idle_end_writes_uptake_once() {
        let h = Harness::new();
        held_injection(&h, 0, "i0", "s");
        h.deliver("p", "s", 50, Kind::Stop, stop_as("main", "completed"));
        let later = t0() + Duration::days(1);
        assert_eq!(end_idle_segments(&h.conn, later, later).unwrap(), 1);
        assert_eq!(end_idle_segments(&h.conn, later, later).unwrap(), 0);
        assert_eq!(uptake(&h), [pair("p", Some("i0"))]);
    }

    #[test]
    fn a_late_completed_stop_gets_its_row_when_applied() {
        let h = Harness::new();
        held_injection(&h, 0, "i0", "s");
        h.deliver("p", "s", 50, Kind::Stop, stop_as("main", "completed"));
        h.deliver("end", "s", 200, Kind::SessionEnd, |_| {});
        assert_eq!(uptake(&h), [pair("p", Some("i0"))]);

        // A replayed parked event, keyed inside the ended segment.
        h.deliver("late", "s", 150, Kind::Stop, stop_as("main", "completed"));
        assert_eq!(
            uptake(&h),
            [pair("p", Some("i0")), pair("late", Some("i0"))],
            "the late stop is linked at once, and the first row is untouched"
        );
    }

    /// Three segments of one session, ended by the next start, by a gap and by the session's end,
    /// each with a stop on its first and on its last second.
    #[test]
    fn each_end_writes_the_rows_of_its_own_segment() {
        let h = Harness::new();
        let stop = |id: &str, secs: i64| {
            h.deliver(id, "s", secs, Kind::Stop, stop_as("main", "completed"));
        };
        let start = |id: &str, secs: i64| {
            h.deliver(id, "s", secs, Kind::SessionStart, |c| c.boundary = true);
        };
        held_injection(&h, -5, "i0", "s");
        start("a", 0);
        stop("a-first", 0);
        stop("a-last", 90);
        start("b", 100);
        let first = [pair("a-first", Some("i0")), pair("a-last", Some("i0"))];
        assert_eq!(uptake(&h), first, "ended by the next start");

        held_injection(&h, 95, "i1", "s");
        stop("b-first", 100);
        stop("b-last", 200);
        let gap = 200 + 100_000;
        h.deliver("c", "s", gap, Kind::Prompt, |_| {});
        let second = [pair("b-first", Some("i1")), pair("b-last", Some("i1"))];
        assert_eq!(uptake(&h), [&first[..], &second[..]].concat(), "by a gap");

        stop("c-first", gap);
        stop("c-last", gap + 50);
        h.deliver("d", "s", gap + 50, Kind::SessionEnd, |_| {});
        let third = [pair("c-first", Some("i1")), pair("c-last", Some("i1"))];
        assert_eq!(
            uptake(&h),
            [&first[..], &second[..], &third[..]].concat(),
            "by the session's end"
        );
    }

    /// A stop whose clock was behind: delivered inside the open segment, dated before its start,
    /// a day or within the same second. It is a late event, whose row is written when it arrives
    /// and is not written again when the segment ends.
    #[test]
    fn a_stop_dated_before_the_segment_it_arrives_in_has_one_row() {
        let h = Harness::new();
        held_injection(&h, 90, "i0", "s");
        h.deliver("m", "s", 100, Kind::Prompt, |_| {});
        h.deliver("a", "s", 100, Kind::Stop, stop_as("main", "completed"));
        h.deliver(
            "old",
            "s",
            -86_400,
            Kind::Stop,
            stop_as("main", "completed"),
        );
        let late = [pair("old", None), pair("a", Some("i0"))];
        assert_eq!(uptake(&h), late);
        h.deliver("z", "s", 150, Kind::Stop, stop_as("main", "completed"));
        h.deliver("end", "s", 200, Kind::SessionEnd, |_| {});
        assert_eq!(uptake(&h), [&late[..], &[pair("z", Some("i0"))]].concat());
    }

    /// A completed stop on the segment's last second, its time spelled with a `Z`, and one from a
    /// clock at the last second that four digits can name.
    #[test]
    fn a_stop_on_the_last_second_is_found_however_that_second_is_written() {
        let last = Timestamp::from_ymd_hms(9999, 12, 31, 23, 59, 59).unwrap();
        for secs in [5, (last - t0()).whole_seconds()] {
            let h = Harness::new();
            h.deliver("z", "s", secs, Kind::Stop, stop_as("main", "completed"));
            for form in ["+00:00", "Z"] {
                let sql = "UPDATE events SET timestamp = substr(timestamp, 1, 19) || ?1";
                h.conn.execute(sql, [form]).unwrap();
                h.conn.execute("DELETE FROM recall_uptake", []).unwrap();
                let segment = segment_bounds(&h.conn, 1).unwrap();
                let tx = h.conn.unchecked_transaction().unwrap();
                write_segment_uptake(&tx, "laptop", "s", (&segment.start, &segment.last), "now")
                    .unwrap();
                tx.commit().unwrap();
                assert_eq!(uptake(&h), [pair("z", None)], "{secs} s, {form}");
            }
        }
    }

    /// #1398: the payloads parsed when a segment ends are its own events', however long its
    /// session is.
    #[test]
    fn ending_a_segment_parses_no_other_segments_payloads() {
        use rusqlite::functions::{Context, FunctionFlags};
        use std::sync::{Arc, Mutex};

        let h = Harness::new();
        for segment in 0..20 {
            let secs = segment * 1_000;
            let id = format!("start-{segment}");
            h.deliver(&id, "s", secs, Kind::SessionStart, |c| {
                c.boundary = true;
                c.event.timestamp = c.key.time;
                c.event.payload =
                    json!({ "machine": "laptop", "event_id": id, "kind": "session_start" });
            });
            for n in 1..=5 {
                let id = format!("stop-{segment}-{n}");
                let stop = stop_as("main", "completed");
                h.deliver(&id, "s", secs + n, Kind::Stop, stop);
            }
        }

        // SQLite's two JSON functions, noting the event whose payload each call reads.
        let read = Arc::new(Mutex::new(BTreeSet::new()));
        let note = |context: &Context<'_>, read: &Mutex<BTreeSet<String>>| {
            let payload: Value = serde_json::from_str(&context.get::<String>(0)?).unwrap();
            let event = payload["event_id"].as_str().unwrap().to_owned();
            read.lock().unwrap().insert(event);
            rusqlite::Result::Ok(payload)
        };
        // The schema's checks and an index call them, so they must be both.
        let flags = FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS;
        let seen = Arc::clone(&read);
        h.conn
            .create_scalar_function("json_valid", 1, flags, move |c| {
                note(c, &seen).map(|_| true)
            })
            .unwrap();
        let seen = Arc::clone(&read);
        h.conn
            .create_scalar_function("json_extract", 2, flags, move |c| {
                let path = c.get::<String>(1)?;
                Ok(match &note(c, &seen)?[path.trim_start_matches("$.")] {
                    Value::String(text) => rusqlite::types::Value::Text(text.clone()),
                    Value::Number(n) => rusqlite::types::Value::Integer(n.as_i64().unwrap()),
                    _ => rusqlite::types::Value::Null,
                })
            })
            .unwrap();

        let later = t0() + Duration::days(1);
        assert_eq!(end_idle_segments(&h.conn, later, later).unwrap(), 1);
        assert_eq!(uptake(&h).len(), 100, "five rows for each segment");
        let mut own: BTreeSet<String> = (1..=5).map(|n| format!("stop-19-{n}")).collect();
        own.insert("start-19".to_owned());
        assert_eq!(*read.lock().unwrap(), own);
    }

    #[test]
    fn the_stop_lookup_reads_the_session_index() {
        let conn = crate::test_util::setup_memory_db();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {COMPLETED_STOPS}"))
            .unwrap();
        let unbound = vec![rusqlite::types::Null; stmt.parameter_count()];
        let plan: Vec<String> = stmt
            .query_map(rusqlite::params_from_iter(unbound), |r| r.get(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|step| step.contains("idx_events_session")),
            "{plan:?}"
        );
    }

    /// The payload the engine writes for `actor`'s event, beside its kind's `content`, stamped
    /// with the client's time so the order key can be rebuilt.
    fn as_engine(
        machine: &'static str,
        actor: &'static str,
        content: Value,
    ) -> impl FnOnce(&mut CaptureWrite) {
        move |c| {
            c.event.timestamp = c.key.time;
            let mut payload = json!({
                "machine": machine,
                "event_id": c.key.event_id,
                "seq": c.key.seq,
                "kind": c.kind.as_str(),
                "actor": actor,
            });
            if let (Some(payload), Value::Object(content)) = (payload.as_object_mut(), content) {
                payload.extend(content);
            }
            c.event.payload = payload;
            c.main_turn &= actor == "main";
        }
    }

    /// A main-agent event of `laptop` in session `session`, filed under `home`.
    fn event_in(
        h: &Harness,
        id: &str,
        session: &str,
        secs: i64,
        kind: Kind,
        home: &str,
    ) -> Applied {
        h.deliver(id, session, secs, kind, |c| {
            as_engine("laptop", "main", json!({}))(c);
            home.clone_into(&mut c.home);
        })
    }

    fn segment_ids(h: &Harness, session: &str) -> Vec<i64> {
        h.conn
            .prepare("SELECT id FROM lifecycle_segments WHERE session_id = ?1 ORDER BY number")
            .unwrap()
            .query_map([session], |r| r.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect()
    }

    fn scope(h: &Harness, path: &str) -> i64 {
        ScopeStore::new(&h.conn).ensure_path(path).unwrap()
    }

    /// The Homes `paths` name, as a segment's work lists them.
    fn homes_of(h: &Harness, paths: &[&str]) -> Vec<i64> {
        let mut homes: Vec<i64> = paths.iter().map(|path| scope(h, path)).collect();
        homes.sort_unstable();
        homes
    }

    /// The work of `segment`, read with its session's.
    fn work(h: &Harness, segment: i64) -> SegmentWork {
        let works = session_work(&h.conn, segment, &[segment]).unwrap();
        let [work] = works.as_slice() else {
            panic!("one segment listed: {works:?}");
        };
        work.clone()
    }

    /// #1397: a session's events are read once for all its segments: e rows for n segments.
    #[test]
    fn a_sessions_events_are_read_once_for_all_its_segments() {
        let h = Harness::new();
        for n in 0..5_i64 {
            for (step, kind) in [Kind::Prompt, Kind::ToolUse, Kind::Stop, Kind::SessionEnd]
                .into_iter()
                .enumerate()
            {
                let secs = n * 100 + i64::try_from(step).unwrap();
                event_in(&h, &format!("e{n}-{step}"), "s", secs, kind, "p");
            }
        }
        let segments = segment_ids(&h, "s");
        assert_eq!(segments.len(), 5);
        let read = Cell::new(0);
        let works = session_work_by(&h.conn, segments[0], &segments, |row| {
            read.set(read.get() + 1);
            rebuilt_key(row)
        })
        .unwrap();
        assert_eq!(
            read.get(),
            20,
            "each of the 20 events once, not once a segment"
        );
        assert_eq!(
            works.iter().map(|work| work.segment).collect::<Vec<_>>(),
            segments
        );
        for (work, &segment) in works.iter().zip(&segments) {
            assert_eq!(work, &self::work(&h, segment), "the same answer alone");
            assert_eq!(work.homes, homes_of(&h, &["p"]));
        }
    }

    /// #1397: a run takes exactly the segments it listed: one marked since is still read, and
    /// one of the session that it did not list is not.
    #[test]
    fn a_session_read_takes_the_listed_segments_alone() {
        let h = Harness::new();
        for n in 0..3_i64 {
            event_in(&h, &format!("p{n}"), "s", n * 100, Kind::Prompt, "p");
            event_in(
                &h,
                &format!("end{n}"),
                "s",
                n * 100 + 10,
                Kind::SessionEnd,
                "p",
            );
        }
        let segments = segment_ids(&h, "s");
        let listed = &segments[..2];
        h.conn
            .execute(
                "UPDATE lifecycle_segments SET dreamt_at = ?1 WHERE id = ?2",
                params![text(t0()), segments[1]],
            )
            .unwrap();

        let works = session_work(&h.conn, segments[0], listed).unwrap();

        assert_eq!(
            works.iter().map(|work| work.segment).collect::<Vec<_>>(),
            listed
        );
        // Asked by any of its segments, the session answers the same.
        assert_eq!(session_work(&h.conn, segments[2], listed).unwrap(), works);
    }

    #[test]
    fn the_session_reads_use_their_indexes() {
        let h = Harness::new();
        let plan = |sql: &str| -> String {
            h.conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(params!["s", "laptop", "[1]"], |r| r.get::<_, String>(3))
                .unwrap()
                .map(std::result::Result::unwrap)
                .collect::<Vec<_>>()
                .join("; ")
        };
        let events = h
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {SEGMENT_EVENTS}"))
            .unwrap()
            .query_map(params!["s", "laptop"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect::<Vec<_>>()
            .join("; ");
        assert!(events.contains("idx_events_session"), "{events}");
        let segments = plan(SESSION_SEGMENTS);
        assert!(segments.contains("SEARCH lifecycle_segments"), "{segments}");
    }

    /// #1397: the answers of two segments of one session, pinned before their read changes: each
    /// keeps its own start, Homes and verdict, a late event and another machine's included.
    #[test]
    fn the_segments_of_a_session_keep_their_own_work() {
        let h = Harness::new();
        event_in(&h, "a", "s", 0, Kind::Prompt, "p");
        event_in(&h, "end1", "s", 10, Kind::SessionEnd, "p");
        event_in(&h, "c", "s", 40, Kind::Prompt, "next");
        h.deliver("err", "s", 50, Kind::Stop, stop_as("main", "api_error"));
        event_in(&h, "end2", "s", 60, Kind::SessionEnd, "next");
        // The same session ID on another machine, and a late event inside the first bounds.
        h.deliver_as("desktop", "b", "s", 5, Kind::Prompt, |c| {
            as_engine("desktop", "main", json!({}))(c);
            "desktop".clone_into(&mut c.home);
        });
        event_in(&h, "late", "s", 5, Kind::Prompt, "late");
        // A third segment: a queued memory, and a completed stop with its message.
        let queued = fact_of(&h.deliver("m", "s", 100, Kind::Stop, |c| {
            stop_as("main", "completed")(c);
            c.event.payload["message"] = json!("done");
            c.fact = Some(vectorless("queued"));
        }));
        event_in(&h, "end3", "s", 110, Kind::SessionEnd, "p");
        let segments = segment_ids(&h, "s");
        let (theirs, ours): (Vec<i64>, Vec<i64>) = segments
            .iter()
            .copied()
            .partition(|&id| work(&h, id).homes == homes_of(&h, &["desktop"]));
        assert_eq!(ours.len(), 3, "three segments on the laptop: {segments:?}");
        // The other machine's segment of the same session ID has its own event alone.
        let [desktop] = theirs.as_slice() else {
            panic!("one segment on the desktop: {segments:?}");
        };
        assert_eq!(
            work(&h, *desktop),
            SegmentWork {
                segment: *desktop,
                start: key(5, "b").to_text(),
                homes: homes_of(&h, &["desktop"]),
                waiting: false,
                no_summary: Some(NoSummary::WentOn),
            }
        );
        assert!(queued > 0);
        assert_eq!(
            work(&h, ours[2]),
            SegmentWork {
                segment: ours[2],
                start: key(100, "m").to_text(),
                homes: homes_of(&h, &["p"]),
                // Its memory waits for a vector; a completed stop with its message is a summary.
                waiting: true,
                no_summary: None,
            }
        );
        // Read together, the listed segments answer as each does alone.
        let together = session_work(&h.conn, ours[0], &segments).unwrap();
        assert_eq!(
            together,
            ours.iter().map(|&id| work(&h, id)).collect::<Vec<_>>()
        );

        assert_eq!(
            work(&h, ours[0]),
            SegmentWork {
                segment: ours[0],
                start: key(0, "a").to_text(),
                homes: homes_of(&h, &["p", "late"]),
                waiting: false,
                no_summary: Some(NoSummary::WentOn),
            }
        );
        assert_eq!(
            work(&h, ours[1]),
            SegmentWork {
                segment: ours[1],
                start: key(40, "c").to_text(),
                // The stop was delivered under the harness's default Home.
                homes: homes_of(&h, &["p", "next"]),
                waiting: false,
                no_summary: Some(NoSummary::Error),
            }
        );
    }

    #[test]
    fn only_ended_unmarked_segments_are_pending() {
        let h = Harness::new();
        event_in(&h, "open", "open", 0, Kind::Prompt, "p");
        for session in ["first", "marked", "second"] {
            event_in(&h, session, session, 0, Kind::Prompt, "p");
            let end = format!("{session}-end");
            event_in(&h, &end, session, 10, Kind::SessionEnd, "p");
        }
        h.conn
            .execute(
                "UPDATE lifecycle_segments SET dreamt_at = ?1 WHERE session_id = 'marked'",
                params![text(t0())],
            )
            .unwrap();

        let pending = pending_segments(&h.conn).unwrap();

        assert_eq!(
            pending,
            [segment_ids(&h, "first")[0], segment_ids(&h, "second")[0]]
        );
    }

    /// A `remember` of `call` as the MCP tool writes it: the call record, then the memory that
    /// names it, both filed under `home`, the memory queued for its vector. Returns the memory.
    fn remember(h: &Harness, call: &str, home: &str) -> i64 {
        let home = scope(h, home);
        let mut record = event("");
        record.event_type = EventType::MemoryOp;
        record.source = "mcp".into();
        record.session_id = None;
        record.scope_id = home;
        record.payload = json!({ "call": call, "tool": "remember", "machine": "laptop" });
        let record = EventStore::new(&h.conn, &h.registry)
            .insert(&record)
            .unwrap();
        let mut fact = vectorless("remembered");
        fact.scope_id = home;
        fact.source_event_id = Some(record);
        embed_queue::insert_deferred(&h.conn, &fact, 4, t0()).unwrap()
    }

    /// An ended segment of session `s` under `p` whose one tool capture names `call`.
    fn session_that_remembered(h: &Harness, call: &str) -> i64 {
        h.deliver("tool", "s", 10, Kind::ToolUse, |c| {
            as_engine("laptop", "main", json!({}))(c);
            c.event.event_type = EventType::ToolCall;
            c.call = Some(call.to_owned());
        });
        event_in(h, "end", "s", 20, Kind::SessionEnd, "p");
        segment_ids(h, "s")[0]
    }

    #[test]
    fn a_remember_at_user_level_gives_the_segment_two_homes() {
        let h = Harness::new();
        let memory = remember(&h, "aaaaaaaaaaaaaaaa", "u");
        let segment = session_that_remembered(&h, "aaaaaaaaaaaaaaaa");

        assert_eq!(work(&h, segment).homes, homes_of(&h, &["p", "u"]));

        // The memory's scope now, not the one it was made in: `set_level` moves it.
        h.conn
            .execute(
                "UPDATE facts SET scope_id = ?1 WHERE id = ?2",
                params![scope(&h, "moved"), memory],
            )
            .unwrap();
        assert_eq!(work(&h, segment).homes, homes_of(&h, &["p", "moved"]));
    }

    #[test]
    fn a_remember_linked_by_its_receipt_alone_is_found() {
        let h = Harness::new();
        remember(&h, "aaaaaaaaaaaaaaaa", "u");
        let segment = session_that_remembered(&h, "aaaaaaaaaaaaaaaa");
        // A capture written before the payload kept its link.
        let removed = h
            .conn
            .execute(
                "UPDATE events SET payload = json_remove(payload, '$.linked_call_event')
                  WHERE json_extract(payload, '$.linked_call_event') IS NOT NULL",
                [],
            )
            .unwrap();
        assert_eq!(removed, 1, "the payload held the link");

        let work = work(&h, segment);

        assert_eq!(work.homes, homes_of(&h, &["p", "u"]));
        assert!(work.waiting, "the memory is one of the segment's");
    }

    #[test]
    fn a_segment_without_a_memory_keeps_its_events_home() {
        let h = Harness::new();
        event_in(&h, "a", "s", 10, Kind::Prompt, "p");
        event_in(&h, "end", "s", 30, Kind::SessionEnd, "p");
        let segment = segment_ids(&h, "s")[0];
        // Another machine's events of the session and the session's next segment are not its own.
        h.deliver_as("desktop", "b", "s", 20, Kind::Prompt, |c| {
            as_engine("desktop", "main", json!({}))(c);
            "desktop".clone_into(&mut c.home);
        });
        event_in(&h, "c", "s", 40, Kind::Prompt, "next");
        // A forgotten memory gives no Home and does not wait, wherever it was moved.
        let forgotten = fact_of(&h.deliver("d", "s", 15, Kind::Stop, |c| {
            as_engine("laptop", "main", json!({}))(c);
            c.fact = Some(vectorless("forgotten"));
        }));
        h.conn
            .execute(
                "UPDATE facts SET scope_id = ?1, t_expired = ?2 WHERE id = ?3",
                params![scope(&h, "gone"), text(t0()), forgotten],
            )
            .unwrap();

        let before = work(&h, segment);
        assert_eq!(before.segment, segment);
        assert_eq!(before.homes, homes_of(&h, &["p"]));
        assert!(!before.waiting);

        // A late event inside the bounds is its own, and so is that event's Home.
        event_in(&h, "late", "s", 25, Kind::Prompt, "late");
        assert_eq!(work(&h, segment).homes, homes_of(&h, &["p", "late"]));
        assert!(matches!(
            session_work(&h.conn, 9_999, &[9_999]),
            Err(MemoryError::NotFound(_))
        ));
    }

    #[test]
    fn a_queued_memory_makes_its_segment_wait() {
        let h = Harness::new();
        let ended_with_memory = |session: &str| {
            let memory = fact_of(&h.deliver(session, session, 10, Kind::Stop, |c| {
                as_engine("laptop", "main", json!({}))(c);
                c.fact = Some(vectorless(session));
            }));
            event_in(
                &h,
                &format!("{session}-end"),
                session,
                20,
                Kind::SessionEnd,
                "p",
            );
            (segment_ids(&h, session)[0], memory)
        };
        let (first, embedded) = ended_with_memory("first");
        let (second, refused) = ended_with_memory("second");
        assert!(work(&h, first).waiting && work(&h, second).waiting);

        let identity = EmbeddingFingerprint::new("test-model", "test", 4);
        embed_queue::complete(&h.conn, embedded, &[0.5; 4], &identity, 4, t0()).unwrap();
        assert!(!work(&h, first).waiting, "released by its vector");
        assert!(work(&h, second).waiting, "its own memory still waits");

        let fail = |failure| {
            embed_queue::record_failure(&h.conn, refused, "no", failure, t0()).unwrap();
        };
        fail(EmbeddingFailure::Retry {
            at: t0(),
            answered: true,
        });
        assert!(work(&h, second).waiting, "a retry still waits");
        fail(EmbeddingFailure::Fail);
        assert!(!work(&h, second).waiting, "a refused memory holds nothing");
    }

    /// One delivery of a table row: the client second, the kind, the actor and the content the
    /// engine puts in the payload.
    type Turn = (i64, Kind, &'static str, Value);

    #[test]
    fn a_segment_without_a_summary() {
        let start = |secs| (secs, Kind::SessionStart, "main", json!({}));
        let prompt = |secs| (secs, Kind::Prompt, "main", json!({}));
        let tool = |secs, actor| (secs, Kind::ToolUse, actor, json!({ "outcome": "success" }));
        let stop = |secs, outcome: &str, message: Value| {
            let content = json!({ "outcome": outcome, "message": message });
            (secs, Kind::Stop, "main", content)
        };
        let done = |secs| stop(secs, "completed", json!("done"));
        let compact = |secs| (secs, Kind::Compact, "main", json!({ "summary": "so far" }));
        let end = |secs| (secs, Kind::SessionEnd, "main", json!({}));
        let (went_on, error) = (Some(NoSummary::WentOn), Some(NoSummary::Error));
        let cases: Vec<(&str, Vec<Turn>, Option<NoSummary>)> = vec![
            (
                "final message last, delivered before an earlier prompt",
                vec![prompt(5), done(20), prompt(10)],
                None,
            ),
            ("prompt after it", vec![done(10), prompt(20)], went_on),
            (
                "tool call after it",
                vec![done(10), tool(20, "main")],
                went_on,
            ),
            (
                "api_error last",
                vec![
                    done(10),
                    prompt(15),
                    stop(20, "api_error", json!("overloaded")),
                ],
                error,
            ),
            (
                "an empty completed stop last",
                vec![done(10), stop(20, "completed", json!(""))],
                went_on,
            ),
            (
                "an empty completed stop last, with no message at all",
                vec![done(10), stop(20, "completed", Value::Null)],
                went_on,
            ),
            ("a compact last", vec![prompt(10), compact(20)], None),
            (
                "a subagent's tool call after it",
                vec![done(10), tool(20, "subagent")],
                None,
            ),
            ("a session end after it", vec![done(10), end(20)], None),
            (
                "a late final message",
                vec![prompt(10), end(30), done(20)],
                None,
            ),
            ("only a session start", vec![start(10)], None),
        ];

        for (name, turns, expected) in cases {
            let h = Harness::new();
            for (at, (secs, kind, actor, content)) in turns.into_iter().enumerate() {
                h.deliver(&format!("e{at}"), "s", secs, kind, |c| {
                    as_engine("laptop", actor, content)(c);
                });
            }
            let segment = segment_ids(&h, "s")[0];
            assert_eq!(work(&h, segment).no_summary, expected, "{name}");
        }
    }
}
