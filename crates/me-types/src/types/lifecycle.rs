//! The harness-neutral lifecycle record and ADR-0020 §5's segment rule.
//!
//! A harness adapter turns one hook body into one [`NeutralRecord`];
//! the engine applies it. Nothing here names a tool or a harness field (ADR-0020 §1).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::types::{Duration as TimeDelta, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::types::{FactType, NewActivity, NewEvent, NewFact, ScopeNode};

/// The idle threshold of ADR-0020 §5: a client gap longer than this, or a session the server heard
/// nothing of for this long, ends a segment.
pub const IDLE: TimeDelta = TimeDelta::minutes(30);

/// The reason a harness's own background-task message is not captured (#1171), counted under this
/// name in the live `status` totals and in the backfill report.
pub const TASK_NOTIFICATION: &str = "task-notification";

/// The member of a tool event's captured payload that names the call record it was verified to
/// follow: the positive row ID of a same-machine MCP call record (ADR-0020 section 8).
pub const LINKED_CALL_EVENT: &str = "linked_call_event";

/// The order key of ADR-0020 §5: `(ME-Event-Time, ME-Event-Seq as a number, ME-Event-Id)`.
///
/// The derived [`Ord`] compares the fields in that order. The time has the second resolution of
/// the envelope; the server never compares it with its own clock.
///
/// # Examples
///
/// ```
/// use me_types::types::Timestamp;
/// use me_types::types::lifecycle::OrderKey;
///
/// let t = Timestamp::from_ymd_hms(2026, 11, 21, 9, 30, 0).unwrap();
/// let nine = OrderKey { time: t, seq: 9, event_id: "b".into() };
/// let ten = OrderKey { time: t, seq: 10, event_id: "a".into() };
/// assert!(nine < ten, "the seq is a number, not text");
/// assert_eq!(ten.to_text(), "2026-11-21T09:30:00Z|000010|a");
/// assert_eq!(OrderKey::from_text(&ten.to_text()), Some(ten));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrderKey {
    /// The client's time, UTC.
    pub time: Timestamp,
    /// The tie-break within one second, 1 to 6 digits on the wire.
    pub seq: u32,
    /// The event ID, the last tie-break.
    pub event_id: String,
}

impl OrderKey {
    /// The key as fixed-width text whose byte order is the key's order, for a column a query can
    /// compare: `"%Y-%m-%dT%H:%M:%SZ|{seq:06}|{event_id}"`.
    #[must_use]
    pub fn to_text(&self) -> String {
        format!(
            "{}|{:06}|{}",
            self.time.to_utc_seconds(),
            self.seq,
            self.event_id
        )
    }

    /// The inverse of [`to_text`](Self::to_text); `None` for any other text.
    #[must_use]
    pub fn from_text(text: &str) -> Option<Self> {
        let (time, rest) = text.split_once('|')?;
        let (seq, event_id) = rest.split_once('|')?;
        Some(Self {
            time: Timestamp::parse_naive_utc(time.strip_suffix('Z')?).ok()?,
            seq: seq.parse().ok()?,
            event_id: event_id.to_owned(),
        })
    }
}

/// The six kinds of a neutral record (ADR-0020 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A session starts.
    SessionStart,
    /// A prompt, or a subagent turn starting.
    Prompt,
    /// A tool call.
    ToolUse,
    /// A turn ends.
    Stop,
    /// A conversation was compacted.
    Compact,
    /// A session ends.
    SessionEnd,
}

impl Kind {
    /// The name stored in the event payload and in a segment's counts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::Prompt => "prompt",
            Self::ToolUse => "tool_use",
            Self::Stop => "stop",
            Self::Compact => "compact",
            Self::SessionEnd => "session_end",
        }
    }
}

/// Who acted: the main agent, whose events bound segments and become memories, or a subagent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    /// The main agent.
    Main,
    /// A subagent, with the identifier and type the harness reported.
    Subagent {
        /// The subagent's identifier.
        id: Option<String>,
        /// The subagent's type.
        kind: Option<String>,
    },
}

/// How a tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOutcome {
    /// The call ran and returned.
    Success,
    /// The call failed.
    Failure,
    /// The user interrupted it.
    Interrupted,
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// The agent gave its final message.
    Completed,
    /// The turn ended on an API error; its message is the error text.
    ApiError,
}

/// What one kind of record carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// A session starts.
    SessionStart {
        /// Why: `startup`, `resume`, `clear`, `fork` or `compact` for Claude Code.
        source: Option<String>,
    },
    /// A prompt, in full; `None` for a subagent turn starting.
    Prompt {
        /// The prompt.
        text: Option<String>,
    },
    /// A tool call, as the adapter read it.
    ToolUse {
        /// The tool's name; data, never a condition of the core.
        tool: String,
        /// The tool's input.
        input: Value,
        /// The result text, or the error text of a failure.
        result: Option<String>,
        /// How the call ended.
        outcome: ToolOutcome,
        /// The paths the call touches, as it spelled them.
        paths: Vec<String>,
        /// The ME call ID the result names, read before any cut.
        call: Option<String>,
        /// The adapter's activity duplicate window in seconds; `None` keeps the call out of the
        /// activity stream.
        dedup_window_secs: Option<i64>,
    },
    /// A turn ends.
    Stop {
        /// How it ended.
        outcome: StopOutcome,
        /// The final message, in full.
        message: Option<String>,
    },
    /// A conversation was compacted.
    Compact {
        /// What triggered it.
        trigger: Option<String>,
        /// The summary, in full; never absent, so every main compact becomes a memory.
        summary: String,
    },
    /// A session ends.
    SessionEnd {
        /// Why.
        reason: Option<String>,
    },
}

impl Content {
    /// The record's kind.
    #[must_use]
    pub const fn kind(&self) -> Kind {
        match self {
            Self::SessionStart { .. } => Kind::SessionStart,
            Self::Prompt { .. } => Kind::Prompt,
            Self::ToolUse { .. } => Kind::ToolUse,
            Self::Stop { .. } => Kind::Stop,
            Self::Compact { .. } => Kind::Compact,
            Self::SessionEnd { .. } => Kind::SessionEnd,
        }
    }
}

/// One harness event, neutral: what an adapter hands the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeutralRecord {
    /// The session's identifier.
    pub session_id: String,
    /// Who acted.
    pub actor: Actor,
    /// The working directory the harness reported; provenance, and a base for relative paths.
    pub cwd: Option<String>,
    /// The harness's own version, when the adapter can read one from the body (ADR-0020 §3):
    /// a transcript entry carries it, a hook input does not.
    pub harness_version: Option<String>,
    /// The kind's own content.
    pub content: Content,
}

/// One native memory file as read, before any redaction (ADR-0009): the text it becomes, its
/// type, importance, date and metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryItem {
    /// The body, trimmed.
    pub text: String,
    /// The fact type its memory type routes to.
    pub fact_type: FactType,
    /// The base importance of a hand-authored memory.
    pub importance: f64,
    /// Its date: the frontmatter's, else the file name's, else the caller's fallback.
    pub time: Timestamp,
    /// Where it came from and what its frontmatter says.
    pub metadata: Value,
}

/// How a body failed to parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseClass {
    /// Not UTF-8.
    NotUtf8,
    /// Not JSON.
    NotJson,
    /// JSON, but not an object.
    NotObject,
}

/// A parse failure: a class and a position, never a byte of the body or the parser's message,
/// which can quote it (ADR-0020 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("body does not parse ({class:?}) at line {line}, column {column}")]
pub struct ParseFailure {
    /// What went wrong.
    pub class: ParseClass,
    /// The 1-based line.
    pub line: u64,
    /// The 1-based column.
    pub column: u64,
}

/// Why an adapter could not hand over a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum BodyFault {
    /// The body does not parse: it is quarantined as metadata (ADR-0020 §3).
    #[error(transparent)]
    Parse(ParseFailure),
    /// The body parses and the adapter cannot map it; the reason is a fixed phrase, never a
    /// quote. It answers 422 and the event stays whole on the client.
    #[error("body cannot be mapped: {0}")]
    Unmappable(&'static str),
}

/// What the route knows of one delivery before it asks the engine to apply it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// The machine the token names.
    pub machine: String,
    /// `ME-Event-Id`, as sent.
    pub event_id: String,
    /// `ME-Event-Time`.
    pub time: Timestamp,
    /// `ME-Event-Seq`.
    pub seq: u32,
    /// `ME-Harness`.
    pub harness: String,
    /// `ME-Client-Version`, as sent.
    pub client_version: String,
    /// The SHA-256 of the body.
    pub body_sha256: [u8; 32],
    /// The body's size in bytes.
    pub body_size: u64,
    /// When the server received it.
    pub received_at: Timestamp,
    /// The scope path the event is filed under.
    pub home: String,
    /// The project facts as decoded with the resolved key and the rules version.
    pub provenance: Value,
}

/// What the engine did with a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// Committed; the id of the memory it became, when it became one.
    Stored {
        /// The fact, if the event became one.
        fact: Option<i64>,
    },
    /// The key is held with this body: nothing was written.
    Duplicate,
    /// The key is held with another body: nothing was written.
    Collision,
    /// The body did not parse and is held as metadata only.
    Quarantined,
    /// The engine cannot apply this record; nothing was written and no key is held.
    Refused(&'static str),
    /// The record is one the capture contract does not keep (#1171): nothing was written, no key
    /// is held, and the store counted one skip under this reason.
    Skipped(&'static str),
}

/// What the engine hands the store for one delivery, beside the key (ADR-0020 §3, §5).
#[derive(Debug, Clone)]
pub enum DeliveryWrite {
    /// Only the key: answers whether it is held, and writes nothing. For a body that cannot be
    /// applied, so that a refusal leaves no key behind.
    Check,
    /// A body that did not parse, held as metadata only: the receipt's quarantine record.
    Quarantine(Value),
    /// A captured event and its effects.
    Capture(Box<CaptureWrite>),
    /// An imported memory and its event (#1026).
    Memory(Box<MemoryWrite>),
    /// A record the capture contract does not keep (#1171): the store counts one skip under this
    /// reason and holds no key, since nothing is applied.
    Skip(&'static str),
}

impl DeliveryWrite {
    /// Whether the write would make a memory, were no tombstone to block it.
    fn carries_fact(&self) -> bool {
        match self {
            Self::Capture(capture) => capture.fact.is_some(),
            Self::Memory(_) => true,
            Self::Check | Self::Quarantine(_) | Self::Skip(_) => false,
        }
    }
}

/// One imported memory and its event, committed together (#1026).
///
/// The store files both under the leaf of `home`, created when missing, sets the fact's
/// `source_event_id` to the event's row, and steps no segment. A tombstone of the text blocks
/// the fact; otherwise an active twin in the home is reinforced, or the fact is queued for its
/// vector.
#[derive(Debug, Clone)]
pub struct MemoryWrite {
    /// The scope path both are filed under.
    pub home: String,
    /// The event that records the import, already redacted.
    pub event: NewEvent,
    /// The memory, already redacted, without a vector.
    pub fact: NewFact,
}

/// One item of a batch: the event ID of its `(machine, event ID)` key, the SHA-256 of what it
/// was made from, and what it writes.
#[derive(Debug, Clone)]
pub struct Keyed {
    /// The event ID of the key.
    pub event_id: String,
    /// The digest a later delivery of the key is compared with.
    pub body_sha256: [u8; 32],
    /// What the item writes.
    pub write: DeliveryWrite,
}

/// Whether a batch is a dry run or a write (#1026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchMode {
    /// Apply every item in one transaction, then roll it back.
    DryRun,
    /// Apply every item and commit only when no item collided and the batch's preview is this
    /// one, the preview of the dry run that was reviewed.
    Write {
        /// The reviewed dry run's preview.
        preview: [u8; 32],
    },
}

/// What the store did with a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Whether it committed; otherwise the store is unchanged.
    pub committed: bool,
    /// [`preview_digest`] of the batch's outcomes, as computed inside its transaction.
    pub preview: [u8; 32],
    /// Each item's outcome, in item order, a collision included.
    pub applied: Vec<Applied>,
    /// The order key of the first live event of each session of the batch that has one, read
    /// inside the transaction: the items at or after it are [`Applied::LiveOverlap`].
    pub live_since: BTreeMap<String, OrderKey>,
    /// The other origins holding events of each session of the batch's captures on its machine,
    /// read inside the transaction: the `source`s of the other imports, and `lifecycle` when the
    /// session was captured live (#1117).
    pub held_by: BTreeMap<String, BTreeSet<String>>,
}

/// The SHA-256 of a value's JSON and the JSON's length in bytes.
///
/// The JSON goes into the hash as it is written and is never held, so the digest of a large value
/// costs no memory (#1189). The bytes are those of [`serde_json::to_string`].
///
/// # Errors
///
/// As [`serde_json::to_writer`]: the value cannot be written as JSON. A [`Value`] always can.
///
/// # Examples
///
/// ```
/// use me_types::types::lifecycle::json_digest;
/// use sha2::{Digest, Sha256};
///
/// let value = serde_json::json!({ "b": [1.5, null], "a": "é" });
/// let text = value.to_string();
/// let (digest, bytes) = json_digest(&value)?;
/// assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(text.as_bytes())));
/// assert_eq!(bytes, text.len() as u64);
/// # Ok::<(), serde_json::Error>(())
/// ```
pub fn json_digest(value: &impl Serialize) -> serde_json::Result<([u8; 32], u64)> {
    struct Hashing {
        hash: Sha256,
        bytes: u64,
    }
    impl std::io::Write for Hashing {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.hash.update(bytes);
            self.bytes += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hashing = Hashing {
        hash: Sha256::new(),
        bytes: 0,
    };
    serde_json::to_writer(&mut hashing, value)?;
    Ok((hashing.hash.finalize().into(), hashing.bytes))
}

/// The preview of a batch (#1026): what a reviewer approves and a write must reproduce.
///
/// It is the SHA-256 of `context`, the digest of every effect the batch would write, and of
/// each item's outcome (its event ID, what the store did with it, and what became of its
/// memory), never a row ID. A dry run and its write agree when nothing changed; any change of
/// the effects or of the store's outcomes changes it.
///
/// # Examples
///
/// ```
/// use me_types::types::lifecycle::{Applied, DeliveryWrite, Keyed, preview_digest};
///
/// let item = Keyed { event_id: "e".into(), body_sha256: [1; 32], write: DeliveryWrite::Check };
/// let fresh = preview_digest(&[0; 32], std::slice::from_ref(&item), &[Applied::Absent]);
/// let held = preview_digest(&[0; 32], std::slice::from_ref(&item), &[Applied::Duplicate]);
/// assert_ne!(fresh, held);
/// assert_ne!(fresh, preview_digest(&[1; 32], &[item], &[Applied::Absent]));
/// ```
#[must_use]
pub fn preview_digest(context: &[u8; 32], items: &[Keyed], applied: &[Applied]) -> [u8; 32] {
    let outcomes: Vec<Value> = items
        .iter()
        .zip(applied)
        .map(|(item, applied)| {
            let (outcome, fact) = match applied {
                Applied::Absent => ("absent", "none"),
                Applied::Duplicate => ("duplicate", "none"),
                Applied::Collision => ("collision", "none"),
                Applied::Quarantined => ("quarantined", "none"),
                Applied::LiveOverlap => ("live_overlap", "none"),
                Applied::Superseded => ("superseded", "none"),
                // A batch's skipped item is never keyed, so no item carries it here; the arm is
                // exhaustive rather than reachable.
                Applied::Skipped(_) => ("skipped", "none"),
                Applied::Stored {
                    fact: Some(_),
                    reinforced,
                    ..
                } => ("stored", if *reinforced { "reinforced" } else { "created" }),
                Applied::Stored { fact: None, .. } => (
                    "stored",
                    if item.write.carries_fact() {
                        "blocked"
                    } else {
                        "none"
                    },
                ),
            };
            json!([item.event_id, outcome, fact])
        })
        .collect();
    let hex = context.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    });
    Sha256::digest(json!([hex, outcomes]).to_string().as_bytes()).into()
}

/// One captured event and everything that commits with it. The store replaces the `scope_id` of
/// the event, the activity and the fact by the leaf of `home`, and the fact's `source_event_id`
/// by the event's row.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent rule the store applies"
)]
pub struct CaptureWrite {
    /// The scope path the event is filed under; created when missing.
    pub home: String,
    /// The event, already redacted.
    pub event: NewEvent,
    /// The session's identifier.
    pub session_id: String,
    /// The event's order key.
    pub key: OrderKey,
    /// The event's kind, counted in its segment; a session end also ends the segment it is in.
    pub kind: Kind,
    /// Whether it is a main-agent prompt or stop, which makes its segment a checkpoint.
    pub main_turn: bool,
    /// Whether it is a main-agent session start that begins a new run.
    pub boundary: bool,
    /// Whether it is a main-agent final message: the segment's final key and fact follow it.
    pub final_message: bool,
    /// The activity row and its duplicate window in seconds; `None` writes none.
    pub activity: Option<(NewActivity, i64)>,
    /// The memory the event becomes, queued for its vector; skipped when a tombstone blocks its
    /// text.
    pub fact: Option<NewFact>,
    /// The call ID the event's result names: linked to the call record of the same machine.
    pub call: Option<String>,
    /// The searchable text of a main-agent prompt (#1339), kept in `prompts` beside the event,
    /// whether a tombstone blocks it or not: every read filters. `None` writes no row.
    pub prompt: Option<String>,
    /// Whether it is a plugin store's copy of the session (#1117): it yields to live capture
    /// from a minute before the session's first live event, and to any other import holding
    /// its actor and kind in the session.
    pub copy: bool,
}

/// What the store did with a delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// A [`DeliveryWrite::Check`] found the key free; nothing was written.
    Absent,
    /// The key is held with this body, or with the same imported subagent entry read from the other
    /// file that records it; nothing was written.
    Duplicate,
    /// The key is held with another body; nothing was written.
    Collision,
    /// The quarantine record is held.
    Quarantined,
    /// The event and its effects are committed.
    Stored {
        /// The event's row.
        event: i64,
        /// The fact it became, if one was stored or reinforced.
        fact: Option<i64>,
        /// Whether `fact` is an active twin an imported memory reinforced; never for a capture.
        reinforced: bool,
        /// The scope nodes from the home up to the root's child, for the in-memory tree.
        chain: Vec<ScopeNode>,
    },
    /// A batch's capture at or after the first live event of its session and machine: the
    /// session was captured live from there, so nothing was written (#1026).
    LiveOverlap,
    /// A copy's capture whose actor and kind another import already holds in its session and
    /// machine, so nothing was written (#1117).
    Superseded,
    /// A record the capture contract does not keep (#1171): one skip was counted under this
    /// reason, and no key is held.
    Skipped(&'static str),
}

/// One upload to the backfill route (#1026): what the route knows of it before the engine
/// imports its items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The machine the token names: the host whose history it is.
    pub machine: String,
    /// `ME-Harness`.
    pub harness: String,
    /// `ME-Client-Version`, as sent.
    pub client_version: String,
    /// `ME-Backfill-Kind`.
    pub kind: String,
    /// `ME-Backfill-Source`, decoded: the file's path under the bundle root. Content, so the
    /// engine redacts it before it stores or reports it.
    pub source: String,
    /// When the server received it.
    pub received_at: Timestamp,
    /// The scope path every item is filed under. Empty is the root, for an import into a store of
    /// one's own: an upload to a server always has a home.
    pub home: String,
    /// The project facts as decoded, with the resolved key and the rules version.
    pub provenance: Value,
    /// The SHA-256 of the uploaded body: the preview binds the whole file, what no item reads
    /// included.
    pub body_sha256: [u8; 32],
    /// What the reader counted and did not import, as the report shows it; bound into the
    /// preview too.
    pub census: Value,
    /// Whether its events are a copy of a plugin store, labelled with `kind` (#1117).
    pub copy: bool,
}

/// One item a harness reader made of an upload.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "a transcript's items are all events and a memory upload holds one item"
)]
pub enum ImportItem {
    /// A harness event, applied under the capture contract as if captured live.
    Event(ImportEvent),
    /// A native memory, stored as one fact recorded by one event.
    Memory(ImportMemory),
}

/// One harness event of an upload, with the key and order a reader gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportEvent {
    /// The event ID of its `(machine, event ID)` key, stable across uploads.
    pub event_id: String,
    /// Its time, to the second.
    pub time: Timestamp,
    /// The tie-break within that second.
    pub seq: u32,
    /// The digest a later upload of the same key is compared with.
    pub body_sha256: [u8; 32],
    /// The size of what it was read from, in bytes.
    pub body_size: u64,
    /// The 1-based line of the upload it was read from.
    pub line: usize,
    /// The event.
    pub record: NeutralRecord,
}

/// One native memory of an upload, with its key.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportMemory {
    /// The event ID of its key.
    pub event_id: String,
    /// The digest a later upload of the same key is compared with.
    pub body_sha256: [u8; 32],
    /// The size of the file, in bytes.
    pub body_size: u64,
    /// The memory, unredacted.
    pub item: MemoryItem,
}

/// A project's memory folder on one machine, for the store to bring in step (#1432).
#[derive(Debug, Clone)]
pub struct FolderWrite {
    /// The machine that holds the folder.
    pub machine: String,
    /// What tells the folder from another of the same project on that machine: two checkouts of
    /// one repository have a folder each. Its memories hold it under `folder`.
    pub folder: String,
    /// The scope path its memories are filed under.
    pub home: String,
    /// When the client began to read the folder. A sending older than the last one applied for
    /// this folder changes nothing.
    pub sent_at: Timestamp,
    /// When the server received it: every time written.
    pub received_at: Timestamp,
    /// The event that records a sending that changed something, already redacted. The store adds
    /// what it did.
    pub event: NewEvent,
    /// The metadata names that the files' reader writes: what two readings of a file differ in.
    pub names: &'static [&'static str],
    /// Every file that holds a memory; `None` for a folder too large to send, which is counted.
    pub files: Option<Vec<FileWrite>>,
}

/// One file of a [`FolderWrite`].
#[derive(Debug, Clone)]
pub struct FileWrite {
    /// The name its memory holds under `file`.
    pub file: String,
    /// Its memory, already redacted, without a vector; `None` when it cannot be stored, and then
    /// what the store holds of the file stays.
    pub memory: Option<NewFact>,
    /// How many secrets redaction took out of it.
    pub redacted: u64,
}

/// What a [`FolderWrite`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderApplied {
    /// A newer sending was applied before it: nothing was done.
    pub stale: bool,
    /// New memories, those in the place of an earlier text included.
    pub stored: usize,
    /// Earlier texts that a new one took the place of.
    pub replaced: usize,
    /// Memories of files that are gone.
    pub set_aside: usize,
    /// Files that could not be stored.
    pub refused: usize,
    /// Memories that came along from another project, where the folder was before.
    pub moved: usize,
    /// How many secrets redaction took out of the memories stored.
    pub redacted: u64,
    /// The memories replaced and set aside, which are active no more.
    pub expired: Vec<i64>,
    /// The scope nodes of the Home's path.
    pub chain: Vec<ScopeNode>,
}

/// What the store knows of one machine's memory folders (#1432).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MachineFolders {
    /// The last sending applied for each folder, by its name.
    pub folders: BTreeMap<String, FolderInStep>,
    /// Earlier texts replaced since the beginning.
    pub replaced: u64,
    /// Memories set aside since the beginning, because their file was gone.
    pub set_aside: u64,
    /// Sendings of a folder too large to send.
    pub too_large: u64,
    /// Session ends without a project, which send nothing.
    pub ends_without_project: u64,
}

/// One folder as its last sending left it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderInStep {
    /// The scope of its project.
    pub home: i64,
    /// When the client began to read it, also when it was too large to send.
    pub sent_at: Timestamp,
    /// The files whose current text the store holds.
    pub files: usize,
    /// The files that could not be stored.
    pub refused: usize,
}

/// What became of one item of an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportOutcome {
    /// Stored, or stored by a commit.
    Stored,
    /// The key is held with this item's digest, or with the same subagent entry read from the other
    /// file that records it: nothing written.
    Duplicate,
    /// The key is held with other content: nothing written, and a write refused.
    Collision,
    /// The session was captured live from before this item: nothing written.
    LiveOverlap,
    /// A copy's event whose actor and kind another import holds in its session: nothing
    /// written (#1117).
    Superseded,
    /// The engine cannot apply it (a fixed phrase): skipped, no key held.
    Refused(&'static str),
    /// The capture contract does not keep it (#1171): no key held, and the report counts it under
    /// this reason rather than among the refusals.
    Skipped(&'static str),
}

/// What an imported item is, read from what the store would hold of it: every text redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSummary {
    /// The event ID of its key.
    pub event_id: String,
    /// The upload's line it was read from, when it has one.
    pub line: Option<usize>,
    /// Its kind: a neutral kind's name, or `memory`.
    pub kind: &'static str,
    /// `main` or `subagent`; `None` for a memory.
    pub actor: Option<&'static str>,
    /// Its session; `None` for a memory.
    pub session_id: Option<String>,
    /// Its time.
    pub time: Timestamp,
    /// A tool call's tool, redacted.
    pub tool: Option<String>,
    /// A tool call's or a stop's outcome.
    pub outcome: Option<String>,
    /// A sensitive-path stub's path, redacted.
    pub stub: Option<String>,
    /// The redaction placeholders its stored texts hold, by rule.
    pub placeholders: BTreeMap<String, u64>,
}

/// A memory an import made, or a commit would make.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FactPreview {
    /// The event ID of the item it comes from. An identifier, so never redacted: a serialized preview
    /// leaves it out.
    #[serde(skip)]
    pub event_id: String,
    /// What it was made of: `final_message`, `compaction_summary` or `memory`.
    pub capture: &'static str,
    /// Its fact type.
    pub fact_type: FactType,
    /// The scope path it is filed under.
    pub home: String,
    /// Its creation time: its event's.
    pub t_created: Timestamp,
    /// `created`, `reinforced` (an active twin) or `blocked` (a forget's tombstone).
    pub outcome: &'static str,
    /// What its reviewer may want to do: `set_level` for a `user` memory, which the default
    /// placement files at the project.
    pub hint: Option<&'static str>,
    /// Its text as stored, cut to 512 bytes.
    pub preview: String,
    /// Its starting importance.
    pub importance: f64,
}

/// One excerpt of a backfill dry run's event texts (#1170), for a reviewer's last look before
/// the write it approves.
///
/// The text is what the write would hold, after redaction, cut to 512 bytes and settled again
/// after the cut: a possibly further-redacted excerpt of the stored value, never a
/// reconstruction of the whole payload. A sample is review material only: it enters no key, no
/// digest, no store call and no persisted row, and its [`Debug`] carries the line alone, so a
/// sample cannot leak into a log.
///
/// # Examples
///
/// ```
/// use me_types::types::lifecycle::BackfillEventSample;
///
/// let prompt = BackfillEventSample::Prompt { line: 7, text: "Add a flag.".into() };
/// let call = BackfillEventSample::ToolUse {
///     line: 8,
///     input: Some(r#"{"command":"ls src"}"#.into()),
///     result: Some("lib.rs".into()),
/// };
/// assert_eq!(format!("{prompt:?}"), "Prompt { line: 7, .. }");
/// assert_eq!(format!("{call:?}"), "ToolUse { line: 8, .. }");
/// ```
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackfillEventSample {
    /// One prompt event's stored text.
    Prompt {
        /// The 1-based line of the uploaded file its event was read from.
        line: usize,
        /// The stored prompt, redacted and bounded.
        text: String,
    },
    /// One tool event's stored input and result; each is present when the store holds a text.
    ToolUse {
        /// The 1-based line of the uploaded file its event was read from.
        line: usize,
        /// The stored input: an input string as stored, or a structured input's compact JSON.
        input: Option<String>,
        /// The stored result.
        result: Option<String>,
    },
}

impl std::fmt::Debug for BackfillEventSample {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prompt { line, .. } => write!(f, "Prompt {{ line: {line}, .. }}"),
            Self::ToolUse { line, .. } => write!(f, "ToolUse {{ line: {line}, .. }}"),
        }
    }
}

/// What an import did, or what its write would do (#1026).
#[derive(Debug, Clone, PartialEq)]
pub struct Imported {
    /// Whether the import committed; a dry run never does.
    pub committed: bool,
    /// The preview a write of the same upload must carry.
    pub preview: [u8; 32],
    /// The upload's source as stored: redacted with every rule and the denylist.
    pub source: String,
    /// The reader's counts of the upload: its source's answer, else [`Upload::census`].
    pub census: Value,
    /// Each item's outcome and summary, in order-key order.
    pub items: Vec<(ImportOutcome, ItemSummary)>,
    /// Every memory made, or a commit would make.
    pub facts: Vec<FactPreview>,
    /// The order key of the first live event of each session the upload holds that has one.
    pub live_since: BTreeMap<String, OrderKey>,
    /// The other origins holding each session of the upload on its machine (#1117).
    pub held_by: BTreeMap<String, BTreeSet<String>>,
    /// The secrets redaction removed from the stored items.
    pub found: u64,
    /// The stored items that are sensitive-path stubs.
    pub stubbed: u64,
}

/// What one session-start read served, for the recall log (ADR-0020 section 9): the first read of
/// `(machine, event_id)` writes it, and it is never replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Injection {
    /// The machine the read came from, from its token.
    pub machine: String,
    /// The session-start event's ID.
    pub event_id: String,
    /// The session's identifier.
    pub session_id: String,
    /// The harness's start source (`startup`, `resume`, ...), when it sent one.
    pub source: Option<String>,
    /// The project key the read resolved, when it had one.
    pub project_key: Option<String>,
    /// The session start's order key: uptake names the injection with the greatest key below a
    /// stop's.
    pub start: OrderKey,
    /// When the server read the context.
    pub read_at: Timestamp,
    /// How long the build took, in milliseconds.
    pub duration_ms: u64,
    /// The retrieval settings as run: the mode, the degraded cause, the embedding space, the
    /// caps and the fusion parameters.
    pub settings: Value,
    /// The candidates, each with its fact ID, rank and scores.
    pub candidates: Value,
    /// The injected items, each with its fact ID, position and size.
    pub items: Value,
    /// The block's size in bytes.
    pub block_bytes: u64,
    /// The status line the read answered.
    pub status: String,
}

/// What a session-start read must know at the moment it answers (ADR-0020 section 10), read from
/// one snapshot of the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InjectionStanding {
    /// Whether the start already has its injection row: an earlier read of it was answered.
    pub held: bool,
    /// How many of the facts about to be served are expired, not valid now, or gone.
    pub stale: usize,
}

/// The state of a segment that [`step`] needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentState {
    /// The key of the segment's first event.
    pub start: OrderKey,
    /// The key of its last event.
    pub last: OrderKey,
    /// Whether it has ended.
    pub ended: bool,
}

/// How a segment ended (ADR-0020 §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedBy {
    /// A session end.
    SessionEnd,
    /// The next session start opened a new segment.
    SessionStart,
    /// A client gap of more than [`IDLE`].
    Gap,
    /// The server heard nothing of the session for [`IDLE`].
    Idle,
}

impl EndedBy {
    /// The name stored in the segment's `ended_by` column.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionEnd => "session_end",
            Self::SessionStart => "session_start",
            Self::Gap => "gap",
            Self::Idle => "idle",
        }
    }
}

/// What an event does to its session's segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Older than the latest segment: stored, no segment changes.
    Late,
    /// Joins the latest segment.
    Join,
    /// Opens a segment; `ends_latest` says how the open latest segment ends, if it does.
    Open {
        /// How the latest segment ends at this event.
        ends_latest: Option<EndedBy>,
    },
}

/// What an event with this key does to the session's latest segment (ADR-0020 §5, rules 1 and 2).
///
/// `boundary` is a main-agent session start whose source starts a new run (`startup`, `resume`,
/// `clear` or `fork` for Claude Code). A session end ending its own segment (rule 3) is the
/// caller's step.
///
/// # Examples
///
/// ```
/// use me_types::types::Timestamp;
/// use me_types::types::lifecycle::{OrderKey, SegmentState, Step, step};
///
/// let key = |s: i64, seq: u32| OrderKey {
///     time: Timestamp::from_timestamp(1_800_000_000 + s, 0).unwrap(),
///     seq,
///     event_id: "e".into(),
/// };
/// assert_eq!(step(None, &key(0, 1), false), Step::Open { ends_latest: None });
///
/// let open = SegmentState { start: key(0, 1), last: key(10, 1), ended: false };
/// assert_eq!(step(Some(&open), &key(20, 1), false), Step::Join);
/// assert_eq!(step(Some(&open), &key(-1, 1), false), Step::Late);
/// ```
#[must_use]
pub fn step(latest: Option<&SegmentState>, key: &OrderKey, boundary: bool) -> Step {
    let Some(latest) = latest else {
        return Step::Open { ends_latest: None };
    };
    if *key < latest.start || (latest.ended && *key <= latest.last) {
        Step::Late
    } else if latest.ended {
        Step::Open { ends_latest: None }
    } else if *key > latest.last && boundary {
        Step::Open {
            ends_latest: Some(EndedBy::SessionStart),
        }
    } else if key.time - latest.last.time > IDLE {
        Step::Open {
            ends_latest: Some(EndedBy::Gap),
        }
    } else {
        Step::Join
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn at(secs: i64, seq: u32, id: &str) -> OrderKey {
        OrderKey {
            time: Timestamp::from_timestamp(1_800_000_000 + secs, 0).unwrap(),
            seq,
            event_id: id.into(),
        }
    }

    #[test]
    fn order_keys_compare_time_then_seq_as_a_number_then_id() {
        let ordered = [at(0, 9, "b"), at(0, 10, "a"), at(0, 10, "b"), at(1, 0, "a")];
        for pair in ordered.windows(2) {
            assert!(pair[0] < pair[1], "{:?} < {:?}", pair[0], pair[1]);
        }
    }

    #[test]
    fn the_text_sorts_like_the_key() {
        let ordered = [
            at(0, 9, "b"),
            at(0, 10, "a"),
            at(0, 10, "b"),
            at(1, 0, "a"),
            at(3600 * 24 * 400, 0, "a"),
        ];
        for pair in ordered.windows(2) {
            assert!(pair[0].to_text() < pair[1].to_text());
        }
        for key in &ordered {
            assert_eq!(OrderKey::from_text(&key.to_text()).as_ref(), Some(key));
        }
        assert_eq!(OrderKey::from_text("2026-11-21T09:30:00Z|000010"), None);
        assert_eq!(OrderKey::from_text("nonsense|000010|a"), None);
    }

    fn segment(ended: bool) -> SegmentState {
        SegmentState {
            start: at(100, 1, "x"),
            last: at(200, 1, "x"),
            ended,
        }
    }

    #[test]
    fn step_follows_adr_0020_section_5() {
        let (open, ended) = (segment(false), segment(true));
        let go = |latest: Option<&SegmentState>, secs: i64, seq: u32, boundary: bool| {
            step(latest, &at(secs, seq, "x"), boundary)
        };
        let gap = IDLE.whole_seconds();
        let ends = |by| Step::Open {
            ends_latest: Some(by),
        };
        let none = Step::Open { ends_latest: None };

        assert_eq!(go(None, 0, 1, false), none, "the first event");
        assert_eq!(
            go(Some(&open), 99, 1, false),
            Step::Late,
            "before the start"
        );
        assert_eq!(go(Some(&open), 99, 1, true), Step::Late, "a late resume");
        assert_eq!(
            go(Some(&ended), 200, 1, false),
            Step::Late,
            "at an ended last"
        );
        assert_eq!(
            go(Some(&ended), 150, 1, false),
            Step::Late,
            "before an ended last"
        );
        assert_eq!(
            go(Some(&ended), 150, 1, true),
            Step::Late,
            "a late resume, ended"
        );
        assert_eq!(go(Some(&ended), 200, 2, false), none, "after an ended last");
        assert_eq!(
            go(Some(&ended), 300, 1, true),
            none,
            "a resume after an end"
        );
        assert_eq!(
            go(Some(&open), 200, 2, true),
            ends(EndedBy::SessionStart),
            "a boundary"
        );
        assert_eq!(
            go(Some(&open), 150, 1, true),
            Step::Join,
            "a boundary inside the range"
        );
        assert_eq!(
            go(Some(&open), 201, 1, false),
            Step::Join,
            "an event after last"
        );
        assert_eq!(
            go(Some(&open), 200 + gap, 1, false),
            Step::Join,
            "a gap of 30 min"
        );
        assert_eq!(
            go(Some(&open), 200 + gap + 1, 1, false),
            ends(EndedBy::Gap),
            "30 min 1 s"
        );
        assert_eq!(
            go(Some(&open), 120, 1, false),
            Step::Join,
            "out of order inside"
        );
    }
}
