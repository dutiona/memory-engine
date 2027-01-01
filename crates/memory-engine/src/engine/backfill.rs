//! The backfill import (#1026): an upload's neutral items, applied under the capture contract as
//! if captured live, in one store transaction that a dry run rolls back.
//!
//! The core knows no harness field: a reader in the server hands it [`ImportItem`]s. Events go
//! through the lifecycle core's own `prepare`, so live and imported captures share one contract;
//! a memory becomes one fact recorded by one event.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::types::Timestamp;
use serde::Serialize;
use serde::ser::{Error as _, SerializeSeq as _, Serializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::bootstrap::memory_dir::METADATA_NAMES;
use crate::error::{ConflictError, MemoryError, Result};
use crate::limits::{check_json_size, check_str_size};
use crate::redact;
use crate::types::lifecycle::{
    Actor, Applied, BackfillEventSample, BatchMode, Delivery, DeliveryWrite, FactPreview,
    ImportEvent, ImportItem, ImportMemory, ImportOutcome, Imported, ItemSummary, Keyed, Kind,
    MemoryItem, MemoryWrite, OrderKey, Upload, json_digest,
};
use crate::types::{EventType, NewEvent, NewFact};

use super::lifecycle::{
    Capture, Origin, Plan, delivery_off_invariants, holds_a_token, not_captured, prepare,
    record_off_invariants,
};
use super::{MemoryEngine, spawn_join_err};

/// An event or memory label: never counted as live.
const BACKFILL: &str = "backfill";

/// Why a text cannot be stored: redaction did not settle on it.
const UNSETTLED: &str = "a text does not settle under redaction";

/// An item the store never sees, and why: a refusal is the engine's judgement on a bad item, a
/// skip is the capture contract not keeping it (#1171). The report counts them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unstored {
    Refused(&'static str),
    Skipped(&'static str),
}

/// One item, prepared: what the store writes and what the report says of it.
struct Prepared {
    key: Option<OrderKey>,
    summary: ItemSummary,
    /// What the store writes, or why it writes nothing, which the store never sees.
    write: std::result::Result<Keyed, Unstored>,
    /// The memory it makes, before the store says whether it was created.
    fact: Option<FactPreview>,
    found: u64,
    stubbed: u64,
}

impl Prepared {
    const fn untaken(key: Option<OrderKey>, summary: ItemSummary, why: Unstored) -> Self {
        Self {
            key,
            summary,
            write: Err(why),
            fact: None,
            found: 0,
            stubbed: 0,
        }
    }

    /// Hand over what the store writes. What stays says only that there was a write.
    fn take(&mut self) -> Option<Keyed> {
        let keyed = self.write.as_mut().ok()?;
        Some(Keyed {
            event_id: std::mem::take(&mut keyed.event_id),
            body_sha256: keyed.body_sha256,
            write: std::mem::replace(&mut keyed.write, DeliveryWrite::Check),
        })
    }
}

impl MemoryEngine {
    /// Import one backfill upload (#1026): its `items`, read from one source file by a harness
    /// reader, applied in one store transaction under the capture contract, as if captured live.
    ///
    /// Every item is redacted first, outside any lock, with every rule and the author
    /// `denylist` (never on an identifier); a record off the lifecycle core's invariants, or a
    /// text that does not settle, is [`ImportOutcome::Refused`] and skipped. The rest, in
    /// order-key order, goes to the store in one transaction: each `(machine, event ID)` key
    /// is read first, so a re-upload is all [`ImportOutcome::Duplicate`]; a capture at or after
    /// its session's first live event is [`ImportOutcome::LiveOverlap`]; a memory reinforces
    /// an active twin in its home or is queued for its vector, and a forget's tombstone blocks
    /// it. Imported events are labelled `backfill`, and their memories dated by their events.
    /// An upload marked `copy` is a plugin store's (#1117): its events are labelled with its
    /// kind, yield to live capture from a minute before a session's first live event, and are
    /// [`ImportOutcome::Superseded`] where another import holds their actor and kind in the
    /// session.
    ///
    /// A memory is valid from the earlier of its date and the receipt, so a clock running ahead
    /// never schedules it in the future.
    ///
    /// The preview is a digest of every effect the upload would write and of the store's
    /// outcomes, never of the receipt time or a row id: it binds a memory's date, never its
    /// validity start, so an item dated after its dry run's receipt writes under that dry run's
    /// preview (#1153). A [`BatchMode::DryRun`] rolls back and
    /// returns it; a [`BatchMode::Write`] commits only when no item collided and its preview is
    /// that one, the reviewed dry run's. Nothing is embedded: every memory is queued for the
    /// drain, so an import works with the embedder down. The scope cache, the drain's wake and
    /// the redaction totals change only after a commit.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine; `Conflict(Redaction)` when the upload's
    /// source does not settle; `Storage(Unavailable)` when the store cannot take the write now
    /// and the same call can work later; any other storage failure. Nothing is written on any
    /// error.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::{Timestamp, Duration};
    /// use memory_engine::types::lifecycle::{
    ///     Actor, BatchMode, Content, ImportEvent, ImportItem, ImportOutcome, NeutralRecord,
    ///     StopOutcome, Upload,
    /// };
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// let upload = Upload {
    ///     machine: "laptop".into(),
    ///     harness: "claude-code".into(),
    ///     client_version: "0.1.0".into(),
    ///     kind: "transcript".into(),
    ///     source: "projects/demo/s1.jsonl".into(),
    ///     received_at: Timestamp::now(),
    ///     home: "user:alice/project:demo".into(),
    ///     provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    ///     body_sha256: [9; 32],
    ///     census: serde_json::json!({ "lines": 1 }),
    ///     copy: false,
    /// };
    /// let stop = ImportItem::Event(ImportEvent {
    ///     event_id: "bf.4f6c.s".into(),
    ///     time: Timestamp::now() - Duration::days(30),
    ///     seq: 0,
    ///     body_sha256: [1; 32],
    ///     body_size: 120,
    ///     line: 7,
    ///     record: NeutralRecord {
    ///         session_id: "s1".into(),
    ///         actor: Actor::Main,
    ///         cwd: None,
    ///         harness_version: Some("2.1.296".into()),
    ///         content: Content::Stop {
    ///             outcome: StopOutcome::Completed,
    ///             message: Some("Shipped the flag.".into()),
    ///         },
    ///     },
    /// });
    ///
    /// let dry = engine.import_backfill(&upload, vec![stop.clone()], &[], BatchMode::DryRun).await?;
    /// assert!(!dry.committed);
    /// assert_eq!(dry.items[0].0, ImportOutcome::Stored);
    /// assert_eq!(dry.facts[0].outcome, "created");
    /// assert!(engine.list_active_facts(None).await?.is_empty(), "a dry run writes nothing");
    ///
    /// let write = BatchMode::Write { preview: dry.preview };
    /// assert!(engine.import_backfill(&upload, vec![stop], &[], write).await?.committed);
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn import_backfill(
        &self,
        upload: &Upload,
        items: Vec<ImportItem>,
        denylist: &[String],
        mode: BatchMode,
    ) -> Result<Imported> {
        let Ok((imported, _)) = self
            .import_backfill_from(upload, listed(upload, items), denylist, mode)
            .await?;
        Ok(imported)
    }

    /// Preview one backfill upload and sample the event texts it would store (#1170): the same
    /// dry run as [`import_backfill`](Self::import_backfill) with [`BatchMode::DryRun`], plus up
    /// to four prompts and four tool calls read from the texts the write would hold, after
    /// redaction.
    ///
    /// Each sample entry is one stored event's text, cut to 512 bytes and settled again after
    /// the cut, so it can be shorter (never longer) than the stored value; an entry whose cut
    /// does not settle is omitted. The eligible events are the store's `Stored` captures of a
    /// prompt or a tool call, a stub excluded; they are ranked by the SHA-256 of their stable
    /// event ID, the order key breaking a tie, and returned in order-key order. A batch with any
    /// collision writes nothing, so it samples nothing, as does a batch with no eligible event.
    ///
    /// The sample is review material only: it enters no key, no digest, no store call and no
    /// persisted row, so the returned [`Imported`] is the ordinary dry run's, preview included,
    /// and the write of it lands the effects it reports. Nothing here is logged.
    ///
    /// # Errors
    ///
    /// As [`import_backfill`](Self::import_backfill).
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::Timestamp;
    /// use memory_engine::types::lifecycle::{
    ///     Actor, BackfillEventSample, Content, ImportEvent, ImportItem, NeutralRecord, Upload,
    /// };
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// let upload = Upload {
    ///     machine: "laptop".into(),
    ///     harness: "claude-code".into(),
    ///     client_version: "0.1.0".into(),
    ///     kind: "transcript".into(),
    ///     source: "projects/demo/s1.jsonl".into(),
    ///     received_at: Timestamp::now(),
    ///     home: "user:alice/project:demo".into(),
    ///     provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    ///     body_sha256: [9; 32],
    ///     census: serde_json::json!({ "lines": 1 }),
    ///     copy: false,
    /// };
    /// let prompt = ImportItem::Event(ImportEvent {
    ///     event_id: "bf.4f6c.p".into(),
    ///     time: Timestamp::now(),
    ///     seq: 0,
    ///     body_sha256: [1; 32],
    ///     body_size: 120,
    ///     line: 7,
    ///     record: NeutralRecord {
    ///         session_id: "s1".into(),
    ///         actor: Actor::Main,
    ///         cwd: None,
    ///         harness_version: Some("2.1.296".into()),
    ///         content: Content::Prompt { text: Some("Add a flag.".into()) },
    ///     },
    /// });
    ///
    /// let (dry, sample) = engine
    ///     .preview_backfill_with_event_sample(&upload, vec![prompt], &[])
    ///     .await?;
    /// assert!(!dry.committed);
    /// assert_eq!(
    ///     sample,
    ///     [BackfillEventSample::Prompt { line: 7, text: "Add a flag.".into() }]
    /// );
    /// assert!(engine.list_active_facts(None).await?.is_empty(), "a dry run writes nothing");
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn preview_backfill_with_event_sample(
        &self,
        upload: &Upload,
        items: Vec<ImportItem>,
        denylist: &[String],
    ) -> Result<(Imported, Vec<BackfillEventSample>)> {
        let Ok(sampled) = self
            .import_backfill_from(upload, listed(upload, items), denylist, BatchMode::DryRun)
            .await?;
        Ok(sampled)
    }
    /// [`import_backfill`](Self::import_backfill) of items made one at a time (#1189), with the
    /// event sample of [`preview_backfill_with_event_sample`](Self::preview_backfill_with_event_sample).
    ///
    /// `source` runs on a blocking thread and hands each item to the sink it is given. The item
    /// is redacted, cut and bounded before the sink returns, so what is held is what the store
    /// would write, never the upload. `source` answers the upload's census:
    /// [`Upload::census`] is not read here. The sample is made on a dry run and is empty on a
    /// write.
    ///
    /// The inner error is `source`'s own: the upload cannot be read, and nothing was applied. It
    /// comes before the engine's errors, those below included; after one of those, the items
    /// `source` hands over are dropped.
    ///
    /// # Errors
    ///
    /// As [`import_backfill`](Self::import_backfill).
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::{FactType, Timestamp};
    /// use memory_engine::types::lifecycle::{
    ///     BatchMode, ImportItem, ImportMemory, ImportOutcome, MemoryItem, Upload,
    /// };
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// let upload = Upload {
    ///     machine: "laptop".into(),
    ///     harness: "claude-code".into(),
    ///     client_version: "0.1.0".into(),
    ///     kind: "memory-file".into(),
    ///     source: "memory/notes.txt".into(),
    ///     received_at: Timestamp::now(),
    ///     home: "user:alice/project:demo".into(),
    ///     provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    ///     body_sha256: [9; 32],
    ///     census: serde_json::Value::Null,
    ///     copy: false,
    /// };
    /// let notes = |sink: &mut dyn FnMut(ImportItem)| {
    ///     let mut lines = 0;
    ///     for text in "Use tabs.\nShip on Friday.".lines() {
    ///         lines += 1;
    ///         sink(ImportItem::Memory(ImportMemory {
    ///             event_id: format!("bf.m.{lines}"),
    ///             body_sha256: [lines; 32],
    ///             body_size: text.len() as u64,
    ///             item: MemoryItem {
    ///                 text: text.into(),
    ///                 fact_type: FactType::Semantic,
    ///                 importance: 0.5,
    ///                 time: Timestamp::now(),
    ///                 metadata: serde_json::json!({}),
    ///             },
    ///         }));
    ///     }
    ///     Ok::<_, &str>(serde_json::json!({ "lines": lines }))
    /// };
    /// let (dry, _) = engine
    ///     .import_backfill_from(&upload, notes, &[], BatchMode::DryRun)
    ///     .await?
    ///     .expect("the notes can be read");
    /// assert_eq!(dry.census["lines"], 2);
    /// assert!(dry.items.iter().all(|(outcome, _)| *outcome == ImportOutcome::Stored));
    ///
    /// let unreadable = |_: &mut dyn FnMut(ImportItem)| Err("not a note");
    /// let answer = engine
    ///     .import_backfill_from(&upload, unreadable, &[], BatchMode::DryRun)
    ///     .await?;
    /// assert_eq!(answer.unwrap_err(), "not a note");
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn import_backfill_from<S, E>(
        &self,
        upload: &Upload,
        source: S,
        denylist: &[String],
        mode: BatchMode,
    ) -> Result<std::result::Result<(Imported, Vec<BackfillEventSample>), E>>
    where
        S: FnOnce(&mut dyn FnMut(ImportItem)) -> std::result::Result<Value, E> + Send + 'static,
        E: Send + 'static,
    {
        // Answered after the source: an upload that cannot be read says so first.
        let refused = self.ensure_open().and_then(|()| self.ensure_writable());
        let (machine, received_at) = (upload.machine.clone(), upload.received_at);
        let (upload, denylist) = (upload.clone(), self.literals(denylist).into_owned());
        let prepared =
            tokio::task::spawn_blocking(move || prepare_upload(upload, source, &denylist, refused))
                .await
                .map_err(spawn_join_err)??;
        let PreparedUpload {
            source,
            census,
            context,
            items: mut prepared,
        } = match prepared {
            Ok(prepared) => prepared,
            Err(unread) => return Ok(Err(unread)),
        };
        let keyed: Arc<[Keyed]> = prepared.iter_mut().filter_map(Prepared::take).collect();
        let batch = self
            .storage
            .record_deliveries(&machine, received_at, Arc::clone(&keyed), context, mode)
            .await?;

        let sample = match mode {
            BatchMode::DryRun => sample_of(&prepared, &keyed, &batch.applied),
            BatchMode::Write { .. } => Vec::new(),
        };
        let mut applied = batch.applied.into_iter();
        let (mut items, mut facts) = (Vec::new(), Vec::new());
        let (mut found, mut stubbed, mut queued) = (0, 0, false);
        let mut chains = Vec::new();
        for p in prepared {
            let outcome = match p.write {
                Err(Unstored::Refused(reason)) => ImportOutcome::Refused(reason),
                Err(Unstored::Skipped(reason)) => ImportOutcome::Skipped(reason),
                Ok(_) => match applied.next() {
                    Some(Applied::Stored {
                        fact,
                        reinforced,
                        chain,
                        ..
                    }) => {
                        found += p.found;
                        stubbed += p.stubbed;
                        queued |= fact.is_some() && !reinforced;
                        chains.push(chain);
                        if let Some(mut made) = p.fact {
                            made.outcome = match (fact, reinforced) {
                                (None, _) => "blocked",
                                (Some(_), true) => "reinforced",
                                (Some(_), false) => "created",
                            };
                            facts.push(made);
                        }
                        ImportOutcome::Stored
                    }
                    Some(Applied::Duplicate) => ImportOutcome::Duplicate,
                    Some(Applied::Collision) => ImportOutcome::Collision,
                    Some(Applied::LiveOverlap) => ImportOutcome::LiveOverlap,
                    Some(Applied::Superseded) => ImportOutcome::Superseded,
                    other => {
                        return Err(MemoryError::Internal(format!(
                            "the store answered an imported item with {other:?}"
                        )));
                    }
                },
            };
            items.push((outcome, p.summary));
        }
        if batch.committed {
            for chain in chains {
                me_index::insert_scope_chain(&self.scope_tree, chain);
            }
            // A kept prompt waits for its vector too (#1339).
            let prompts = keyed
                .iter()
                .any(|item| matches!(&item.write, DeliveryWrite::Capture(c) if c.prompt.is_some()));
            if queued || prompts {
                self.embed_work.notify_one();
            }
            self.tally(found, stubbed).await;
        }
        Ok(Ok((
            Imported {
                committed: batch.committed,
                preview: batch.preview,
                source,
                census,
                items,
                facts,
                live_since: batch.live_since,
                held_by: batch.held_by,
                found,
                stubbed,
            },
            sample,
        )))
    }
}

/// Items already collected, as the source of an upload that carries its own census.
fn listed(
    upload: &Upload,
    items: Vec<ImportItem>,
) -> impl FnOnce(&mut dyn FnMut(ImportItem)) -> std::result::Result<Value, Infallible> + Send + 'static
{
    let census = upload.census.clone();
    move |sink| {
        items.into_iter().for_each(sink);
        Ok(census)
    }
}

/// How many entries of each kind a sample holds (#1170).
const SAMPLE_PER_KIND: usize = 4;

/// One eligible event of a sample: its prepared item, its kind, and the two ranking keys.
struct Candidate<'a> {
    prepared: &'a Prepared,
    payload: &'a Value,
    kind: Kind,
    digest: [u8; 32],
    key: OrderKey,
}

/// Whether a stored capture holds a text to sample, before the bounded cut: a prompt's stored
/// text, or a tool's stored result or non-null input. An event with none never takes a slot.
fn has_text(payload: &Value, kind: Kind) -> bool {
    match kind {
        Kind::Prompt => payload
            .get("prompt")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty()),
        Kind::ToolUse => {
            payload
                .get("result")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
                || payload.get("input").is_some_and(|input| !input.is_null())
        }
        _ => false,
    }
}

/// Keep the best `SAMPLE_PER_KIND` candidates of one kind, ordered by digest then order key: the
/// scan holds four at a time, whatever the upload's size, instead of every eligible event.
fn keep_best<'a>(kept: &mut Vec<Candidate<'a>>, candidate: Candidate<'a>) {
    let at = kept.partition_point(|k| (k.digest, &k.key) < (candidate.digest, &candidate.key));
    if at < SAMPLE_PER_KIND {
        kept.insert(at, candidate);
        kept.truncate(SAMPLE_PER_KIND);
    }
}

/// The sampled event texts of one batch (#1170): the store's `Stored` captures of a prompt or a
/// tool call that hold a text, none of them a stub, ranked by the SHA-256 of their stable event ID
/// with the order key breaking a tie. It keeps the four lowest-ranked of each kind and returns
/// them in order-key order. A batch with any collision writes nothing, so it samples nothing.
fn sample_of(
    prepared: &[Prepared],
    keyed: &[Keyed],
    applied: &[Applied],
) -> Vec<BackfillEventSample> {
    if applied
        .iter()
        .any(|outcome| matches!(outcome, Applied::Collision))
    {
        return Vec::new();
    }
    let mut outcomes = keyed.iter().zip(applied);
    let (mut prompts, mut tools): (Vec<Candidate>, Vec<Candidate>) = (Vec::new(), Vec::new());
    for p in prepared {
        if p.write.is_err() {
            continue;
        }
        let Some((keyed, outcome)) = outcomes.next() else {
            break;
        };
        if !matches!(outcome, Applied::Stored { .. }) {
            continue;
        }
        let DeliveryWrite::Capture(capture) = &keyed.write else {
            continue;
        };
        if p.stubbed > 0 || !matches!(capture.kind, Kind::Prompt | Kind::ToolUse) {
            continue;
        }
        if !has_text(&capture.event.payload, capture.kind) {
            continue;
        }
        let Some(key) = p.key.clone() else { continue };
        let digest: [u8; 32] = Sha256::digest(keyed.event_id.as_bytes()).into();
        let kept = match capture.kind {
            Kind::Prompt => &mut prompts,
            _ => &mut tools,
        };
        keep_best(
            kept,
            Candidate {
                prepared: p,
                payload: &capture.event.payload,
                kind: capture.kind,
                digest,
                key,
            },
        );
    }
    let mut kept: Vec<Candidate> = prompts.into_iter().chain(tools).collect();
    kept.sort_by(|a, b| a.key.cmp(&b.key));
    kept.iter()
        .filter_map(|c| sample_entry(c.prepared, c.payload, c.kind))
        .collect()
}

/// One retained candidate as its sample entry: the stored text, settled after the cut, or `None`
/// when it does not settle — the whole entry, never an unsettled prefix or a partial pair.
fn sample_entry(p: &Prepared, payload: &Value, kind: Kind) -> Option<BackfillEventSample> {
    let line = p.summary.line?;
    let settled = |text: &str| redact::settled_cut(text).ok();
    match kind {
        Kind::Prompt => {
            let text = payload.get("prompt")?.as_str()?;
            if text.is_empty() {
                return None;
            }
            Some(BackfillEventSample::Prompt {
                line,
                text: settled(text)?,
            })
        }
        Kind::ToolUse => {
            let input = match payload.get("input").filter(|input| !input.is_null()) {
                Some(Value::String(text)) => Some(settled(text)?),
                Some(structured) => Some(settled(&structured.to_string())?),
                None => None,
            };
            let result = match payload
                .get("result")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                Some(text) => Some(settled(text)?),
                None => None,
            };
            if input.is_none() && result.is_none() {
                return None;
            }
            Some(BackfillEventSample::ToolUse {
                line,
                input,
                result,
            })
        }
        _ => None,
    }
}

/// An upload ready for the store: its stored source, its census, the context its preview starts
/// from, and its items in order-key order.
struct PreparedUpload {
    source: String,
    census: Value,
    context: [u8; 32],
    items: Vec<Prepared>,
}

/// Redact and bound every item as `items` hands it over, sort them by order key, and digest their
/// effects. Redaction is blocking work. The inner error is `items`' own, and comes before any
/// other: the engine's (`refused`), the source's redaction, or an item's.
fn prepare_upload<E>(
    mut upload: Upload,
    items: impl FnOnce(&mut dyn FnMut(ImportItem)) -> std::result::Result<Value, E>,
    denylist: &[String],
    refused: Result<()>,
) -> Result<std::result::Result<PreparedUpload, E>> {
    let scrubbed = refused.and_then(|()| redact::scrub_with(&upload.source, denylist));
    let ((source, source_found), mut failed) = match scrubbed {
        Ok(scrubbed) => (scrubbed, None),
        Err(e) => (Default::default(), Some(e)),
    };
    let origin = if upload.copy {
        Origin::Copy(&upload.kind)
    } else {
        Origin::Backfill
    };
    let mut prepared = Vec::new();
    let census = items(&mut |item| {
        if failed.is_some() {
            return;
        }
        let item = match item {
            ImportItem::Event(event) => prepare_event(&upload, event, denylist, origin),
            ImportItem::Memory(memory) => {
                prepare_memory(&upload, &source, source_found, memory, denylist, origin)
            }
        };
        match item {
            Ok(item) => prepared.push(item),
            Err(e) => failed = Some(e),
        }
    });
    let census = match census {
        Ok(census) => census,
        Err(unread) => return Ok(Err(unread)),
    };
    if let Some(e) = failed {
        return Err(e);
    }
    upload.census = census;
    prepared.sort_by(|a, b| a.key.cmp(&b.key));
    let context = context_digest(&upload, &source, denylist, &prepared)?;
    Ok(Ok(PreparedUpload {
        source,
        census: upload.census,
        context,
        items: prepared,
    }))
}

fn prepare_event(
    upload: &Upload,
    event: ImportEvent,
    denylist: &[String],
    origin: Origin<'_>,
) -> Result<Prepared> {
    let ImportEvent {
        event_id,
        time,
        seq,
        body_sha256,
        body_size,
        line,
        record,
    } = event;
    let kind = record.content.kind();
    let key = Some(OrderKey {
        time,
        seq,
        event_id: event_id.clone(),
    });
    let mut summary = ItemSummary {
        event_id: event_id.clone(),
        line: Some(line),
        kind: kind.as_str(),
        actor: Some(match record.actor {
            Actor::Main => "main",
            Actor::Subagent { .. } => "subagent",
        }),
        session_id: Some(record.session_id.clone()),
        time,
        tool: None,
        outcome: None,
        stub: None,
        placeholders: BTreeMap::new(),
    };
    let delivery = Delivery {
        machine: upload.machine.clone(),
        event_id,
        time,
        seq,
        harness: upload.harness.clone(),
        client_version: upload.client_version.clone(),
        body_sha256,
        body_size,
        received_at: upload.received_at,
        home: upload.home.clone(),
        provenance: upload.provenance.clone(),
    };
    // Before the invariants: a record the capture contract does not keep writes nothing, so the
    // bounds on what is written do not apply to it (#1171).
    if let Some(reason) = not_captured(&record) {
        return Ok(Prepared::untaken(key, summary, Unstored::Skipped(reason)));
    }
    if let Some(reason) =
        delivery_off_invariants(&delivery).or_else(|| record_off_invariants(&record))
    {
        return Ok(Prepared::untaken(key, summary, Unstored::Refused(reason)));
    }
    let capture = Capture { denylist, origin };
    let (write, found, stubbed) = match prepare(&delivery, record, &capture) {
        Ok(Plan::Write {
            write: DeliveryWrite::Capture(write),
            found,
            stubbed,
        }) => (write, found, stubbed),
        Ok(Plan::Refuse(reason)) => {
            return Ok(Prepared::untaken(key, summary, Unstored::Refused(reason)));
        }
        // Unreachable since the item is skipped above `prepare`; kept so the match is exhaustive
        // over `Plan`, and it maps to the same disposition should the two ever disagree.
        Ok(Plan::Skip(reason)) => {
            return Ok(Prepared::untaken(key, summary, Unstored::Skipped(reason)));
        }
        Ok(Plan::Write { .. }) => {
            return Err(MemoryError::Internal(
                "a record was prepared as another write than a capture".into(),
            ));
        }
        Err(MemoryError::Conflict(ConflictError::Redaction(_))) => {
            return Ok(Prepared::untaken(
                key,
                summary,
                Unstored::Refused(UNSETTLED),
            ));
        }
        Err(e) => return Err(e),
    };
    summarize(&mut summary, &write.event.payload, stubbed > 0);
    let capture = if kind == Kind::Stop {
        "final_message"
    } else {
        "compaction_summary"
    };
    let fact = write
        .fact
        .as_ref()
        .map(|fact| preview_of(&delivery.event_id, capture, upload, fact, None));
    Ok(Prepared {
        key,
        summary,
        write: Ok(Keyed {
            event_id: delivery.event_id,
            body_sha256,
            write: DeliveryWrite::Capture(write),
        }),
        fact,
        found,
        stubbed,
    })
}

/// What the report says of a captured event, read from its redacted payload.
fn summarize(summary: &mut ItemSummary, payload: &Value, stub: bool) {
    let text = |member: &str| {
        payload
            .get(member)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    if summary.kind == Kind::ToolUse.as_str() {
        summary.tool = text("tool");
        if stub {
            summary.stub = payload["input"]["sensitive_path"]
                .as_str()
                .map(str::to_owned);
        }
    }
    summary.outcome = text("outcome");
    count_placeholders(payload, &mut summary.placeholders);
}

/// One native memory of `machine`, redacted and within the write limits, with how many secrets it
/// lost; or why it cannot be stored.
pub(super) fn memory_fact(
    item: MemoryItem,
    machine: &str,
    received_at: Timestamp,
    denylist: &[String],
) -> Result<std::result::Result<(NewFact, u64), &'static str>> {
    let mut metadata = item.metadata;
    let scrubbed = redact::scrub_with(&item.text, denylist).and_then(|(text, found)| {
        let names = redact::scrub_metadata(&mut metadata, denylist, METADATA_NAMES)?;
        Ok((text, found + names))
    });
    let (text, found) = match scrubbed {
        Ok(scrubbed) => scrubbed,
        Err(MemoryError::Conflict(ConflictError::Redaction(_))) => return Ok(Err(UNSETTLED)),
        Err(e) => return Err(e),
    };
    if check_str_size(&text, "fact content").is_err()
        || check_json_size(&metadata, "fact metadata").is_err()
    {
        return Ok(Err("the memory is over the write limit"));
    }
    if me_ingest::validate_importance(Some(item.importance)).is_err() {
        return Ok(Err("the memory's importance is outside [0, 1]"));
    }
    if let Value::Object(members) = &mut metadata {
        members.insert("machine".to_owned(), json!(machine));
    }
    let fact = NewFact::builder(text, Vec::new(), item.fact_type)
        .base_importance(item.importance)
        .t_created(item.time)
        .t_valid(item.time.min(received_at))
        .metadata(metadata)
        .build();
    Ok(Ok((fact, found)))
}

fn prepare_memory(
    upload: &Upload,
    source: &str,
    source_found: u64,
    memory: ImportMemory,
    denylist: &[String],
    origin: Origin<'_>,
) -> Result<Prepared> {
    let ImportMemory {
        event_id,
        body_sha256,
        item,
        ..
    } = memory;
    let mut summary = ItemSummary {
        event_id: event_id.clone(),
        line: None,
        kind: "memory",
        actor: None,
        session_id: None,
        time: item.time,
        tool: None,
        outcome: None,
        stub: None,
        placeholders: BTreeMap::new(),
    };
    if holds_a_token(&event_id) {
        let why = Unstored::Refused("the event ID holds a machine token");
        return Ok(Prepared::untaken(None, summary, why));
    }
    let prepared = memory_fact(item, &upload.machine, upload.received_at, denylist)?;
    let (fact, found) = match prepared {
        Ok(prepared) => prepared,
        Err(why) => {
            return Ok(Prepared::untaken(None, summary, Unstored::Refused(why)));
        }
    };
    let mut payload = json!({
        "machine": upload.machine,
        "kind": upload.kind,
        "source": source,
        "harness": upload.harness,
        "client_version": upload.client_version,
        redact::PROVENANCE_KEY: upload.provenance,
    });
    let payload_found = redact::scrub_capture_payload(&mut payload, denylist)?;
    let hint = (fact.metadata.get("memory_type").and_then(Value::as_str) == Some("user"))
        .then_some("set_level");
    count_placeholders(&payload, &mut summary.placeholders);
    count_placeholders(
        &json!([fact.content, fact.metadata]),
        &mut summary.placeholders,
    );
    let preview = preview_of(&event_id, "memory", upload, &fact, hint);
    let event = NewEvent {
        timestamp: fact.t_created,
        event_type: EventType::SystemEvent,
        payload,
        source: origin.source().to_owned(),
        session_id: None,
        scope_id: 1,
        origin_node_id: BACKFILL.to_owned(),
        sequence_id: 0,
        created_at: Some(upload.received_at),
    };
    Ok(Prepared {
        key: None,
        summary,
        write: Ok(Keyed {
            event_id,
            body_sha256,
            write: DeliveryWrite::Memory(Box::new(MemoryWrite {
                home: upload.home.clone(),
                event,
                fact,
            })),
        }),
        fact: Some(preview),
        found: found + source_found + payload_found,
        stubbed: 0,
    })
}

/// What the report shows of a memory before the store says what became of it.
fn preview_of(
    event_id: &str,
    capture: &'static str,
    upload: &Upload,
    fact: &NewFact,
    hint: Option<&'static str>,
) -> FactPreview {
    FactPreview {
        event_id: event_id.to_owned(),
        capture,
        fact_type: fact.fact_type,
        home: upload.home.clone(),
        t_created: fact.t_created,
        outcome: "created",
        hint,
        preview: redact::cut(&fact.content).to_owned(),
        importance: fact.base_importance,
    }
}

/// Count each `[REDACTED:<rule>]` placeholder of `value`'s strings, by rule.
fn count_placeholders(value: &Value, counts: &mut BTreeMap<String, u64>) {
    const OPEN: &str = "[REDACTED:";
    match value {
        Value::String(text) => {
            let mut rest = text.as_str();
            while let Some(at) = rest.find(OPEN) {
                rest = &rest[at + OPEN.len()..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                    .unwrap_or(rest.len());
                if end > 0 && rest[end..].starts_with(']') {
                    *counts.entry(rest[..end].to_owned()).or_default() += 1;
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|v| count_placeholders(v, counts)),
        Value::Object(members) => members.values().for_each(|v| count_placeholders(v, counts)),
        _ => {}
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn time(at: Timestamp) -> String {
    at.to_utc_micros()
}

/// The SHA-256 of the canonical JSON (`serde_json` sorts object keys) of every effect the upload
/// would write, the stored items' and the upload's own, and of everything its report shows
/// beside them (the body's digest, the reader's census, the refused items), but never a receipt
/// time: a dry run and its write agree when nothing changed, and any change of the body or of an
/// effect-bearing input changes it.
fn context_digest(
    upload: &Upload,
    source: &str,
    denylist: &[String],
    prepared: &[Prepared],
) -> Result<[u8; 32]> {
    let mut literals: Vec<&str> = denylist.iter().map(String::as_str).collect();
    literals.sort_unstable();
    let refused: Vec<Value> = prepared
        .iter()
        .filter_map(|p| match p.write.as_ref().err() {
            Some(Unstored::Refused(reason)) => Some(json!([p.summary.event_id, reason])),
            _ => None,
        })
        .collect();
    // A skip is not an effect, but it is not an absence either: the preview binds which items the
    // capture contract set aside, so a dry run and its write agree on that too.
    let skipped: Vec<Value> = prepared
        .iter()
        .filter_map(|p| match p.write.as_ref().err() {
            Some(Unstored::Skipped(reason)) => Some(json!([p.summary.event_id, reason])),
            _ => None,
        })
        .collect();
    let context = Context {
        body: hex(&upload.body_sha256),
        census: &upload.census,
        denylist: hex(&Sha256::digest(json!(literals).to_string().as_bytes())),
        items: prepared,
        kind: &upload.kind,
        provenance: &upload.provenance,
        refused,
        skipped,
        source,
    };
    Ok(json_digest(&context)?.0)
}

/// What [`context_digest`] is taken over. The members are in the order of their names, as a
/// `serde_json` object writes them: another order is another digest.
#[derive(Serialize)]
struct Context<'a> {
    body: String,
    census: &'a Value,
    denylist: String,
    #[serde(serialize_with = "each_effect")]
    items: &'a [Prepared],
    kind: &'a str,
    provenance: &'a Value,
    refused: Vec<Value>,
    skipped: Vec<Value>,
    source: &'a str,
}

/// The effects of the items to write, each made as it is written: never all held (#1189).
fn each_effect<S: Serializer>(
    items: &&[Prepared],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    let mut seq = serializer.serialize_seq(None)?;
    for item in items.iter().filter_map(|p| p.write.as_ref().ok()) {
        seq.serialize_element(&effects(item).map_err(S::Error::custom)?)?;
    }
    seq.end()
}

fn effects(item: &Keyed) -> Result<Value> {
    let (key, home, event, fact) = match &item.write {
        DeliveryWrite::Capture(capture) => (
            Some(capture.key.to_text()),
            &capture.home,
            &capture.event,
            capture.fact.as_ref(),
        ),
        DeliveryWrite::Memory(memory) => (None, &memory.home, &memory.event, Some(&memory.fact)),
        DeliveryWrite::Check | DeliveryWrite::Quarantine(_) | DeliveryWrite::Skip(_) => {
            return Err(MemoryError::Internal(
                "an imported item is a capture or a memory".into(),
            ));
        }
    };
    Ok(json!({
        "event_id": item.event_id,
        "digest": hex(&item.body_sha256),
        "key": key,
        "home": home,
        "event": {
            "timestamp": time(event.timestamp),
            "event_type": serde_json::to_value(&event.event_type)?,
            "source": event.source,
            "origin_node_id": event.origin_node_id,
            "session_id": event.session_id,
            "payload": event.payload,
        },
        "fact": fact.map(|fact| json!({
            "text": fact.content,
            "type": fact.fact_type.to_string(),
            // Not t_valid: the earlier of t_created and the receipt, and the preview never holds a
            // receipt time (#1153).
            "t_created": time(fact.t_created),
            "importance": fact.base_importance,
            "metadata": fact.metadata,
        })),
    }))
}
