//! The lifecycle route's store (#1025, ADR-0020 §3, §5): record one delivery with its effects in
//! one transaction, and end the segments of sessions that went quiet.

use async_trait::async_trait;
use me_types::types::Timestamp;

use me_types::error::Result;
use me_types::types::lifecycle::{
    Applied, Batch, BatchMode, DeliveryWrite, FolderApplied, FolderWrite, Injection,
    InjectionStanding, Keyed,
};
use me_types::types::nightly::{HomeSignal, SegmentWork};

/// Idempotent delivery of harness events.
///
/// # Errors
/// Every method returns [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a
/// backend failure: [`StorageError::Unavailable`](me_types::error::StorageError::Unavailable)
/// when the store cannot take a write now and the same call can work later, `Backend` otherwise.
/// A write on a read-only backend returns
/// [`MemoryError::ReadOnly`](me_types::error::MemoryError::ReadOnly).
#[async_trait]
pub trait Lifecycle: Send + Sync {
    /// Record the delivery `(machine, event_id)` with the SHA-256 of its body, and what
    /// [`DeliveryWrite`] carries, in one transaction.
    ///
    /// The key is read first, under the write lock: a held key answers
    /// [`Applied::Duplicate`] (same digest, or an imported subagent entry read from the
    /// other file that records it) or [`Applied::Collision`] (another) and writes
    /// nothing, whatever `write` holds. Otherwise `write` is applied: [`DeliveryWrite::Check`]
    /// answers [`Applied::Absent`] and writes nothing; a quarantine stores its metadata under
    /// the key; a capture stores the event, its activity, its memory (queued for its vector) and
    /// the receipt that links it to the call record it names, and steps its session's segments
    /// by ADR-0020 §5. Every time written is `received_at` or `now`, never the backend's clock.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ committed whole; Err ⟹ store unchanged`.
    async fn record_delivery(
        &self,
        machine: &str,
        event_id: &str,
        body_sha256: &[u8; 32],
        received_at: Timestamp,
        write: DeliveryWrite,
    ) -> Result<Applied>;

    /// Record an upload's `items` for `machine`, received at `received_at`, in one transaction
    /// (#1026).
    ///
    /// The transaction takes the write lock first, then reads, once per session of the batch's
    /// captures, the first live event of that session and `machine` (an event whose `source` is
    /// `lifecycle`, by order key), and the `(source, actor, kind)` of that session's events of
    /// `machine` whose `source` is neither the capture's own nor `lifecycle`: the other imports
    /// (#1117). Their sources, with `lifecycle` for a session captured live, are the batch's
    /// `held_by`. Each item is then applied as [`record_delivery`] applies one, in item order:
    /// its key first, a key an earlier item of the batch wrote included ([`Applied::Duplicate`]
    /// or [`Applied::Collision`]); then a capture at or after its session's first live event is
    /// [`Applied::LiveOverlap`] and writes nothing. A plugin store's copy
    /// ([`CaptureWrite::copy`](me_types::types::lifecycle::CaptureWrite::copy)) is
    /// [`Applied::LiveOverlap`] from 60 s before that event, and otherwise
    /// [`Applied::Superseded`] when another import holds its actor and kind in the session; a
    /// copy never yields to its own source, and nothing yields to a copy. Otherwise the item is
    /// stored. A memory is filed under its home with its event, blocked by a tombstone
    /// of its text, reinforcing an active twin in its home, or queued for its vector.
    ///
    /// The batch's preview is [`preview_digest`](me_types::types::lifecycle::preview_digest) of
    /// `context` and the outcomes. A [`BatchMode::DryRun`] rolls back; a [`BatchMode::Write`]
    /// commits only when no item collided and its preview is the batch's, and rolls back
    /// otherwise. Every time written is `received_at`, never the backend's clock.
    ///
    /// [`record_delivery`]: Lifecycle::record_delivery
    ///
    /// # Contract
    ///
    /// `Ok` with `committed` ⟹ committed whole; any other answer ⟹ store unchanged. Every item
    /// has its outcome, a collision included.
    async fn record_deliveries(
        &self,
        machine: &str,
        received_at: Timestamp,
        items: std::sync::Arc<[Keyed]>,
        context: [u8; 32],
        mode: BatchMode,
    ) -> Result<Batch>;

    /// Bring the memories of one memory folder in step with its files, in one transaction (#1432).
    ///
    /// A file's current memories are the active ones of the Home whose `source` is
    /// [`MEMORY_FILE`](me_types::types::MEMORY_FILE) or
    /// [`MEMORY_DIR`](me_types::types::MEMORY_DIR), whose `machine` is the folder's, whose
    /// `folder` is this one or missing, as on a one-time import's, and whose `file` is the file's
    /// name; nothing else is read or changed. A file whose text, type and
    /// description one of them holds keeps it, and a one-time import's gets the new `source`.
    /// Any other file's memory is stored and queued for its vector, and takes the place of the
    /// current one: that one expires, with a `supersedes` edge. What no file accounts for
    /// expires. A file that cannot be stored, or whose text a forget blocks, is refused and
    /// its current memories stay. No twin is reinforced: each machine keeps its own.
    ///
    /// A folder that the store last saw in another Home has left it, as when its repository gets
    /// another remote: its memories there expire too.
    ///
    /// A sending older than the last one applied for the folder does nothing. The
    /// event is stored only when a memory changed. The machine's [`MachineFolders`] is written
    /// in the same transaction.
    ///
    /// [`MachineFolders`]: me_types::types::lifecycle::MachineFolders
    ///
    /// # Contract
    ///
    /// `Ok ⟹ committed whole; Err ⟹ store unchanged`.
    async fn sync_memory_folder(&self, folder: FolderWrite) -> Result<FolderApplied>;

    /// End, as idle, every open segment whose latest event was received before `idle_before`,
    /// in one transaction; returns how many. A second call ends none of them again.
    async fn end_idle_segments(&self, idle_before: Timestamp, now: Timestamp) -> Result<usize>;

    /// The IDs of the ended segments the nightly job has not marked (#1289), in ID order.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a backend failure.
    async fn pending_segments(&self) -> Result<Vec<i64>>;

    /// What the segments of `listed` that belong to the session and machine of segment `id` ask
    /// of the nightly job (#1289, #1397), in ID order: for each, the Homes of its events and of
    /// the active memories made from them, whether one of those memories still waits for its
    /// vector, and whether it ended without a summary.
    ///
    /// The session's events are read once, whatever the number of its segments. `listed` is the
    /// caller's one reading of [`pending_segments`](Self::pending_segments): a segment's mark is
    /// not looked at again, so a run takes exactly what it listed.
    ///
    /// A segment's events are those of its session and machine whose order key lies within its
    /// bounds, a late one included. A memory is made from one of them when it names the event,
    /// or the call record the event's receipt links.
    ///
    /// # Errors
    ///
    /// [`MemoryError::NotFound`](me_types::error::MemoryError::NotFound) when no segment has
    /// the ID `id`.
    async fn session_work(&self, id: i64, listed: &[i64]) -> Result<Vec<SegmentWork>>;

    /// What the nightly job orders `homes` by (#1366), one entry per Home, in the order given.
    ///
    /// `served_at` is the latest read of a session start whose served items name a memory of
    /// the Home: an item names its memory under `fact`, an item with no integer there is
    /// ignored, and the candidates are never read. `how_to` says whether the Home holds an
    /// active memory with a how-to tag and no `dream_cycle` mark.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Storage`](me_types::error::MemoryError::Storage) on a backend failure.
    async fn nightly_signals(&self, homes: &[i64]) -> Result<Vec<HomeSignal>>;

    /// Record what a session-start read served (ADR-0020 section 9), once per
    /// `(machine, event_id)`: `Ok(true)` when it is written, `Ok(false)` when the key is held and
    /// nothing changed. The first read wins and its row is never replaced.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ committed whole; Err ⟹ store unchanged`.
    async fn record_injection(&self, injection: &Injection) -> Result<bool>;

    /// The earliest tool capture, by order key, that a receipt links to each call touched by
    /// `rows`, as `(call row, tool row)` pairs in call-row order: only a capture whose payload
    /// carries no verified link of its own (a *legacy* link, written before the capture kept it).
    ///
    /// A row touches a call when it is `machine`'s MCP call record, or when it is a capture of
    /// `machine` whose receipt names one. A link counts when the capture is a tool call of
    /// `machine` stored after the call record. Every legacy link of the call counts, whether
    /// or not its capture is in `rows`.
    async fn legacy_call_links(&self, machine: &str, rows: &[i64]) -> Result<Vec<(i64, i64)>>;

    /// Whether `(machine, event_id)` already has an injection row, and how many of `facts` no
    /// longer hold (expired, not valid now, or absent; a repeated ID counts once). Both come from
    /// one snapshot, taken without the write lock: it is the session-start read's linearization
    /// point (ADR-0020 section 10), so a forget committed before it is seen.
    async fn injection_standing(
        &self,
        machine: &str,
        event_id: &str,
        facts: &[i64],
    ) -> Result<InjectionStanding>;
}
