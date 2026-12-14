//! The neutral lifecycle core (#1025, ADR-0020 §2, §5, §6): apply one neutral record under the
//! capture contract (redact, then cut tool I/O to 512 bytes, stub sensitive paths), and let the
//! store commit it with its receipt in one transaction.
//!
//! The core knows no tool by name and no harness field by name: an adapter hands it a
//! [`NeutralRecord`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use serde_json::{Map, Value, json};

use crate::error::{ConflictError, MemoryError, Result, StorageError};
use crate::limits::{LIFECYCLE_BODY_BYTES, MAX_PAYLOAD_BYTES};
use crate::redact;
use crate::types::lifecycle::{
    Actor, Applied, BodyFault, CaptureWrite, Content, Delivery, DeliveryWrite, IDLE, Injection,
    Kind, NeutralRecord, OrderKey, ParseClass, Recorded, StopOutcome, TASK_NOTIFICATION,
    ToolOutcome,
};
use crate::types::{EventType, FactType, NewActivity, NewEvent, NewFact, OutcomeClass};

use super::activity::args_hash;
use super::embed_queue::open_status_connection;
use super::{MemoryEngine, spawn_join_err};

/// The longest session ID, in bytes.
const MAX_SESSION_ID_BYTES: usize = 256;

/// Which row [`MemoryEngine::record_injection_or`] chose under the store's write lock: unknown
/// until `serve` runs, then the first row or the otherwise row. Still unknown after a write means
/// `serve` was never asked because a served fact no longer held: the otherwise row was written.
const CHOSE_UNKNOWN: u8 = 0;
const CHOSE_FIRST: u8 = 1;
const CHOSE_OTHERWISE: u8 = 2;

/// What Claude Code writes a prompt for when one of its own background tasks finishes (#1171). Its
/// spelling is undocumented (ADR-0020 §11, pinned by `a_task_notification_is_not_a_capture`), and it
/// is the only marker the live hook can see: the hook input carries nothing else.
const TASK_NOTIFICATION_MARKER: &str = "<task-notification>";

/// The start sources that begin a new run (ADR-0020 §5, rule 2).
const BOUNDARY_SOURCES: [&str; 4] = ["startup", "resume", "clear", "fork"];

/// How one capture is redacted and labelled: the author's denylist its content loses (live
/// capture and imports alike, #1121; empty for signatures only), and where the event came from.
pub(super) struct Capture<'a> {
    pub(super) denylist: &'a [String],
    pub(super) origin: Origin<'a>,
}

/// Where a captured event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin<'a> {
    /// `POST /lifecycle/events`.
    Live,
    /// An uploaded copy of the harness's own record (#1026): labelled `backfill`, so it never
    /// counts as live, and its memory dated by the event (ADR-0009 D2).
    Backfill,
    /// A plugin store's copy (#1117), labelled with the store's kind.
    Copy(&'a str),
}

impl<'a> Origin<'a> {
    /// The event's `source`.
    pub(super) const fn source(self) -> &'a str {
        match self {
            Self::Live => "lifecycle",
            Self::Backfill => "backfill",
            Self::Copy(kind) => kind,
        }
    }
    /// The event's `origin_node_id`.
    pub(super) const fn node(self) -> &'static str {
        match self {
            Self::Live => "lifecycle",
            Self::Backfill | Self::Copy(_) => "backfill",
        }
    }
}

/// What one delivery comes to before the store sees it.
pub(super) enum Plan {
    /// The engine cannot apply it: the store only says whether the key is held.
    Refuse(&'static str),
    /// The capture contract does not keep it (#1171): the store counts one skip under this reason
    /// and holds no key.
    Skip(&'static str),
    /// Write this, with the secrets it lost and the stubs it made.
    Write {
        write: DeliveryWrite,
        found: u64,
        stubbed: u64,
    },
}

impl MemoryEngine {
    /// Apply one neutral lifecycle record under the capture contract, and commit it with its
    /// receipt in one transaction: ADR-0020 §5's delivery, which the route acknowledges only
    /// after this returns.
    ///
    /// The `(machine, event ID)` key is read first. A held key answers
    /// [`Recorded::Duplicate`] (the same body) or [`Recorded::Collision`] (another) and writes
    /// nothing, whatever `body` holds. Otherwise:
    ///
    /// - a body that did not parse ([`BodyFault::Parse`]) is held as metadata only
    ///   ([`Recorded::Quarantined`]);
    /// - a body the adapter cannot map ([`BodyFault::Unmappable`]), an identifier holding a
    ///   machine token, or a record off the engine's invariants (a session ID of 0 or over 256
    ///   bytes, an empty compaction summary, a tool name over the 1 MiB write limit, a delivery or
    ///   a text over [`LIFECYCLE_BODY_BYTES`]) is [`Recorded::Refused`], and leaves no key;
    /// - a record is redacted (every signature rule, and the author `denylist` on every content
    ///   member, never on an identifier: `&[]` applies signatures only), bounded and stored: its
    ///   event, the activity of a tool call the adapter did not ignore, the memory a main final
    ///   message or compaction summary becomes (queued for its vector, so capture succeeds with
    ///   the embedder down; skipped when a tombstone blocks its text), and its session's segment
    ///   step.
    ///
    /// Prompts, final messages and summaries are kept in full after redaction: the body limit
    /// of the route is the one size bound. Tool inputs and results are cut to 512 bytes, and a
    /// call that touches a sensitive path is a stub.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine; `Conflict(Redaction)` for a text that does
    /// not settle; `Storage(Unavailable)` when the store cannot take the write now and the same
    /// call can work later; any other storage failure. Nothing is written on any error.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord, Recorded};
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// let now = memory_engine::types::Timestamp::now();
    /// let delivery = Delivery {
    ///     machine: "laptop".into(),
    ///     event_id: "e1".into(),
    ///     time: now,
    ///     seq: 1,
    ///     harness: "claude-code".into(),
    ///     client_version: "1.0.0".into(),
    ///     body_sha256: [0; 32],
    ///     body_size: 42,
    ///     received_at: now,
    ///     home: "user:alice/project:demo".into(),
    ///     provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    /// };
    /// let record = NeutralRecord {
    ///     session_id: "s1".into(),
    ///     actor: Actor::Main,
    ///     cwd: None,
    ///     harness_version: None,
    ///     content: Content::Prompt { text: Some("hello".into()) },
    /// };
    /// assert_eq!(
    ///     engine.record_lifecycle_event(&delivery, Ok(record.clone()), &[]).await?,
    ///     Recorded::Stored { fact: None }
    /// );
    /// assert_eq!(
    ///     engine.record_lifecycle_event(&delivery, Ok(record), &[]).await?,
    ///     Recorded::Duplicate
    /// );
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn record_lifecycle_event(
        &self,
        delivery: &Delivery,
        body: std::result::Result<NeutralRecord, BodyFault>,
        denylist: &[String],
    ) -> Result<Recorded> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let plan = plan(delivery, body, denylist).await?;
        let (write, refusal, found, stubbed) = match plan {
            Plan::Refuse(reason) => (DeliveryWrite::Check, Some(reason), 0, 0),
            Plan::Skip(reason) => (DeliveryWrite::Skip(reason), None, 0, 0),
            Plan::Write {
                write,
                found,
                stubbed,
            } => (write, None, found, stubbed),
        };
        let applied = self
            .storage
            .record_delivery(
                &delivery.machine,
                &delivery.event_id,
                &delivery.body_sha256,
                delivery.received_at,
                write,
            )
            .await?;
        match (applied, refusal) {
            (Applied::Absent, Some(reason)) => Ok(Recorded::Refused(reason)),
            (Applied::Skipped(reason), _) => Ok(Recorded::Skipped(reason)),
            (Applied::Duplicate, _) => Ok(Recorded::Duplicate),
            (Applied::Collision, _) => Ok(Recorded::Collision),
            (Applied::Quarantined, _) => Ok(Recorded::Quarantined),
            (Applied::Stored { fact, chain, .. }, _) => {
                me_index::insert_scope_chain(&self.scope_tree, chain);
                if fact.is_some() {
                    self.embed_work.notify_one();
                }
                self.tally(found, stubbed).await;
                Ok(Recorded::Stored { fact })
            }
            (Applied::Absent, None) => Err(MemoryError::Internal(
                "the store found no key for a write it was asked to make".into(),
            )),
            (Applied::LiveOverlap | Applied::Superseded, _) => Err(MemoryError::Internal(
                "the store answered a live delivery as a batch's overlap".into(),
            )),
        }
    }

    /// End, as idle, every open segment whose session the server has heard nothing of for 30
    /// minutes before `now` (ADR-0020 §5, rule 4): the only rule that reads the server's clock,
    /// and it compares it with the server's own times of receipt. Returns how many segments
    /// ended; a second call ends none of them again.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine; `MemoryError::Storage` on a write
    /// failure, `Unavailable` when the same call can work later.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// assert_eq!(engine.end_idle_segments(memory_engine::types::Timestamp::now()).await?, 0);
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn end_idle_segments(&self, now: crate::types::Timestamp) -> Result<usize> {
        self.ensure_open()?;
        self.ensure_writable()?;
        self.storage.end_idle_segments(now - IDLE, now).await
    }

    /// Record what a session-start read served (ADR-0020 section 9). The first read of
    /// `(machine, event_id)` writes the row and a later one writes nothing: `Ok(true)` when it was
    /// written, `Ok(false)` when the key was held.
    ///
    /// The row is redacted like every other write: `status`, `source` and `project_key` take the
    /// signature rules, and so does every leaf of the `settings`, `candidates` and `items` JSON,
    /// with `denylist` — the author's, as lifecycle captures take it — applied on top of both: a
    /// non-empty list replaces each of its literals with `[REDACTED:denylist]` in the row it
    /// stores, not only in what the signature rules catch. The found counts join the engine's
    /// totals.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine; `MemoryError::Conflict` when the session ID
    /// is not 1 to 256 bytes or the machine, the event ID or the session ID holds a machine token, or redaction does not settle
    /// (nothing is written); `MemoryError::Storage` on a write failure, `Unavailable` when the
    /// same call can work later.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::lifecycle::{Injection, OrderKey};
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// let now = memory_engine::types::Timestamp::now();
    /// let injection = Injection {
    ///     machine: "laptop".into(),
    ///     event_id: "e1".into(),
    ///     session_id: "s1".into(),
    ///     source: Some("startup".into()),
    ///     project_key: None,
    ///     start: OrderKey {
    ///         time: now,
    ///         seq: 1,
    ///         event_id: "e1".into(),
    ///     },
    ///     read_at: now,
    ///     duration_ms: 3,
    ///     settings: serde_json::json!({}),
    ///     candidates: serde_json::json!([]),
    ///     items: serde_json::json!([]),
    ///     block_bytes: 0,
    ///     status: "memory: OK".into(),
    /// };
    ///
    /// assert!(engine.record_injection(&injection, &[]).await?);
    /// assert!(!engine.record_injection(&injection, &[]).await?);
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn record_injection(
        &self,
        injection: &Injection,
        denylist: &[String],
    ) -> Result<bool> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let (row, found) = prepare_injection(injection, denylist)?;
        let written = self.storage.record_injection(&row).await?;
        if written {
            self.tally(found, 0).await;
        }
        Ok(written)
    }

    /// [`record_injection`](Self::record_injection) with the row decided under the store's write
    /// lock: once it is held, every fact of `facts` must still be unexpired and valid; then
    /// `serve` is called, and `true` writes `injection`, `false` `otherwise`. A fact that no longer
    /// holds writes `otherwise` without asking `serve`: that check, under the lock the forget and
    /// supersede writers also take, is the read's linearization point (#1237). Both rows are
    /// checked and redacted first. The session-start route uses it so that the row matches what
    /// it answered when its deadline passed while it waited for the lock, and so that it never
    /// serves a memory that went stale during the read. `locked` runs once under the store's
    /// write lock, after the decision, and its answer is recorded as the written row's
    /// `settings.ended_ms.lock`, in milliseconds, when the settings have that shape (see
    /// `Otherwise::locked`).
    ///
    /// # Errors
    ///
    /// As [`record_injection`](Self::record_injection), for either row.
    ///
    /// # Examples
    ///
    /// `serve` answers under the store's write lock: `true` writes `injection`, `false` writes
    /// `otherwise`, and only the written row's findings are counted.
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::lifecycle::{Injection, OrderKey};
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let db = dir.path().join("memory.db");
    /// let mut engine = memory_engine::MemoryEngine::builder(4).path(&db).build()?;
    /// let now = memory_engine::types::Timestamp::now();
    /// let row = |event_id: &str, status: &str, items: serde_json::Value| Injection {
    ///     machine: "laptop".into(),
    ///     event_id: event_id.into(),
    ///     session_id: "s1".into(),
    ///     source: None,
    ///     project_key: None,
    ///     start: OrderKey {
    ///         time: now,
    ///         seq: 1,
    ///         event_id: event_id.into(),
    ///     },
    ///     read_at: now,
    ///     duration_ms: 3,
    ///     settings: serde_json::json!({}),
    ///     candidates: serde_json::json!([]),
    ///     items,
    ///     block_bytes: 0,
    ///     status: status.into(),
    /// };
    /// let served = row("e1", "memory: OK", serde_json::json!([]));
    /// // What a read that gave up on its deadline logs: its item holds the denylisted literal.
    /// let late = row(
    ///     "e1",
    ///     "memory: degraded (context timed out)",
    ///     serde_json::json!(["acme-host"]),
    /// );
    /// let denylist = ["acme-host".to_owned()];
    ///
    /// // The read was served: `served` is written, and the declined row's finding is not counted.
    /// assert!(engine
    ///     .record_injection_or(&served, &late, Box::new(|| true), Box::new(|| 0), &[], &denylist)
    ///     .await?);
    /// // A second read gave up at its deadline: `late2` is written, its finding counted.
    /// let served2 = row("e2", "memory: OK", serde_json::json!([]));
    /// let late2 = row(
    ///     "e2",
    ///     "memory: degraded (context timed out)",
    ///     serde_json::json!(["acme-host"]),
    /// );
    /// assert!(engine
    ///     .record_injection_or(&served2, &late2, Box::new(|| false), Box::new(|| 0), &[], &denylist)
    ///     .await?);
    /// // A held key writes nothing, whichever row `serve` picks.
    /// assert!(!engine
    ///     .record_injection_or(&served, &late, Box::new(|| false), Box::new(|| 0), &[], &denylist)
    ///     .await?);
    /// engine.close().await?;
    /// assert_eq!(memory_engine::read_redaction_counts(&db)?.redacted, 1);
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn record_injection_or(
        &self,
        injection: &Injection,
        otherwise: &Injection,
        serve: Box<dyn FnOnce() -> bool + Send>,
        locked: Box<dyn FnOnce() -> u64 + Send>,
        facts: &[i64],
        denylist: &[String],
    ) -> Result<bool> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let (row, found) = prepare_injection(injection, denylist)?;
        let (other, other_found) = prepare_injection(otherwise, denylist)?;
        // `serve` runs under the store's write lock and decides which row is written; record its
        // answer so the redaction total is the written row's, never the declined row's.
        let chosen = Arc::new(AtomicU8::new(CHOSE_UNKNOWN));
        let decided = Arc::clone(&chosen);
        let serve = Box::new(move || {
            let answer = serve();
            decided.store(
                if answer { CHOSE_FIRST } else { CHOSE_OTHERWISE },
                Ordering::SeqCst,
            );
            answer
        });
        let written = self
            .storage
            .record_injection_or(
                &row,
                me_storage::lifecycle::Otherwise {
                    row: other,
                    serve,
                    locked,
                    facts: facts.to_vec(),
                },
            )
            .await?;
        if written {
            let found = match chosen.load(Ordering::SeqCst) {
                CHOSE_FIRST => found,
                // Neither chosen: a served memory went stale, which the store logged.
                _ => other_found,
            };
            self.tally(found, 0).await;
        }
        Ok(written)
    }

    /// Whether the session start `(machine, event_id)` already has an injection row.
    ///
    /// # Errors
    ///
    /// `MemoryError::Storage` on a read failure.
    pub async fn injection_held(&self, machine: &str, event_id: &str) -> Result<bool> {
        self.ensure_open()?;
        self.storage.injection_held(machine, event_id).await
    }
}

/// The identifier rules of one injection (ADR-0020 §6): the session ID is 1 to 256 bytes and no
/// machine token appears in the machine, the event ID or the session ID.
///
/// `prepare_injection` applies them to every row it writes; the session-start route also runs
/// them before it starts a read, so a malformed identifier is refused whatever the store is
/// doing and however slow retrieval would be.
///
/// # Errors
///
/// `MemoryError::Conflict(ConflictError::PolicyParameter)` naming the rule that failed.
///
/// # Examples
///
/// ```
/// use memory_engine::check_injection_identifiers;
///
/// assert!(check_injection_identifiers("laptop", "e1", "session").is_ok());
/// assert!(check_injection_identifiers("laptop", "e1", &"s".repeat(257)).is_err());
/// ```
pub fn check_injection_identifiers(machine: &str, event_id: &str, session_id: &str) -> Result<()> {
    let refused = |what: &str| {
        MemoryError::Conflict(ConflictError::PolicyParameter(format!(
            "the injection is refused: {what}"
        )))
    };
    if session_id.is_empty() || session_id.len() > MAX_SESSION_ID_BYTES {
        return Err(refused("the session ID is not 1 to 256 bytes"));
    }
    if [event_id, session_id, machine]
        .into_iter()
        .any(holds_a_token)
    {
        return Err(refused("an identifier holds a machine token"));
    }
    Ok(())
}

/// The identifier rules and the redaction of one injection row (ADR-0020 sections 6 and 9): the
/// row to store and how many secrets redaction removed. `denylist` is the author's, as lifecycle
/// captures take it.
fn prepare_injection(injection: &Injection, denylist: &[String]) -> Result<(Injection, u64)> {
    check_injection_identifiers(
        &injection.machine,
        &injection.event_id,
        &injection.session_id,
    )?;
    let mut row = injection.clone();
    let mut found = 0;
    let mut text = |value: &mut String| -> Result<()> {
        let (clean, n) = redact::scrub_with(value, denylist)?;
        *value = clean;
        found += n;
        Ok(())
    };
    text(&mut row.status)?;
    for value in [&mut row.source, &mut row.project_key]
        .into_iter()
        .flatten()
    {
        text(value)?;
    }
    for value in [&mut row.settings, &mut row.candidates, &mut row.items] {
        found += redact::scrub_json(value, denylist)?;
    }
    Ok((row, found))
}

/// The number of quarantine records the store holds (ADR-0020 §3).
///
/// A quarantine record is a delivery whose body did not parse. The count is read through one
/// read-only connection, like [`read_redaction_counts`](crate::read_redaction_counts): no
/// engine, no store lock, no migration.
///
/// # Errors
///
/// Returns `MemoryError::Storage` if the file cannot be opened read-only, and
/// `MemoryError::Migration` if its schema version is not this binary's.
///
/// # Examples
///
/// ```
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("memory.db");
/// let mut engine = memory_engine::MemoryEngine::builder(4).path(&db).build()?;
/// engine.close().await?;
///
/// assert_eq!(memory_engine::read_quarantined(&db)?, 0);
/// # Ok::<(), memory_engine::MemoryError>(())
/// # }).unwrap();
/// ```
pub fn read_quarantined(db: &Path) -> Result<u64> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    crate::store::lifecycle::count_quarantined(&tx)
}

/// Every capture skip the store holds, by reason, read beside a live server (#1171).
///
/// A skip total is store-wide and survives `erase --machine`, as the redaction totals do. The
/// count is of *skipped deliveries*: a delivery whose 204 was lost is skipped again and counted
/// again, because a skip holds no receipt to recognise it by.
///
/// # Errors
///
/// Returns `MemoryError::Storage` if the file cannot be opened read-only or a total is not a
/// count, and `MemoryError::Migration` if its schema version is not this binary's.
///
/// # Examples
///
/// ```
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("memory.db");
/// let mut engine = memory_engine::MemoryEngine::builder(4).path(&db).build()?;
/// engine.close().await?;
///
/// assert!(memory_engine::read_capture_skips(&db)?.is_empty());
/// # Ok::<(), memory_engine::MemoryError>(())
/// # }).unwrap();
/// ```
pub fn read_capture_skips(db: &Path) -> Result<BTreeMap<String, u64>> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    crate::store::lifecycle::read_skips(&tx)
}

/// Decide what the store is asked to write. Redacting a body of up to 16 MiB is blocking work.
async fn plan(
    delivery: &Delivery,
    body: std::result::Result<NeutralRecord, BodyFault>,
    denylist: &[String],
) -> Result<Plan> {
    if let Some(reason) = delivery_off_invariants(delivery) {
        return Ok(Plan::Refuse(reason));
    }
    // A record the capture contract does not keep is answered before the *record-level*
    // invariants: those bound what is written, and a skip writes nothing (#1171). The delivery
    // bound stays first because the route refuses a body over the limit before it parses one, so
    // it is defence in depth rather than a path a notification takes.
    if let Ok(record) = &body
        && let Some(reason) = not_captured(record)
    {
        return Ok(Plan::Skip(reason));
    }
    match body {
        Err(BodyFault::Unmappable(reason)) => Ok(Plan::Refuse(reason)),
        Err(BodyFault::Parse(failure)) => Ok(Plan::Write {
            write: DeliveryWrite::Quarantine(json!({
                "client_time": delivery.time.to_utc_seconds(),
                "harness": delivery.harness,
                "size": delivery.body_size,
                "error": {
                    "class": parse_class(failure.class),
                    "line": failure.line,
                    "column": failure.column,
                },
            })),
            found: 0,
            stubbed: 0,
        }),
        Ok(record) => {
            if let Some(reason) = record_off_invariants(&record) {
                return Ok(Plan::Refuse(reason));
            }
            let (delivery, denylist) = (delivery.clone(), denylist.to_vec());
            tokio::task::spawn_blocking(move || {
                let capture = Capture {
                    denylist: &denylist,
                    origin: Origin::Live,
                };
                prepare(&delivery, record, &capture)
            })
            .await
            .map_err(spawn_join_err)?
        }
    }
}

const fn parse_class(class: ParseClass) -> &'static str {
    match class {
        ParseClass::NotUtf8 => "not_utf8",
        ParseClass::NotJson => "not_json",
        ParseClass::NotObject => "not_object",
    }
}

/// The reason this record is not captured at all, if it is one the harness wrote for itself
/// (ADR-0020 §6). The marker is read from the text as sent: after redaction the first bytes may no
/// longer be the marker.
pub(super) fn not_captured(record: &NeutralRecord) -> Option<&'static str> {
    match &record.content {
        Content::Prompt { text: Some(text) } if text.starts_with(TASK_NOTIFICATION_MARKER) => {
            Some(TASK_NOTIFICATION)
        }
        _ => None,
    }
}

/// An identifier the machine-token rule would change: it would put a token in a key.
pub(super) fn holds_a_token(identifier: &str) -> bool {
    redact::scrub_provenance(identifier) != identifier
}

pub(super) fn delivery_off_invariants(delivery: &Delivery) -> Option<&'static str> {
    if usize::try_from(delivery.body_size).is_ok_and(|size| size <= LIFECYCLE_BODY_BYTES) {
        holds_a_token(&delivery.event_id).then_some("the event ID holds a machine token")
    } else {
        Some("the body is over the lifecycle limit")
    }
}

pub(super) fn record_off_invariants(record: &NeutralRecord) -> Option<&'static str> {
    if record.session_id.is_empty() || record.session_id.len() > MAX_SESSION_ID_BYTES {
        return Some("the session ID is not 1 to 256 bytes");
    }
    if holds_a_token(&record.session_id) {
        return Some("the session ID holds a machine token");
    }
    if let Actor::Subagent { id: Some(id), .. } = &record.actor
        && holds_a_token(id)
    {
        return Some("the agent ID holds a machine token");
    }
    if matches!(&record.content, Content::Compact { summary, .. } if summary.is_empty()) {
        return Some("the compaction summary is empty");
    }
    // `capture_tool_use` refuses such a name too; here it is one refused item, never an error
    // that would fail a whole upload (#1135).
    if matches!(&record.content, Content::ToolUse { tool, .. } if tool.len() > MAX_PAYLOAD_BYTES) {
        return Some("the tool name is over the write limit");
    }
    (text_len(record) > LIFECYCLE_BODY_BYTES).then_some("the text is over the lifecycle limit")
}

/// The bytes of every text a record holds, before redaction: never more than the body it was
/// decoded from. A tool call's paths are not counted: they are the adapter's copies of strings
/// of its input, not text the body held a second time.
fn text_len(record: &NeutralRecord) -> usize {
    let opt = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    let actor = match &record.actor {
        Actor::Main => 0,
        Actor::Subagent { id, kind } => opt(id) + opt(kind),
    };
    let content = match &record.content {
        Content::SessionStart { source } => opt(source),
        Content::Prompt { text } => opt(text),
        Content::ToolUse {
            tool,
            input,
            result,
            ..
        } => tool.len() + input.to_string().len() + opt(result),
        Content::Stop { message, .. } => opt(message),
        Content::Compact { trigger, summary } => opt(trigger) + summary.len(),
        Content::SessionEnd { reason } => opt(reason),
    };
    record.session_id.len() + opt(&record.cwd) + actor + content
}

const fn event_type(kind: Kind) -> EventType {
    match kind {
        Kind::ToolUse => EventType::ToolCall,
        Kind::Prompt | Kind::Stop => EventType::Interaction,
        Kind::SessionStart | Kind::Compact | Kind::SessionEnd => EventType::SystemEvent,
    }
}

const fn tool_outcome(outcome: ToolOutcome) -> &'static str {
    match outcome {
        ToolOutcome::Success => "success",
        ToolOutcome::Failure => "failure",
        ToolOutcome::Interrupted => "interrupted",
    }
}

const fn stop_outcome(outcome: StopOutcome) -> &'static str {
    match outcome {
        StopOutcome::Completed => "completed",
        StopOutcome::ApiError => "api_error",
    }
}

/// What a record adds to the event beside its kind's content, before the payload is scrubbed.
#[derive(Default)]
struct Extras {
    activity: Option<(NewActivity, i64)>,
    call: Option<String>,
    boundary: bool,
    /// The payload member a memory is made from, and what the memory is.
    memory: Option<(&'static str, &'static str)>,
    found: u64,
    stubbed: u64,
}

/// The kind's own content, as payload members, with the tool I/O already captured.
fn content_members(
    delivery: &Delivery,
    record: &NeutralRecord,
    main: bool,
    denylist: &[String],
    payload: &mut Map<String, Value>,
) -> Result<Extras> {
    let mut extras = Extras::default();
    match &record.content {
        Content::SessionStart { source } => {
            extras.boundary = main
                && source
                    .as_deref()
                    .is_some_and(|s| BOUNDARY_SOURCES.contains(&s));
            payload.insert("source".to_owned(), json!(source));
        }
        Content::Prompt { text } => {
            payload.insert("prompt".to_owned(), json!(text));
        }
        Content::ToolUse {
            tool,
            input,
            result,
            outcome,
            paths,
            call,
            dedup_window_secs,
        } => {
            let class = match outcome {
                ToolOutcome::Success => OutcomeClass::Success,
                ToolOutcome::Failure => OutcomeClass::Error,
                ToolOutcome::Interrupted => OutcomeClass::Other("interrupted".to_owned()),
            };
            let capture = redact::capture_tool_use(
                tool,
                input,
                result.as_deref(),
                class,
                paths,
                record.cwd.as_deref(),
                denylist,
            )?;
            extras.found = capture.input_found + capture.result_found;
            extras.stubbed = u64::from(capture.stub);
            payload.insert("tool".to_owned(), json!(capture.tool));
            payload.insert("input".to_owned(), capture.args.clone());
            payload.insert("result".to_owned(), json!(capture.result));
            payload.insert("outcome".to_owned(), json!(tool_outcome(*outcome)));
            extras.call.clone_from(call);
            extras.activity = dedup_window_secs.map(|window| {
                let activity = NewActivity {
                    session_id: record.session_id.clone(),
                    tool_name: capture.tool.clone(),
                    args_hash: args_hash(&capture.hash_input),
                    args: capture.args,
                    result_summary: capture.result,
                    outcome_class: capture.outcome,
                    timestamp: delivery.time,
                    scope_id: 1,
                    machine: Some(delivery.machine.clone()),
                };
                (activity, window)
            });
        }
        Content::Stop { outcome, message } => {
            payload.insert("outcome".to_owned(), json!(stop_outcome(*outcome)));
            payload.insert("message".to_owned(), json!(message));
            if main
                && *outcome == StopOutcome::Completed
                && message.as_deref().is_some_and(|m| !m.is_empty())
            {
                extras.memory = Some(("message", "final_message"));
            }
        }
        Content::Compact { trigger, summary } => {
            payload.insert("trigger".to_owned(), json!(trigger));
            payload.insert("summary".to_owned(), json!(summary));
            if main {
                extras.memory = Some(("summary", "compaction_summary"));
            }
        }
        Content::SessionEnd { reason } => {
            payload.insert("reason".to_owned(), json!(reason));
        }
    }
    Ok(extras)
}

/// Redact and bound one record, and build what the store writes for it (decisions 9 to 11 of
/// #1025): the payload takes [`redact::scrub_capture_payload`], so identifiers are kept as sent and
/// every text is redacted, with no size check beyond the wire's. `capture` says whether it is
/// live or imported (#1026), which sets its labels, its memory's date and the denylist.
pub(super) fn prepare(
    delivery: &Delivery,
    record: NeutralRecord,
    capture: &Capture<'_>,
) -> Result<Plan> {
    if let Some(reason) = not_captured(&record) {
        return Ok(Plan::Skip(reason));
    }
    let main = matches!(record.actor, Actor::Main);
    let kind = record.content.kind();
    let mut payload = Map::new();
    let (subagent, subagent_type) = match &record.actor {
        Actor::Main => (None, None),
        Actor::Subagent { id, kind } => (id.as_deref(), kind.as_deref()),
    };
    for (name, value) in [
        ("machine", json!(delivery.machine)),
        ("event_id", json!(delivery.event_id)),
        ("time", json!(delivery.time.to_utc_seconds())),
        ("seq", json!(delivery.seq)),
        ("harness", json!(delivery.harness)),
        ("client_version", json!(delivery.client_version)),
        ("harness_version", json!(record.harness_version)),
        ("kind", json!(kind.as_str())),
        ("actor", json!(if main { "main" } else { "subagent" })),
        ("agent_id", json!(subagent)),
        ("agent_type", json!(subagent_type)),
        ("cwd", json!(record.cwd)),
        (redact::PROVENANCE_KEY, delivery.provenance.clone()),
    ] {
        payload.insert(name.to_owned(), value);
    }
    let extras = content_members(delivery, &record, main, capture.denylist, &mut payload)?;
    let mut payload = Value::Object(payload);
    let found = extras.found + redact::scrub_capture_payload(&mut payload, capture.denylist)?;

    let created = match capture.origin {
        Origin::Live => delivery.received_at,
        Origin::Backfill | Origin::Copy(_) => delivery.time,
    };
    let fact = extras.memory.and_then(|(member, capture)| {
        let text = payload.get(member)?.as_str()?;
        Some(
            NewFact::builder(text, Vec::new(), FactType::Episodic)
                .t_created(created)
                .t_valid(delivery.time.min(delivery.received_at))
                .metadata(json!({
                    "machine": delivery.machine,
                    "capture": capture,
                    "session_id": record.session_id,
                }))
                .build(),
        )
    });
    let event = NewEvent {
        timestamp: delivery.time,
        event_type: event_type(kind),
        payload,
        source: capture.origin.source().to_owned(),
        session_id: Some(record.session_id.clone()),
        scope_id: 1,
        origin_node_id: capture.origin.node().to_owned(),
        sequence_id: 0,
        created_at: Some(delivery.received_at),
    };
    let write = CaptureWrite {
        home: delivery.home.clone(),
        event,
        session_id: record.session_id,
        key: OrderKey {
            time: delivery.time,
            seq: delivery.seq,
            event_id: delivery.event_id.clone(),
        },
        kind,
        main_turn: main && matches!(kind, Kind::Prompt | Kind::Stop),
        boundary: extras.boundary,
        final_message: extras.memory.is_some_and(|(_, c)| c == "final_message"),
        activity: extras.activity,
        fact,
        call: extras.call,
        copy: matches!(capture.origin, Origin::Copy(_)),
    };
    Ok(Plan::Write {
        write: DeliveryWrite::Capture(Box::new(write)),
        found,
        stubbed: extras.stubbed,
    })
}

#[cfg(test)]
mod tests {
    use crate::types::{Duration, Timestamp};

    use super::*;

    fn delivery() -> Delivery {
        let time = Timestamp::from_ymd_hms(2026, 3, 19, 10, 0, 0).unwrap();
        Delivery {
            machine: "laptop".into(),
            event_id: "bf.e.s".into(),
            time,
            seq: 120_000,
            harness: "claude-code".into(),
            client_version: "0.1.0".into(),
            body_sha256: [1; 32],
            body_size: 10,
            received_at: time + Duration::days(200),
            home: "user:u/project:p".into(),
            provenance: json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        }
    }

    fn final_message(harness_version: Option<&str>) -> NeutralRecord {
        NeutralRecord {
            session_id: "s".into(),
            actor: Actor::Main,
            cwd: None,
            harness_version: harness_version.map(str::to_owned),
            content: Content::Stop {
                outcome: StopOutcome::Completed,
                message: Some("done".into()),
            },
        }
    }

    fn captured(delivery: &Delivery, record: NeutralRecord, capture: &Capture<'_>) -> CaptureWrite {
        match prepare(delivery, record, capture).unwrap() {
            Plan::Write {
                write: DeliveryWrite::Capture(capture),
                ..
            } => *capture,
            _ => panic!("a capture"),
        }
    }

    /// An imported event is labelled `backfill` so it never counts as live, and its memory is
    /// dated by the event, not by its receipt; a live one keeps today's labels and dates.
    #[test]
    fn a_backfill_capture_is_labelled_and_backdated() {
        let delivery = delivery();
        let backfill = Capture {
            denylist: &[],
            origin: Origin::Backfill,
        };
        let imported = captured(&delivery, final_message(Some("2.1.296")), &backfill);
        assert_eq!(
            (
                imported.event.source.as_str(),
                imported.event.origin_node_id.as_str()
            ),
            ("backfill", "backfill")
        );
        assert_eq!(imported.event.timestamp, delivery.time);
        assert_eq!(imported.event.created_at, Some(delivery.received_at));
        assert_eq!(imported.event.payload["harness_version"], "2.1.296");
        let fact = imported.fact.unwrap();
        assert_eq!(fact.t_created, delivery.time);
        assert_eq!(fact.last_accessed, delivery.time);
        assert_eq!(fact.t_valid, Some(delivery.time));

        let live = Capture {
            denylist: &[],
            origin: Origin::Live,
        };
        let live = captured(&delivery, final_message(None), &live);
        assert_eq!(
            (
                live.event.source.as_str(),
                live.event.origin_node_id.as_str()
            ),
            ("lifecycle", "lifecycle")
        );
        assert!(live.event.payload["harness_version"].is_null());
        assert_eq!(live.fact.unwrap().t_created, delivery.received_at);
    }

    /// A plugin store's copy (#1117) is labelled with the store's kind, so it never counts as
    /// live nor as a harness import, marked a copy for the store, and dated by its event.
    #[test]
    fn a_copy_capture_is_labelled_with_its_kind() {
        let delivery = delivery();
        let copy = Capture {
            denylist: &[],
            origin: Origin::Copy("claude-memory"),
        };
        let copied = captured(&delivery, final_message(None), &copy);
        assert_eq!(
            (
                copied.event.source.as_str(),
                copied.event.origin_node_id.as_str()
            ),
            ("claude-memory", "backfill")
        );
        assert!(copied.copy);
        assert_eq!(copied.fact.unwrap().t_created, delivery.time);
        let backfill = Capture {
            denylist: &[],
            origin: Origin::Backfill,
        };
        assert!(!captured(&delivery, final_message(None), &backfill).copy);
    }

    /// A prompt the harness wrote for itself is not captured (#1171). The marker is read from the
    /// text as sent, anchored on the first bytes, and everything else stays a prompt.
    #[test]
    fn a_task_notification_is_not_a_capture() {
        let delivery = delivery();
        let capture = Capture {
            denylist: &[],
            origin: Origin::Live,
        };
        let prompt = |text: Option<&str>| NeutralRecord {
            content: Content::Prompt {
                text: text.map(str::to_owned),
            },
            ..final_message(None)
        };
        let skipped = |record| match prepare(&delivery, record, &capture) {
            Ok(Plan::Skip(reason)) => assert_eq!(reason, TASK_NOTIFICATION),
            _ => panic!("not a skip"),
        };
        let written = |record| match prepare(&delivery, record, &capture) {
            Ok(Plan::Write { .. }) => {}
            _ => panic!("not a capture"),
        };

        // The shape the live hook sends, and the bare marker.
        skipped(prompt(Some("<task-notification>")));
        skipped(prompt(Some(
            "<task-notification>\n<task-id>t1</task-id>\n<status>completed</status>\n</task-notification>",
        )));
        // Anchored on the start: a mention, a leading space, an empty text are prompts.
        written(prompt(Some("x <task-notification>")));
        written(prompt(Some(" <task-notification>")));
        written(prompt(Some("")));
        written(prompt(Some("a prompt")));
        // No text is a subagent turn starting, never a notification.
        written(prompt(None));
        // A denylisted literal cannot defeat the rule: it reads the text before redaction.
        let denylist = [TASK_NOTIFICATION.to_owned()];
        let redacted = Capture {
            denylist: &denylist,
            origin: Origin::Live,
        };
        match prepare(&delivery, prompt(Some("<task-notification>\nx")), &redacted) {
            Ok(Plan::Skip(reason)) => assert_eq!(reason, TASK_NOTIFICATION),
            _ => panic!("a denylisted marker is still a skip"),
        }
    }

    /// The denylist reaches the prompt, never the identifiers.
    #[test]
    fn a_capture_scrubs_its_content_with_the_denylist() {
        let delivery = delivery();
        let denylist = ["laptop".to_owned()];
        let record = NeutralRecord {
            content: Content::Prompt {
                text: Some("on laptop".into()),
            },
            ..final_message(None)
        };
        let capture = Capture {
            denylist: &denylist,
            origin: Origin::Backfill,
        };
        let prompt = captured(&delivery, record, &capture);
        assert_eq!(prompt.event.payload["prompt"], "on [REDACTED:denylist]");
        assert_eq!(prompt.event.payload["machine"], "laptop");
    }
}

#[cfg(test)]
mod oversized_skip {
    use super::*;

    /// A record off the text bound is still a skip, never a refusal: a 422 would be parked by the
    /// client for good, and a skip writes nothing for the bound to protect. Its `body_size` passes
    /// the delivery's own bound, which is what a parsed body of that text could do.
    #[tokio::test]
    async fn a_record_off_the_text_bound_is_still_a_skip() {
        let time = crate::types::Timestamp::from_ymd_hms(2026, 3, 19, 10, 0, 0).unwrap();
        let delivery = Delivery {
            machine: "laptop".into(),
            event_id: "e".into(),
            time,
            seq: 1,
            harness: "claude-code".into(),
            client_version: "0.1.0".into(),
            body_sha256: [1; 32],
            body_size: 10,
            received_at: time,
            home: "user:u/project:p".into(),
            provenance: json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        };
        let huge = format!(
            "<task-notification>{}",
            "x".repeat(LIFECYCLE_BODY_BYTES + 1)
        );
        let record = NeutralRecord {
            session_id: "s".into(),
            actor: Actor::Main,
            cwd: None,
            harness_version: None,
            content: Content::Prompt { text: Some(huge) },
        };
        assert!(
            record_off_invariants(&record).is_some(),
            "the bound does apply"
        );
        match plan(&delivery, Ok(record), &[]).await.unwrap() {
            Plan::Skip(reason) => assert_eq!(reason, TASK_NOTIFICATION),
            _ => panic!("an oversized notification is a skip"),
        }
    }
}

#[cfg(test)]
mod injections {

    use super::*;

    fn injection(event_id: &str, session_id: &str) -> Injection {
        let time = crate::types::Timestamp::from_ymd_hms(2026, 3, 19, 10, 0, 0).unwrap();
        Injection {
            machine: "laptop".into(),
            event_id: event_id.into(),
            session_id: session_id.into(),
            source: Some("startup".into()),
            project_key: None,
            start: OrderKey {
                time,
                seq: 1,
                event_id: event_id.into(),
            },
            read_at: time,
            duration_ms: 3,
            settings: json!({}),
            candidates: json!([]),
            items: json!([]),
            block_bytes: 0,
            status: "memory: OK".into(),
        }
    }

    #[tokio::test]
    async fn record_injection_refuses_a_token_in_an_identifier() {
        let engine = MemoryEngine::builder(4).build().unwrap();
        let token = format!("me_{}", "Zq7Xw3Rt9Lp2Vb6Nm4Kc8Hd1Fs5Gj0Ay");
        for (event_id, session_id) in [
            (token.as_str(), "s"),
            ("e", token.as_str()),
            ("e", ""),
            ("e", &"s".repeat(257)),
        ] {
            let refused = engine
                .record_injection(&injection(event_id, session_id), &[])
                .await
                .expect_err("an off-contract identifier is refused");
            assert!(
                matches!(refused, MemoryError::Conflict(_)),
                "{event_id:?} {session_id:?}: {refused:?}"
            );
        }
        assert!(
            engine
                .record_injection(&injection("e", "s"), &[])
                .await
                .unwrap(),
            "nothing was written by the refusals, so the key is still free"
        );
        assert!(
            !engine
                .record_injection(&injection("e", "s"), &[])
                .await
                .unwrap(),
            "the second read of one key writes nothing"
        );
    }
}
