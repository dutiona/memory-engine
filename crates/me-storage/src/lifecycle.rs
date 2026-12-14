//! The lifecycle route's store (#1025, ADR-0020 §3, §5): record one delivery with its effects in
//! one transaction, and end the segments of sessions that went quiet.

use async_trait::async_trait;
use me_types::types::Timestamp;

use me_types::error::Result;
use me_types::types::lifecycle::{Applied, Batch, BatchMode, DeliveryWrite, Injection, Keyed};

/// The row [`Lifecycle::record_injection_or`] writes instead of its first when `serve` answers
/// false.
pub struct Otherwise {
    /// The row written when `serve` answers false.
    pub row: Injection,
    /// Called once, after the write lock is held and before anything is written: `true` writes
    /// the first row, `false` this one.
    pub serve: Box<dyn FnOnce() -> bool + Send>,
    /// Called once under the write lock, after the decision, whichever row is written (served,
    /// otherwise, or the stale abstain): the store records its answer, in milliseconds, as the
    /// row's `settings.ended_ms.lock` (ADR-0020 §9), when `settings` is an object whose
    /// `ended_ms` is absent or an object, as every session-start row's is. Any other shape is
    /// written unchanged, never refused: the row records what was served. A number, so nothing it
    /// returns bypasses the row's redaction.
    pub locked: Box<dyn FnOnce() -> u64 + Send>,
    /// The facts the first row serves. Under the write lock, before `serve`, each must still be
    /// unexpired and valid at that moment; if one is not, `serve` is never called and this row is
    /// written. The forget and supersede writers take the same lock, so the check is the read's
    /// linearization point (#1237).
    pub facts: Vec<i64>,
}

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
    /// [`Applied::Duplicate`] (same digest) or [`Applied::Collision`] (another) and writes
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
        items: Vec<Keyed>,
        context: [u8; 32],
        mode: BatchMode,
    ) -> Result<Batch>;

    /// End, as idle, every open segment whose latest event was received before `idle_before`,
    /// in one transaction; returns how many. A second call ends none of them again.
    async fn end_idle_segments(&self, idle_before: Timestamp, now: Timestamp) -> Result<usize>;

    /// Record what a session-start read served (ADR-0020 section 9), once per
    /// `(machine, event_id)`: `Ok(true)` when it is written, `Ok(false)` when the key is held and
    /// nothing changed. The first read wins and its row is never replaced.
    ///
    /// # Contract
    ///
    /// `Ok ⟹ committed whole; Err ⟹ store unchanged`.
    async fn record_injection(&self, injection: &Injection) -> Result<bool>;

    /// [`record_injection`](Self::record_injection) with a decision taken under the write lock:
    /// the lock is taken first, then `otherwise.serve` is called, and its answer picks the row
    /// written. A caller whose answer was settled while it waited for the lock writes the row
    /// that matches it.
    async fn record_injection_or(
        &self,
        injection: &Injection,
        otherwise: Otherwise,
    ) -> Result<bool>;

    /// The earliest tool capture, by order key, that a receipt links to each call touched by
    /// `rows`, as `(call row, tool row)` pairs in call-row order: only a capture whose payload
    /// carries no verified link of its own (a *legacy* link, written before the capture kept it).
    ///
    /// A row touches a call when it is `machine`'s MCP call record, or when it is a capture of
    /// `machine` whose receipt names one. A link counts when the capture is a tool call of
    /// `machine` stored after the call record. Every legacy link of the call counts, whether
    /// or not its capture is in `rows`.
    async fn legacy_call_links(&self, machine: &str, rows: &[i64]) -> Result<Vec<(i64, i64)>>;

    /// Whether `(machine, event_id)` already has an injection row.
    async fn injection_held(&self, machine: &str, event_id: &str) -> Result<bool>;
}
