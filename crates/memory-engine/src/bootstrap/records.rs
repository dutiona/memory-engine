//! What the file readers share (#1026): the records they make, their keys and order, and the walk
//! over a body's JSON lines.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use super::parse::each_json_line;
use crate::types::Timestamp;
use crate::types::lifecycle::{ImportEvent, ImportItem, NeutralRecord, json_digest};

/// What a reader made of one file (#1026): its items, and the census of what it did
/// not import.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mapped {
    /// The items, in file order; none from a reader that handed them to a sink.
    pub items: Vec<ImportItem>,
    /// The file's non-empty lines.
    pub lines: usize,
    /// The lines that are not a JSON object.
    pub malformed: usize,
    /// What was read and not imported, by reason: a fixed phrase each.
    pub skipped: BTreeMap<&'static str, usize>,
    /// The tool calls whose result is not in the file yet: a later upload imports them.
    pub pending: usize,
    /// The turns with no completed message: interrupted, killed, or copied mid-turn.
    pub incomplete_turns: usize,
}

impl Mapped {
    /// The counts a preview binds and a report shows.
    #[must_use]
    pub fn census(&self) -> Value {
        json!({
            "lines": self.lines,
            "malformed": self.malformed,
            "skipped": self.skipped,
            "pending": self.pending,
            "incomplete_turns": self.incomplete_turns,
        })
    }
}

/// The records one millisecond may hold: `seq` is the millisecond times this plus the rank,
/// so it stays within ADR-0020's six digits.
const PER_MILLISECOND: u32 = 1000;

/// A record, in file order, before its order key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raw {
    /// The 1-based line it was read from.
    pub line: usize,
    /// Its time, to the millisecond.
    pub time: Timestamp,
    /// The event ID of its key.
    pub event_id: String,
    /// The record.
    pub record: NeutralRecord,
}

/// Whether `id` is `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`, ADR-0020 §3's event ID.
#[must_use]
pub fn is_event_id(id: &str) -> bool {
    let b = id.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// No bound on the bytes read of a body: the caller bounded it, and a second bound here would cut a
/// larger body without a word (#1190).
const NO_BOUND: u64 = 0;

/// Hand each JSON object of `body` and its line to `each`: how many objects there are, and how many
/// lines are not one.
///
/// # Errors
///
/// `over_the_limit` when the body holds more than `max_entries` objects; those before the limit have
/// been handed over.
pub fn each_json_object(
    body: &[u8],
    max_entries: usize,
    over_the_limit: &'static str,
    each: impl FnMut(usize, Map<String, Value>),
) -> Result<(usize, usize), &'static str> {
    let (objects, malformed, truncated) = each_json_line(body, NO_BOUND, max_entries, each);
    if truncated {
        return Err(over_the_limit);
    }
    Ok((objects, malformed))
}

/// A reader's records, in file order, as events: each keyed by its time, its rank among the
/// records of its millisecond, and the digest of its paired value.
#[derive(Debug, Default)]
pub struct Keyer {
    ranks: HashMap<(i64, u32), u32>,
}

impl Keyer {
    /// The record as an event, or `None` over 1,000 records in one millisecond, counted into
    /// `skipped`.
    ///
    /// # Panics
    ///
    /// Never: a JSON value can always be written.
    pub fn key(
        &mut self,
        raw: Raw,
        value: &Value,
        skipped: &mut BTreeMap<&'static str, usize>,
    ) -> Option<ImportItem> {
        let millisecond = raw.time.timestamp_subsec_millis().min(PER_MILLISECOND - 1);
        let rank = self
            .ranks
            .entry((raw.time.timestamp(), millisecond))
            .or_default();
        if *rank >= PER_MILLISECOND {
            *skipped
                .entry("over 1,000 records in one millisecond")
                .or_default() += 1;
            return None;
        }
        let seq = millisecond * PER_MILLISECOND + *rank;
        *rank += 1;
        let (body_sha256, body_size) = json_digest(value).expect("a JSON value can be written");
        Some(ImportItem::Event(ImportEvent {
            event_id: raw.event_id,
            time: raw.time.truncate_to_second(),
            seq,
            body_sha256,
            body_size,
            line: raw.line,
            record: raw.record,
        }))
    }
}
