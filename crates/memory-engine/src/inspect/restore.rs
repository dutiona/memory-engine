//! Restore engine state from a snapshot (JSON or `SQLite` backup).
//!
//! Complements the export side in [`super::dump`]. Import always targets a fresh
//! (empty) database — no merge/additive semantics.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use rusqlite::{Connection, Transaction};

use crate::error::{ConflictError, MemoryError, MigrationError, Result, StorageError};
use crate::store::events::event_type_to_str;
use crate::store::lineage::LineageStore;
use crate::store::schema::{STORAGE_EPOCH, set_config};
use crate::store::serialize_embedding;

use me_types::types::inspect::SNAPSHOT_SCHEMA_VERSION;

use super::types::EngineSnapshot;

/// Config keys managed by `init_schema`/`migrate` — never imported from snapshots.
///
/// `embedding_meta` is the pre-#622 legacy identity key. It no longer exists as a live
/// config row (the identity moved to the `embedding_spaces` table), so it must not be
/// copied back into `config`; an old snapshot's value is handled explicitly when restoring
/// the registry (see the embedding-space restore step). The store's dimension
/// ([`STORE_DIM`](crate::store::embedding_meta::STORE_DIM)) is recorded from the validated
/// header instead, when restored facts wait for their vectors. Dedup's watermark and
/// generation (#1080) are imported apart, by [`restore_dedup_state`], and only when the
/// snapshot's `facts` id mark (#1131) is at or above the watermark: every new fact id then
/// starts above the mark, so none can sit at or below the watermark (#1144). A snapshot taken
/// before #1131 has no id marks, so its restore resets each id sequence to the highest
/// surviving id and an erased id can be reused: both keys reset, as for a mark below the
/// watermark, and the next consolidation compares every fact. The nightly job's last run (#1289)
/// names units that a snapshot does not carry, so it is not imported either: the restored store
/// has had no run.
const MANAGED_CONFIG_KEYS: &[&str] = &[
    "schema_version",
    "storage_epoch",
    "embedding_meta",
    crate::store::embedding_meta::STORE_DIM,
    crate::store::facts::DEDUP_WATERMARK,
    crate::store::facts::CONSOLIDATION_GENERATION,
    crate::engine::nightly::LAST_RUN_KEY,
    crate::engine::denylist_state::DENYLIST_KEY,
];

// ---------------------------------------------------------------------------
// Compression detection
// ---------------------------------------------------------------------------

/// Detected compression format of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    None,
    Gzip,
    Zstd,
}

/// Detect compression from magic bytes at the start of a file.
///
/// Reads the first 4 bytes from the given file handle and seeks back to the
/// start so the caller can continue reading from the beginning.
fn detect_compression(file: &mut File) -> Result<Compression> {
    use std::io::Seek;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(std::io::SeekFrom::Start(0))?;
    if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        Ok(Compression::Gzip)
    } else if n >= 4 && magic[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        Ok(Compression::Zstd)
    } else {
        Ok(Compression::None)
    }
}

// ---------------------------------------------------------------------------
// Snapshot reading
// ---------------------------------------------------------------------------

/// Maximum snapshot size (4 GiB). Caps both the on-disk (compressed) file and
/// the **decompressed** stream, so a small gzip/zstd file that inflates past the
/// cap is rejected as a decompression bomb (CWE-409, #141).
const MAX_SNAPSHOT_SIZE: u64 = 4 * 1024 * 1024 * 1024;

/// Deserialize an [`EngineSnapshot`] from a (possibly compressed) JSON file.
///
/// Auto-detects compression from magic bytes. Returns a clear error if the
/// file uses a compression format whose feature is not enabled.
///
/// Both the on-disk (compressed) size and the **decompressed** stream are capped
/// at [`MAX_SNAPSHOT_SIZE`]: the file-size check alone is insufficient because a
/// tiny gzip/zstd file can inflate far past the cap (a decompression bomb,
/// CWE-409). The decompressed cap is enforced by wrapping the decoder in
/// [`std::io::Read::take`], and tripping it surfaces a *distinct*
/// [`MemoryError::SnapshotTooLarge`] rather than the opaque truncated-input
/// [`MemoryError::Serialization`] a bare `take` would otherwise produce (#141).
///
/// # Errors
///
/// - [`MemoryError::Io`] on file access failure.
/// - [`MemoryError::Serialization`] on malformed JSON.
/// - [`MemoryError::NotImplemented`] if compression detected but feature disabled.
/// - [`MemoryError::SnapshotTooLarge`] if the compressed file or the decompressed
///   stream exceeds 4 GiB (a possible decompression bomb).
/// - [`MemoryError::Internal`] if zstd decoder initialization fails.
pub fn read_snapshot(path: &Path) -> Result<EngineSnapshot> {
    read_snapshot_capped(path, MAX_SNAPSHOT_SIZE)
}

/// Cap-parameterized core of [`read_snapshot`].
///
/// Splitting the byte cap out as a parameter lets the cap-firing path be tested
/// with a tiny limit instead of a real 4 GiB payload (mirrors `read_pak_capped`
/// in `archive::pak`). [`read_snapshot`] is the only non-test caller and always
/// passes [`MAX_SNAPSHOT_SIZE`].
///
/// The `cap` bounds the **decompressed** stream. The compressed file is also
/// rejected up front when its on-disk size already exceeds `cap` (no point
/// decompressing a too-large file), which keeps the plain (uncompressed) path
/// equivalent — for `Compression::None` the on-disk size *is* the decompressed
/// size.
fn read_snapshot_capped(path: &Path, cap: u64) -> Result<EngineSnapshot> {
    // Open the file once and perform all checks on the handle to avoid TOCTOU.
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > cap {
        return Err(MemoryError::SnapshotTooLarge { cap });
    }

    let compression = detect_compression(&mut file)?;
    let reader = BufReader::new(file);

    match compression {
        Compression::None => read_capped(reader, cap),
        Compression::Gzip => read_gzip(reader, cap),
        Compression::Zstd => read_zstd(reader, cap),
    }
}

/// Deserialize an [`EngineSnapshot`] from a reader, capping the consumed bytes at
/// `cap` and surfacing a decompression-bomb overflow as a distinct
/// [`MemoryError::SnapshotTooLarge`].
///
/// Reads up to `cap + 1` bytes. The cap is *inclusive* — a stream whose size is
/// exactly `cap` bytes is valid and must read. With a bare `take(reader, cap)`
/// such a stream consumes all `cap` bytes, leaving `limit() == 0`, and the
/// post-parse check would falsely reject it (off-by-one). The one-byte slack lets
/// an exactly-`cap` payload through (it leaves `limit() == 1`) while still
/// bounding memory, so the `limit() == 0` check trips *only* when MORE than `cap`
/// bytes were consumed — a genuine overflow. Same shape as `read_pak_capped`.
fn read_capped(reader: impl Read, cap: u64) -> Result<EngineSnapshot> {
    let mut limited = std::io::Read::take(reader, cap.saturating_add(1));
    let parsed: serde_json::Result<EngineSnapshot> = serde_json::from_reader(&mut limited);

    // Check the cap *before* propagating any serde error. When the decompressed
    // stream exceeds the cap, `Take` returns EOF and `serde_json` fails with a
    // truncated-input error indistinguishable from genuine corruption — exactly
    // the deficiency this guards (#141, CWE-409). By inspecting the cap first we
    // surface the bomb as a distinct `SnapshotTooLarge` regardless of whether
    // serde parsed a complete prefix or choked on the truncation.
    if limited.limit() == 0 {
        return Err(MemoryError::SnapshotTooLarge { cap });
    }
    Ok(parsed?)
}

#[cfg(feature = "compress-gzip")]
fn read_gzip(reader: impl Read, cap: u64) -> Result<EngineSnapshot> {
    let decoder = flate2::read::GzDecoder::new(reader);
    read_capped(decoder, cap)
}

#[cfg(not(feature = "compress-gzip"))]
fn read_gzip(_reader: impl Read, _cap: u64) -> Result<EngineSnapshot> {
    Err(MemoryError::NotImplemented(
        "gzip-compressed snapshot detected but `compress-gzip` feature is not enabled".into(),
    ))
}

#[cfg(feature = "compress-zstd")]
fn read_zstd(reader: impl Read, cap: u64) -> Result<EngineSnapshot> {
    let decoder =
        zstd::Decoder::new(reader).map_err(|e| MemoryError::Internal(format!("zstd init: {e}")))?;
    read_capped(decoder, cap)
}

#[cfg(not(feature = "compress-zstd"))]
fn read_zstd(_reader: impl Read, _cap: u64) -> Result<EngineSnapshot> {
    Err(MemoryError::NotImplemented(
        "zstd-compressed snapshot detected but `compress-zstd` feature is not enabled".into(),
    ))
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Validate a snapshot against the current engine version.
///
/// Checks schema compatibility, storage epoch, embedding dimension, the
/// per-embedding length invariant, and the root scope invariant required by
/// [`crate::scope::ScopeTree`].
///
/// # Errors
///
/// - [`MemoryError::Migration`] if `schema_version` is from a newer schema.
/// - [`MemoryError::UnsupportedEpoch`] if `storage_epoch` doesn't match.
/// - [`MemoryError::Internal`] if `embed_dim` is zero or root scope is missing.
/// - [`MemoryError::EmbeddingDimension`] if a fact embedding is neither empty (a fact
///   waiting for its vector, #1021) nor the snapshot's `embed_dim` wide, or a summary or
///   `fact_vectors` embedding length does not equal its expected dimension (#413).
pub fn validate_snapshot(snapshot: &EngineSnapshot) -> Result<()> {
    if snapshot.schema_version > SNAPSHOT_SCHEMA_VERSION {
        return Err(MigrationError::Incompatible(format!(
            "snapshot schema_version {} is newer than supported {}",
            snapshot.schema_version, SNAPSHOT_SCHEMA_VERSION
        ))
        .into());
    }
    if snapshot.storage_epoch > STORAGE_EPOCH {
        return Err(MemoryError::UnsupportedEpoch {
            db_epoch: snapshot.storage_epoch,
            supported_epoch: STORAGE_EPOCH,
        });
    }
    if snapshot.embed_dim == 0 {
        return Err(MemoryError::Internal("snapshot embed_dim is 0".into()));
    }

    // Per-embedding length invariant (#413): every persisted embedding is read
    // back via `deserialize_embedding`, which hard-errors with `EmbeddingDimension`
    // when a blob's length is not `dim * 4` bytes. A restore that trusts the
    // snapshot's lengths blindly would persist corrupt-dimension blobs that then
    // fail every subsequent read. Reject them here, before the write transaction,
    // with the same typed error the read path uses — a crafted/corrupt snapshot is
    // refused atomically rather than partially imported. The sidecar `.snapshot`
    // path already does the equivalent per-`HnswEntry` check (#411); the JSON
    // dump/restore path was missing it.
    //
    // The **active** vectors (`facts[].embedding` and `summaries[].embedding`)
    // belong to the active space, so they must match the snapshot's `embed_dim`.
    // An empty fact embedding is a fact waiting for its vector (#1021); restore queues it.
    let expected = snapshot.embed_dim;
    for fact in &snapshot.facts {
        if !fact.embedding.is_empty() && fact.embedding.len() != expected {
            return Err(MemoryError::EmbeddingDimension {
                expected,
                actual: fact.embedding.len(),
            });
        }
    }
    for summary in &snapshot.summaries {
        if summary.embedding.len() != expected {
            return Err(MemoryError::EmbeddingDimension {
                expected,
                actual: summary.embedding.len(),
            });
        }
    }

    // The non-active `fact_vectors` rows belong to *other* embedding spaces
    // (a `populating` space mid-reconstruction, or a `deprecated` one kept for
    // rollback). A different-dimension reconstruction (#742) legitimately stores
    // vectors at a dimension other than the active `embed_dim`, so each row must be
    // checked against **its owning space's** dimension — taken from the matching
    // `embedding_spaces` fingerprint — not the active dim. A row referencing an
    // unknown space is rejected early (it would otherwise fail the `fact_vectors`
    // FK at insert with an opaque database error).
    for fv in &snapshot.fact_vectors {
        let space_dim = snapshot
            .embedding_spaces
            .iter()
            .find(|s| s.name == fv.space_id)
            .map(|s| s.fingerprint.dim)
            .ok_or_else(|| {
                MemoryError::Internal(format!(
                    "snapshot fact_vectors row references unknown embedding space '{}'",
                    fv.space_id
                ))
            })?;
        if fv.embedding.len() != space_dim {
            return Err(MemoryError::EmbeddingDimension {
                expected: space_dim,
                actual: fv.embedding.len(),
            });
        }
    }

    // Tombstones (#1023) link to a fact and to the forget's record, both nullable (an erasure
    // clears them). A link to a row the snapshot lacks would fail the restore's foreign
    // key only after the write began, so refuse it here, as the edge checks do (#257).
    let fact_ids: std::collections::HashSet<i64> = snapshot.facts.iter().map(|f| f.id).collect();
    let event_ids: std::collections::HashSet<i64> = snapshot.events.iter().map(|e| e.id).collect();
    validate_prompts(snapshot, &event_ids)?;
    for stone in &snapshot.tombstones {
        let dangling_fact = stone.fact_id.is_some_and(|id| !fact_ids.contains(&id));
        let dangling_record = stone
            .record_event_id
            .is_some_and(|id| !event_ids.contains(&id));
        let bad_hash = stone.content_hash.len() != 32
            || !stone
                .content_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if dangling_fact || dangling_record || bad_hash {
            return Err(MemoryError::Internal(format!(
                "snapshot tombstone is invalid: fact {:?}, record {:?}, hash {:?}",
                stone.fact_id, stone.record_event_id, stone.content_hash
            )));
        }
    }

    validate_lifecycle(snapshot, &fact_ids, &event_ids)?;

    // Root scope invariant: ScopeTree hardcodes root id=1, parent_id=None.
    let has_root = snapshot
        .scopes
        .iter()
        .any(|s| s.id == 1 && s.parent_id.is_none() && s.label == "root" && s.depth == 0);
    if !has_root && !snapshot.scopes.is_empty() {
        return Err(MemoryError::Internal(
            "snapshot scopes missing required root node (id=1, parent_id=None, label='root', depth=0)"
                .into(),
        ));
    }

    Ok(())
}

/// A prompt (#1339) names an event and a scope of this snapshot; a tombstone may name a prompt of
/// this snapshot.
fn validate_prompts(
    snapshot: &EngineSnapshot,
    event_ids: &std::collections::HashSet<i64>,
) -> Result<()> {
    let scope_ids: std::collections::HashSet<i64> = snapshot.scopes.iter().map(|s| s.id).collect();
    for prompt in &snapshot.prompts {
        // A vector's width is its own: one made before a change of dimension waits to be made
        // again (#1339, decision 11).
        if !event_ids.contains(&prompt.event_id)
            || !(prompt.scope_id == 1 || scope_ids.contains(&prompt.scope_id))
        {
            return Err(MemoryError::Internal(format!(
                "snapshot prompt {} is invalid: its event, or its scope {}",
                prompt.event_id, prompt.scope_id
            )));
        }
    }
    let prompt_ids: std::collections::HashSet<i64> =
        snapshot.prompts.iter().map(|p| p.event_id).collect();
    for stone in &snapshot.tombstones {
        if stone
            .prompt_event_id
            .is_some_and(|id| !prompt_ids.contains(&id))
        {
            return Err(MemoryError::Internal(format!(
                "snapshot tombstone names prompt {:?}, which the snapshot lacks",
                stone.prompt_event_id
            )));
        }
    }
    Ok(())
}

/// The lifecycle rows (#1025) name events and facts of this snapshot and carry the shape their
/// CHECKs enforce. A row that breaks either is refused before the write begins.
fn validate_lifecycle(
    snapshot: &EngineSnapshot,
    fact_ids: &std::collections::HashSet<i64>,
    event_ids: &std::collections::HashSet<i64>,
) -> Result<()> {
    for receipt in &snapshot.lifecycle_receipts {
        let dangling = [receipt.event_row, receipt.call_event]
            .into_iter()
            .flatten()
            .any(|id| !event_ids.contains(&id));
        let digest = receipt.body_sha256.len() == 64
            && receipt
                .body_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let one_of_event_or_quarantine =
            receipt.event_row.is_some() != receipt.quarantine.is_some();
        if dangling || !digest || !one_of_event_or_quarantine {
            return Err(MemoryError::Internal(format!(
                "snapshot lifecycle receipt is invalid: machine {:?}, event {:?}",
                receipt.machine, receipt.event_id
            )));
        }
    }
    for segment in &snapshot.lifecycle_segments {
        let dangling = segment.final_fact.is_some_and(|id| !fact_ids.contains(&id));
        let end = segment
            .ended_by
            .as_deref()
            .is_none_or(|by| ["session_end", "session_start", "gap", "idle"].contains(&by));
        if dangling || !end || !segment.counts.is_object() {
            return Err(MemoryError::Internal(format!(
                "snapshot lifecycle segment is invalid: machine {:?}, session {:?}, number {}",
                segment.machine, segment.session_id, segment.number
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Restore into connection
// ---------------------------------------------------------------------------

/// Assert that all user tables in the connection are empty (fresh DB).
///
/// The root scope (id=1) inserted by `init_schema` is expected and excluded.
fn assert_empty_db(conn: &Connection) -> Result<()> {
    let event_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
        .map_err(StorageError::backend)?;
    let fact_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
        .map_err(StorageError::backend)?;
    let edge_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0))
        .map_err(StorageError::backend)?;
    let summary_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM summaries", [], |r| r.get(0))
        .map_err(StorageError::backend)?;
    // scopes: root scope (id=1) is expected from init_schema
    let scope_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM scopes WHERE id > 1", [], |r| r.get(0))
        .map_err(StorageError::backend)?;
    let lineage_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM lineage", [], |r| r.get(0))
        .map_err(StorageError::backend)?;
    let fact_vector_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM fact_vectors", [], |r| r.get(0))
        .map_err(StorageError::backend)?;
    let tombstone_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM fact_tombstones", [], |r| r.get(0))
        .map_err(StorageError::backend)?;

    let lifecycle_count: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM lifecycle_receipts) + (SELECT COUNT(*) FROM lifecycle_segments)
                    + (SELECT COUNT(*) FROM prompts)",
            [],
            |r| r.get(0),
        )
        .map_err(StorageError::backend)?;

    let total = event_count
        + fact_count
        + edge_count
        + summary_count
        + scope_count
        + lineage_count
        + fact_vector_count
        + tombstone_count
        + lifecycle_count;
    if total > 0 {
        return Err(MemoryError::Conflict(ConflictError::TargetNotEmpty));
    }
    Ok(())
}

/// Insert all snapshot events, preserving explicit IDs. Helper for
/// [`restore_snapshot_into`].
fn restore_events(conn: &Connection, snapshot: &EngineSnapshot) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "INSERT INTO events (id, timestamp, event_type, payload, source, session_id, \
         scope_id, origin_node_id, sequence_id, created_at, event_revision) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .map_err(StorageError::backend)?;
    for event in &snapshot.events {
        let ts = event.timestamp.to_rfc3339();
        let et = event_type_to_str(&event.event_type);
        let payload = event.payload.to_string();
        let created = event.created_at.map(|dt| dt.to_rfc3339());
        stmt.execute(rusqlite::params![
            event.id,
            ts,
            et,
            payload,
            event.source,
            event.session_id,
            event.scope_id,
            event.origin_node_id,
            event.sequence_id,
            created,
            event.event_revision,
        ])
        .map_err(StorageError::backend)?;
    }
    Ok(())
}

/// Insert all snapshot facts, preserving explicit IDs, and queue each one restored
/// without a vector (#1021): a dump keeps no queue state. Helper for
/// [`restore_snapshot_into`].
fn restore_facts(conn: &Connection, snapshot: &EngineSnapshot) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "INSERT INTO facts (id, content, content_hash, embedding, fact_type, t_created, \
         t_expired, t_valid, t_invalid, source_event_id, importance, access_count, \
         last_accessed, metadata, scope_id, is_pinned, importance_score, surfaced_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        )
        .map_err(StorageError::backend)?;
    for fact in &snapshot.facts {
        let embedding_blob = serialize_embedding(&fact.embedding);
        let ft = crate::store::facts::fact_type_to_str(&fact.fact_type);
        let t_created = fact.t_created.to_rfc3339();
        let t_expired = fact.t_expired.map(|dt| dt.to_rfc3339());
        let t_valid = fact.t_valid.map(|dt| dt.to_rfc3339());
        let t_invalid = fact.t_invalid.map(|dt| dt.to_rfc3339());
        let last_accessed = fact.last_accessed.to_rfc3339();
        let metadata = fact.metadata.to_string();
        stmt.execute(rusqlite::params![
            fact.id,
            fact.content,
            fact.content_hash,
            embedding_blob,
            ft,
            t_created,
            t_expired,
            t_valid,
            t_invalid,
            fact.source_event_id,
            fact.base_importance, // -> DB column `importance`
            fact.access_count,
            last_accessed,
            metadata,
            fact.scope_id,
            fact.is_pinned,
            fact.importance_score,
            fact.surfaced_at.map(|dt| dt.to_rfc3339()),
        ])
        .map_err(StorageError::backend)?;
    }
    let now = crate::types::Timestamp::now().to_rfc3339();
    let mut queue = conn
        .prepare(
            "INSERT INTO embed_queue (fact_id, enqueued_at, next_attempt_at) VALUES (?1, ?2, ?2)",
        )
        .map_err(StorageError::backend)?;
    for fact in snapshot.facts.iter().filter(|f| f.embedding.is_empty()) {
        queue
            .execute(rusqlite::params![fact.id, now])
            .map_err(StorageError::backend)?;
    }
    Ok(())
}

/// Insert all snapshot edges, preserving explicit IDs. Helper for
/// [`restore_snapshot_into`].
fn restore_edges(conn: &Connection, snapshot: &EngineSnapshot) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "INSERT INTO edges (id, source_fact_id, target_fact_id, relation_type, weight, \
         t_created, t_expired, scope_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(StorageError::backend)?;
    for edge in &snapshot.edges {
        let t_created = edge.t_created.to_rfc3339();
        let t_expired = edge.t_expired.map(|dt| dt.to_rfc3339());
        stmt.execute(rusqlite::params![
            edge.id,
            edge.source_fact_id,
            edge.target_fact_id,
            edge.relation_type.as_str(),
            edge.weight,
            t_created,
            t_expired,
            edge.scope_id,
        ])
        .map_err(StorageError::backend)?;
    }
    Ok(())
}

/// Restore the embedding-space registry (#622) from a snapshot.
///
/// A current snapshot carries the `embedding_spaces` rows explicitly. A pre-#622 snapshot
/// has none, so the identity is reconstructed from the legacy `embedding_meta` config value
/// if present (older exports kept it as a config row).
///
/// # Errors
///
/// Returns [`MemoryError::Migration`] on a corrupt legacy `embedding_meta` value or an
/// unrecognized space status, and [`MemoryError::Storage`]/[`MemoryError::Internal`] on
/// insert failure (e.g. a second active space).
// Takes `&Transaction` (#1000): `embedding_meta::store` re-stamps the registry via the
// multi-statement `upsert_active_fingerprint`, now tx-typed. The whole restore already
// runs inside `restore_snapshot_into`'s transaction, so this just threads that tx's type
// through; `insert_active` reads through the `Transaction` deref to `Connection`.
fn restore_embedding_spaces(tx: &Transaction, snapshot: &EngineSnapshot) -> Result<()> {
    if snapshot.embedding_spaces.is_empty() {
        if let Some(raw) = snapshot.config.get("embedding_meta") {
            let fp: crate::types::EmbeddingFingerprint =
                serde_json::from_str(raw).map_err(|e| {
                    MigrationError::Incompatible(format!(
                        "corrupt legacy embedding_meta in snapshot: {e}"
                    ))
                })?;
            crate::store::embedding_meta::store(tx, &fp)?;
        }
        return Ok(());
    }
    for s in &snapshot.embedding_spaces {
        let status = crate::store::embedding_spaces::SpaceStatus::from_sql(&s.status)?;
        crate::store::embedding_spaces::insert_active(
            tx,
            &crate::store::embedding_spaces::EmbeddingSpace {
                name: s.name.clone(),
                fingerprint: s.fingerprint.clone(),
                status,
            },
        )?;
    }
    Ok(())
}

/// Restore the tombstones (#1023), keeping their links and prior timestamps.
fn restore_tombstones(conn: &Connection, snapshot: &EngineSnapshot) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "INSERT INTO fact_tombstones (fact_id, content_hash, reason, forgotten_at,
                                          record_event_id, prior_t_expired, prior_t_invalid,
                                          prompt_event_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(StorageError::backend)?;
    for stone in &snapshot.tombstones {
        stmt.execute(rusqlite::params![
            stone.fact_id,
            stone.content_hash,
            stone.reason,
            stone.forgotten_at.to_rfc3339(),
            stone.record_event_id,
            stone.prior_t_expired.map(|t| t.to_rfc3339()),
            stone.prior_t_invalid.map(|t| t.to_rfc3339()),
            stone.prompt_event_id,
        ])
        .map_err(StorageError::backend)?;
    }
    Ok(())
}

/// Restore the lifecycle receipts and segments (#1025), keeping their keys, links and ids, so a
/// resend after the restore is still a duplicate and the quarantine count and the checkpoints
/// are as they were. MUST run after the events and facts they reference.
fn restore_lifecycle(conn: &Connection, snapshot: &EngineSnapshot) -> Result<()> {
    let mut receipt = conn
        .prepare(
            "INSERT INTO lifecycle_receipts
                 (machine, event_id, body_sha256, received_at, event_row, call_event, quarantine)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(StorageError::backend)?;
    for row in &snapshot.lifecycle_receipts {
        let digest: Vec<u8> = (0..row.body_sha256.len())
            .step_by(2)
            .filter_map(|at| u8::from_str_radix(&row.body_sha256[at..at + 2], 16).ok())
            .collect();
        receipt
            .execute(rusqlite::params![
                row.machine,
                row.event_id,
                digest,
                row.received_at.to_utc_micros(),
                row.event_row,
                row.call_event,
                row.quarantine.as_ref().map(ToString::to_string),
            ])
            .map_err(StorageError::backend)?;
    }
    let mut segment = conn
        .prepare(
            "INSERT INTO lifecycle_segments
                 (id, machine, session_id, number, start_key, last_key, received_at, counts,
                  main_turns, final_key, final_fact, ended_by, ended_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )
        .map_err(StorageError::backend)?;
    for row in &snapshot.lifecycle_segments {
        segment
            .execute(rusqlite::params![
                row.id,
                row.machine,
                row.session_id,
                row.number,
                row.start_key,
                row.last_key,
                row.received_at.to_utc_micros(),
                row.counts.to_string(),
                row.main_turns,
                row.final_key,
                row.final_fact,
                row.ended_by,
                row.ended_at.map(crate::types::Timestamp::to_utc_micros),
            ])
            .map_err(StorageError::backend)?;
    }
    Ok(())
}

/// Restore the `fact_vectors` rows (#623): the non-active spaces' per-fact vectors
/// (a `populating` space mid-reconstruction, or a `deprecated` space retained for
/// rollback). Pre-#623 snapshots have none — a no-op. MUST run **after**
/// [`restore_facts`] and [`restore_embedding_spaces`] (the `fact_id` and `space_id`
/// foreign keys). The active vectors are not here — they ride `facts.embedding`.
fn restore_fact_vectors(conn: &Connection, snapshot: &EngineSnapshot) -> Result<()> {
    if snapshot.fact_vectors.is_empty() {
        return Ok(());
    }
    let mut stmt = conn
        .prepare("INSERT INTO fact_vectors (fact_id, space_id, embedding) VALUES (?1, ?2, ?3)")
        .map_err(StorageError::backend)?;
    for fv in &snapshot.fact_vectors {
        let blob = serialize_embedding(&fv.embedding);
        stmt.execute(rusqlite::params![fv.fact_id, fv.space_id, blob])
            .map_err(StorageError::backend)?;
    }
    Ok(())
}

/// Write all snapshot data into a connection within a single transaction.
///
/// Uses explicit IDs to preserve foreign key relationships. The connection
/// must already have schema initialized (via `init_schema` + `migrate`).
///
/// # Errors
///
/// Returns [`MemoryError::Storage`] on any SQL failure (transaction rolls back).
/// Returns [`MemoryError::Conflict`] if the database is not empty.
/// Propagates the validation errors from [`validate_snapshot`]:
/// [`MemoryError::Migration`] if the snapshot's `schema_version` is newer than
/// supported, [`MemoryError::UnsupportedEpoch`] on a future storage epoch, and
/// [`MemoryError::Internal`] if `embed_dim` is zero or the root scope is missing.
/// Returns [`MemoryError::Serialization`] if a summary's `source_fact_ids`
/// cannot be serialized to JSON.
#[allow(
    clippy::too_many_lines,
    reason = "#926 mapped each rusqlite seam call via `.map_err(StorageError::backend)`, whose line-wrapping pushed this already-long restore fn one line over 100 — mechanical verbosity, no added logic"
)]
pub fn restore_snapshot_into(conn: &Connection, snapshot: &EngineSnapshot) -> Result<()> {
    validate_snapshot(snapshot)?;
    assert_empty_db(conn)?;

    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;

    // 1. Replace scopes with snapshot's scopes (preserving original IDs).
    //    When the snapshot has scopes, delete the auto-inserted root and reinsert all.
    //    When the snapshot has no scopes (empty snapshot), keep the root from init_schema.
    if !snapshot.scopes.is_empty() {
        tx.execute("DELETE FROM scopes", [])
            .map_err(StorageError::backend)?;

        // 2. Insert scopes (sorted by depth then id to satisfy parent FK).
        let mut scope_idx: Vec<usize> = (0..snapshot.scopes.len()).collect();
        scope_idx.sort_by_key(|&i| (snapshot.scopes[i].depth, snapshot.scopes[i].id));
        let mut stmt = tx
            .prepare("INSERT INTO scopes (id, parent_id, label, depth) VALUES (?1, ?2, ?3, ?4)")
            .map_err(StorageError::backend)?;
        for scope in scope_idx.into_iter().map(|i| &snapshot.scopes[i]) {
            stmt.execute(rusqlite::params![
                scope.id,
                scope.parent_id,
                scope.label,
                scope.depth,
            ])
            .map_err(StorageError::backend)?;
        }
    }

    // 3-5. Insert events, facts, and edges (FK order: events -> facts -> edges).
    restore_events(&tx, snapshot)?;
    restore_facts(&tx, snapshot)?;
    restore_edges(&tx, snapshot)?;

    // 6. Insert summaries.
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO summaries (id, content, embedding, level, source_fact_ids, \
             created_at, scope_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(StorageError::backend)?;
        for summary in &snapshot.summaries {
            let embedding_blob = serialize_embedding(&summary.embedding);
            let level = crate::store::summaries::level_to_str(&summary.level);
            let source_ids = serde_json::to_string(&summary.source_fact_ids)?;
            let created = summary.created_at.to_rfc3339();
            stmt.execute(rusqlite::params![
                summary.id,
                summary.content,
                embedding_blob,
                level,
                source_ids,
                created,
                summary.scope_id,
            ])
            .map_err(StorageError::backend)?;
        }
    }

    // 7. Insert lineage records (Phase 5a provenance).
    {
        let lineage_store = LineageStore::new(&tx);
        for entry in &snapshot.lineage {
            lineage_store.insert_raw(entry)?;
        }
    }

    // 8. Import config keys (except managed ones).
    for (key, value) in &snapshot.config {
        if !MANAGED_CONFIG_KEYS.contains(&key.as_str()) {
            set_config(&tx, key, value)?;
        }
    }

    // 8b. Restore the embedding-space registry (#622).
    restore_embedding_spaces(&tx, snapshot)?;
    // With no identity, the store's dimension is the validated header's, as a deferred
    // insert records it (#1021): engine-opening commands need it even when no fact waits.
    crate::store::embedding_meta::record_dim_if_unknown(&tx, snapshot.embed_dim)?;

    // 8c. Restore the non-active spaces' vectors (#623) — after facts (8b: spaces;
    //     3-5: facts) so both foreign keys resolve.
    restore_fact_vectors(&tx, snapshot)?;

    // 8d. Restore the prompts (#1339), after the events and scopes they name, then the
    //     tombstones (#1023), after the facts, events and prompts they name.
    crate::store::prompts::restore(&tx, &snapshot.prompts)?;
    restore_tombstones(&tx, snapshot)?;

    // 8e. Restore the lifecycle receipts and segments (#1025) — after events and facts.
    restore_lifecycle(&tx, snapshot)?;

    // 9. Reset autoincrement sequences so new inserts don't collide, and so no id an erase or
    //    an archival freed is given again: each table starts above the exported high-water mark
    //    when the snapshot carries one (#1131), else above its highest restored row.
    let mark = |table: &str, highest: Option<i64>| {
        let highest = highest.unwrap_or(0);
        snapshot
            .sequences
            .get(table)
            .map_or(highest, |&seq| seq.max(highest))
    };
    reset_autoincrement(
        &tx,
        "scopes",
        mark("scopes", snapshot.scopes.iter().map(|s| s.id).max()),
    )?;
    reset_autoincrement(
        &tx,
        "events",
        mark("events", snapshot.events.iter().map(|e| e.id).max()),
    )?;
    reset_autoincrement(
        &tx,
        "facts",
        mark("facts", snapshot.facts.iter().map(|f| f.id).max()),
    )?;
    reset_autoincrement(
        &tx,
        "edges",
        mark("edges", snapshot.edges.iter().map(|e| e.id).max()),
    )?;
    reset_autoincrement(
        &tx,
        "summaries",
        mark("summaries", snapshot.summaries.iter().map(|s| s.id).max()),
    )?;
    reset_autoincrement(
        &tx,
        "lineage",
        mark(
            "lineage",
            snapshot.lineage.iter().map(|l| l.lineage_id).max(),
        ),
    )?;

    // 9b. Dedup's watermark and generation, now that the facts sequence starts above its mark.
    restore_dedup_state(&tx, snapshot)?;

    // 10. Commit.
    tx.commit().map_err(StorageError::backend)?;
    Ok(())
}

/// Import dedup's watermark and generation iff the snapshot's `facts` id mark bounds the
/// watermark and both values parse (see [`MANAGED_CONFIG_KEYS`]); otherwise import neither,
/// which is always safe: the next consolidation compares every fact.
fn restore_dedup_state(tx: &Transaction, snapshot: &EngineSnapshot) -> Result<()> {
    use crate::store::facts::{CONSOLIDATION_GENERATION, DEDUP_WATERMARK};
    let Some(&mark) = snapshot.sequences.get("facts") else {
        return Ok(());
    };
    let watermark = snapshot.config.get(DEDUP_WATERMARK);
    let generation = snapshot.config.get(CONSOLIDATION_GENERATION);
    let bounded = watermark.is_none_or(|w| w.parse::<i64>().is_ok_and(|w| w <= mark));
    if !bounded || generation.is_some_and(|g| g.parse::<u64>().is_err()) {
        return Ok(());
    }
    for (key, value) in [
        (DEDUP_WATERMARK, watermark),
        (CONSOLIDATION_GENERATION, generation),
    ] {
        if let Some(value) = value {
            set_config(tx, key, value)?;
        }
    }
    Ok(())
}

/// Reset the `sqlite_sequence` entry for a table to the maximum imported ID.
///
/// `sqlite_sequence` is auto-created by `SQLite` for AUTOINCREMENT tables but
/// has no unique constraint on `name`, so we use DELETE + INSERT.
fn reset_autoincrement(conn: &Connection, table: &str, max_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM sqlite_sequence WHERE name = ?1",
        rusqlite::params![table],
    )
    .map_err(StorageError::backend)?;
    conn.execute(
        "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
        rusqlite::params![table, max_id],
    )
    .map_err(StorageError::backend)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MemoryEngine;
    use crate::inspect::types::DumpFormat;
    use crate::store::schema::CURRENT_SCHEMA_VERSION;
    use crate::store::schema::{get_config, init_schema, migrate, open_memory};
    use crate::traits::EmbeddingProvider;
    use crate::types::{AddFactRequest, FactType};
    use std::collections::{BTreeMap, HashMap};

    const DIM: usize = 4;

    // --- Compression detection tests ---

    #[test]
    fn detect_plain_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.json");
        std::fs::write(&path, r#"{"hello":"world"}"#).unwrap();
        let mut f = File::open(&path).unwrap();
        assert_eq!(detect_compression(&mut f).unwrap(), Compression::None);
    }

    #[cfg(feature = "compress-gzip")]
    #[test]
    fn detect_gzip_magic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.gz");
        // Write minimal gzip header
        std::fs::write(&path, [0x1f, 0x8b, 0x08, 0x00]).unwrap();
        let mut f = File::open(&path).unwrap();
        assert_eq!(detect_compression(&mut f).unwrap(), Compression::Gzip);
    }

    #[cfg(feature = "compress-zstd")]
    #[test]
    fn detect_zstd_magic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.zst");
        std::fs::write(&path, [0x28, 0xb5, 0x2f, 0xfd]).unwrap();
        let mut f = File::open(&path).unwrap();
        assert_eq!(detect_compression(&mut f).unwrap(), Compression::Zstd);
    }

    // --- Validation tests ---

    /// The gate is [`SNAPSHOT_SCHEMA_VERSION`] (#977): the snapshot is a blob of backend-independent
    /// DTOs, so it is neither refused nor excused by any backend's migration counter. The stamp a
    /// dump writes is exactly the newest one restore accepts, and one more is refused.
    #[test]
    fn validate_gate_is_the_snapshot_version() {
        let at = |schema_version| EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 4,
            facts: vec![],
            edges: vec![],
            summaries: vec![],
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![],
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        };
        validate_snapshot(&at(SNAPSHOT_SCHEMA_VERSION)).expect("the stamp a dump writes restores");
        let err = validate_snapshot(&at(SNAPSHOT_SCHEMA_VERSION + 1)).unwrap_err();
        assert!(err.to_string().contains("newer than supported"), "{err}");
    }

    #[test]
    fn validate_rejects_future_epoch() {
        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: 99,
            embed_dim: 4,
            facts: vec![],
            edges: vec![],
            summaries: vec![],
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![],
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        };
        let err = validate_snapshot(&snapshot).unwrap_err();
        assert!(matches!(err, MemoryError::UnsupportedEpoch { .. }));
    }

    #[test]
    fn validate_rejects_zero_embed_dim() {
        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 0,
            facts: vec![],
            edges: vec![],
            summaries: vec![],
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![],
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        };
        let err = validate_snapshot(&snapshot).unwrap_err();
        assert!(err.to_string().contains("embed_dim is 0"));
    }

    #[test]
    fn validate_rejects_missing_root_scope() {
        use crate::types::ScopeNode;
        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 4,
            facts: vec![],
            edges: vec![],
            summaries: vec![],
            scopes: vec![ScopeNode {
                id: 2,
                parent_id: Some(1),
                label: "child".into(),
                depth: 1,
            }],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![],
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        };
        let err = validate_snapshot(&snapshot).unwrap_err();
        assert!(err.to_string().contains("root node"));
    }

    #[test]
    fn validate_accepts_empty_snapshot() {
        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 4,
            facts: vec![],
            edges: vec![],
            summaries: vec![],
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![],
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        };
        validate_snapshot(&snapshot).unwrap();
    }

    // --- Round-trip restore tests ---

    #[tokio::test]
    async fn json_dump_restore_roundtrip() {
        // Create engine and add data.
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        engine
            .add_fact(
                &AddFactRequest {
                    content: "alpha fact".into(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::new(crate::test_utils::MockEmbedder::fixed4())
                    as std::sync::Arc<dyn EmbeddingProvider>,
                None,
            )
            .await
            .unwrap();
        engine
            .add_fact(
                &AddFactRequest {
                    content: "beta fact".into(),
                    fact_type: FactType::Episodic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::new(crate::test_utils::MockEmbedder::fixed4())
                    as std::sync::Arc<dyn EmbeddingProvider>,
                None,
            )
            .await
            .unwrap();

        // Dump to JSON.
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("dump.json");
        engine
            .dump_state(&DumpFormat::Json(json_path.clone()))
            .await
            .unwrap();

        // Read snapshot and restore into fresh in-memory DB.
        let snapshot = read_snapshot(&json_path).unwrap();
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        restore_snapshot_into(&conn, &snapshot).unwrap();

        // Verify facts.
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);

        // Verify scopes restored (at least root).
        let root_label: String = conn
            .query_row("SELECT label FROM scopes WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(root_label, "root");

        // Verify the embedding identity (#622) round-trips through dump→restore via the
        // explicit `embedding_spaces` snapshot section + `restore_embedding_spaces` (the
        // identity now lives in the registry table, not a config row). The bare `embed_dim`
        // key no longer exists.
        assert!(get_config(&conn, "embed_dim").unwrap().is_none());
        let meta = crate::store::embedding_meta::load(&conn).unwrap();
        assert_eq!(
            meta.map(|fp| fp.dim),
            Some(4),
            "embedding identity dim survives restore"
        );
    }

    #[tokio::test]
    async fn json_dump_restore_preserves_served_artifacts() {
        // The served artifact (ADR 0015 §1) rides the flattened `embedding_spaces`
        // snapshot section through dump and restore, for the active and a populating space.
        struct Served(crate::types::EmbeddingFingerprint);
        impl EmbeddingProvider for Served {
            fn embed(&self, _text: &str) -> Result<Vec<f32>> {
                Ok(vec![0.5; DIM])
            }
            fn fingerprint(&self) -> crate::types::EmbeddingFingerprint {
                self.0.clone()
            }
        }
        let artifact = |digit: char| crate::types::ServedArtifact {
            artifact_sha256: std::iter::repeat_n(digit, 64).collect(),
            pooling: "last".into(),
            normalization: "l2".into(),
            max_input_tokens: 2048,
        };
        let active = crate::types::EmbeddingFingerprint::new("m", "llama.cpp", DIM)
            .with_served(artifact('a'));
        let populating = crate::types::EmbeddingFingerprint::new("m", "llama.cpp", DIM)
            .with_served(artifact('b'));
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        engine
            .add_fact(
                &AddFactRequest {
                    content: "alpha fact".into(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::new(Served(active.clone()))
                    as std::sync::Arc<dyn EmbeddingProvider>,
                None,
            )
            .await
            .unwrap();
        engine
            .storage()
            .begin_populating_space("shadow", &populating)
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("dump.json");
        engine
            .dump_state(&DumpFormat::Json(json_path.clone()))
            .await
            .unwrap();
        let snapshot = read_snapshot(&json_path).unwrap();
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        restore_snapshot_into(&conn, &snapshot).unwrap();

        let spaces = crate::store::embedding_spaces::list_spaces(&conn).unwrap();
        let fingerprint_of = |name: &str| {
            spaces
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.fingerprint.clone())
        };
        assert_eq!(fingerprint_of("default"), Some(active));
        assert_eq!(fingerprint_of("shadow"), Some(populating));
    }

    #[test]
    fn restore_translates_legacy_embedding_meta_config() {
        // A pre-#622 dump has no `embedding_spaces` section but carries the identity as a
        // legacy `embedding_meta` config row. Restore must reconstruct it into the registry
        // (the back-compat fallback in `restore_embedding_spaces`) — otherwise an old export
        // restores with no identity (silent retrieval corruption, #614's failure class).
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();

        let fp = crate::types::EmbeddingFingerprint::with_matryoshka("legacy-model", "tei", 4, 8);
        let mut config = BTreeMap::new();
        config.insert(
            "embedding_meta".to_string(),
            serde_json::to_string(&fp).unwrap(),
        );
        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 4,
            facts: vec![],
            edges: vec![],
            summaries: vec![],
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![], // pre-#622 dump: identity is in `config`, not here
            fact_vectors: vec![],     // pre-#623 dump: no shadow vectors
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config,
        };

        {
            let tx = conn.unchecked_transaction().unwrap();
            restore_embedding_spaces(&tx, &snapshot).unwrap();
            tx.commit().unwrap();
        }

        assert_eq!(
            crate::store::embedding_meta::load(&conn).unwrap(),
            Some(fp),
            "legacy embedding_meta config value reconstructed into the registry"
        );
    }

    #[tokio::test]
    async fn restore_rejects_non_empty_db() {
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        engine
            .add_fact(
                &AddFactRequest {
                    content: "existing".into(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::new(crate::test_utils::MockEmbedder::fixed4())
                    as std::sync::Arc<dyn EmbeddingProvider>,
                None,
            )
            .await
            .unwrap();

        // Dump.
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("dump.json");
        engine
            .dump_state(&DumpFormat::Json(json_path.clone()))
            .await
            .unwrap();
        let snapshot = read_snapshot(&json_path).unwrap();

        // Create a non-empty target DB.
        let conn2 = open_memory().unwrap();
        init_schema(&conn2).unwrap();
        migrate(&conn2, None).unwrap();
        conn2
            .execute(
                "INSERT INTO facts (content, content_hash, embedding, fact_type, t_created, last_accessed) \
                 VALUES ('x', 'h', X'00', 'semantic', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();

        let err = restore_snapshot_into(&conn2, &snapshot).unwrap_err();
        assert!(err.to_string().contains("not empty"));
    }

    #[tokio::test]
    async fn autoincrement_reset_after_restore() {
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        engine
            .add_fact(
                &AddFactRequest {
                    content: "fact1".into(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::new(crate::test_utils::MockEmbedder::fixed4())
                    as std::sync::Arc<dyn EmbeddingProvider>,
                None,
            )
            .await
            .unwrap();
        engine
            .add_fact(
                &AddFactRequest {
                    content: "fact2".into(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::new(crate::test_utils::MockEmbedder::fixed4())
                    as std::sync::Arc<dyn EmbeddingProvider>,
                None,
            )
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("dump.json");
        engine
            .dump_state(&DumpFormat::Json(json_path.clone()))
            .await
            .unwrap();

        let snapshot = read_snapshot(&json_path).unwrap();
        let max_fact_id = snapshot.facts.iter().map(|f| f.id).max().unwrap();

        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        restore_snapshot_into(&conn, &snapshot).unwrap();

        // Insert a new fact — its ID should be > max imported ID.
        conn.execute(
            "INSERT INTO facts (content, content_hash, embedding, fact_type, t_created, last_accessed) \
             VALUES ('new', 'h2', X'00', 'semantic', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        let new_id: i64 = conn
            .query_row("SELECT last_insert_rowid()", [], |r| r.get(0))
            .unwrap();
        assert!(
            new_id > max_fact_id,
            "new id {new_id} should be > max imported {max_fact_id}"
        );
    }

    #[test]
    fn read_snapshot_rejects_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.json");
        std::fs::write(&path, "not valid json{{{").unwrap();
        let err = read_snapshot(&path).unwrap_err();
        assert!(matches!(err, MemoryError::Serialization(_)));
    }

    // --- Decompression-bomb cap tests (#141, CWE-409) ---

    /// A minimal but valid `EngineSnapshot` JSON whose decompressed size is
    /// padded by `pad` config bytes — large enough to overflow a tiny test cap
    /// while compressing to a handful of bytes (the decompression-bomb shape).
    fn padded_snapshot_json(pad: usize) -> String {
        let filler = "x".repeat(pad);
        format!(
            r#"{{"schema_version":{SNAPSHOT_SCHEMA_VERSION},"storage_epoch":{STORAGE_EPOCH},
            "embed_dim":4,"facts":[],"edges":[],"summaries":[],"scopes":[],"events":[],
            "lineage":[],"embedding_spaces":[],"fact_vectors":[],"config":{{"pad":"{filler}"}}}}"#
        )
    }

    /// The on-disk (compressed) cap still rejects an uncompressed file that is
    /// itself larger than the cap — and now surfaces the distinct
    /// `SnapshotTooLarge`, not the old opaque `Internal`.
    #[test]
    fn read_snapshot_rejects_oversized_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");
        std::fs::write(&path, padded_snapshot_json(4096)).unwrap();
        // Cap below the on-disk size: the up-front file-size guard fires.
        let err = read_snapshot_capped(&path, 64).unwrap_err();
        assert!(
            matches!(err, MemoryError::SnapshotTooLarge { cap: 64 }),
            "expected SnapshotTooLarge, got {err:?}"
        );
    }

    #[cfg(feature = "compress-gzip")]
    #[test]
    fn read_snapshot_caps_decompressed_gzip_bomb() {
        use flate2::Compression as GzLevel;
        use flate2::write::GzEncoder;
        use std::io::Write;

        // A payload that decompresses to >> the cap but compresses to a few bytes
        // (highly-repetitive filler → the classic decompression-bomb shape).
        let payload = padded_snapshot_json(100_000);
        let mut enc = GzEncoder::new(Vec::new(), GzLevel::best());
        enc.write_all(payload.as_bytes()).unwrap();
        let compressed = enc.finish().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bomb.json.gz");
        std::fs::write(&path, &compressed).unwrap();

        // The compressed file is tiny — it clears the on-disk file-size guard,
        // so the trip must come from the *decompressed* cap, not the file cap.
        let cap: u64 = 1024;
        let compressed_len = u64::try_from(compressed.len()).unwrap();
        assert!(
            compressed_len <= cap,
            "test precondition: compressed ({compressed_len}) must fit under the cap ({cap}) so \
             the decompressed cap is what trips"
        );
        let err = read_snapshot_capped(&path, cap).unwrap_err();
        assert!(
            matches!(err, MemoryError::SnapshotTooLarge { cap: c } if c == cap),
            "expected distinct SnapshotTooLarge (not an opaque serde EOF), got {err:?}"
        );
    }

    #[cfg(feature = "compress-zstd")]
    #[test]
    fn read_snapshot_caps_decompressed_zstd_bomb() {
        let payload = padded_snapshot_json(100_000);
        let compressed = zstd::encode_all(payload.as_bytes(), 19).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bomb.json.zst");
        std::fs::write(&path, &compressed).unwrap();

        let cap: u64 = 1024;
        let compressed_len = u64::try_from(compressed.len()).unwrap();
        assert!(
            compressed_len <= cap,
            "test precondition: compressed ({compressed_len}) must fit under the cap ({cap})"
        );
        let err = read_snapshot_capped(&path, cap).unwrap_err();
        assert!(
            matches!(err, MemoryError::SnapshotTooLarge { cap: c } if c == cap),
            "expected distinct SnapshotTooLarge (not an opaque serde EOF), got {err:?}"
        );
    }

    /// Inclusive-cap boundary: a plain snapshot whose decompressed size is exactly
    /// `cap` bytes must still read (the `+1` slack in `read_capped`), proving the
    /// cap does not falsely reject a legitimately maximal payload.
    #[test]
    fn read_snapshot_accepts_exactly_cap_sized_plain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exact.json");
        // Build a valid snapshot, then pad its config filler so the file length is
        // exactly some `cap`. We discover the base length, then size the filler.
        let base = padded_snapshot_json(0);
        let base_len = base.len();
        let target_filler = 200;
        let json = padded_snapshot_json(target_filler);
        let json_len = json.len();
        let cap = u64::try_from(json_len).unwrap();
        assert!(json_len > base_len);
        std::fs::write(&path, &json).unwrap();
        // cap == file size: the file-size guard (`> cap`) does not fire, and the
        // decompressed cap (`cap + 1` take) reads the whole exactly-`cap` payload.
        let snapshot = read_snapshot_capped(&path, cap).unwrap();
        assert_eq!(snapshot.embed_dim, 4);
    }

    /// Inclusive-cap boundary companion to
    /// [`read_snapshot_accepts_exactly_cap_sized_plain`]: a plain snapshot one
    /// byte OVER the cap (`cap = L - 1` for a file of length `L`) must be rejected
    /// with the distinct [`MemoryError::SnapshotTooLarge`] carrying that exact
    /// `cap`. Mirrors `read_pak_one_byte_over_cap_rejected` in `archive::pak`.
    ///
    /// For the plain (uncompressed) path the on-disk size *is* the decompressed
    /// size, so this trips the up-front file-size guard (`metadata.len() > cap`).
    /// Pairing accept-at-`cap` with reject-at-`cap + 1` pins the acceptance window
    /// to a single byte wide on the plain path — the inclusive contract.
    #[test]
    fn read_snapshot_caps_decompressed_one_byte_over_plain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("over.json");
        let json = padded_snapshot_json(200);
        let len = u64::try_from(json.len()).unwrap();
        assert!(
            len >= 2,
            "fixture must be >=2 bytes so cap = len - 1 is positive"
        );
        std::fs::write(&path, &json).unwrap();

        // cap = L - 1: the file is exactly one byte over the cap.
        let cap = len - 1;
        let err = read_snapshot_capped(&path, cap).unwrap_err();
        assert!(
            matches!(err, MemoryError::SnapshotTooLarge { cap: c } if c == cap),
            "expected SnapshotTooLarge {{ cap: {cap} }} one byte over the cap, got {err:?}"
        );
    }

    /// Mutation-proof companion to
    /// [`read_snapshot_accepts_exactly_cap_sized_plain`] for the **decompressed**
    /// cap: a gzip snapshot whose *decompressed* length is `L`, read with
    /// `cap = L - 1`, is one byte over the cap and must be rejected with the
    /// distinct [`MemoryError::SnapshotTooLarge`]. The compressed file is tiny, so
    /// it clears the up-front file-size guard and the trip must come from
    /// `read_capped`'s `limit() == 0` check on the decompressed stream — exactly
    /// the [`std::io::Read::take`] slack under test.
    ///
    /// This is what pins the slack to *exactly* `+1`: under a regression that
    /// widened it to `+2`, the `take(cap + 2)` would read all `L = cap + 1`
    /// decompressed bytes without exhausting (leaving `limit() == 1`), serde would
    /// parse the complete valid JSON, and the read would wrongly succeed — failing
    /// this test. (The plain companion above cannot witness that mutation: its
    /// file-size guard short-circuits before `read_capped` runs.)
    #[cfg(feature = "compress-gzip")]
    #[test]
    fn read_snapshot_caps_decompressed_one_byte_over_gzip() {
        use flate2::Compression as GzLevel;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let payload = padded_snapshot_json(200);
        let decompressed_len = u64::try_from(payload.len()).unwrap();
        assert!(
            decompressed_len >= 2,
            "fixture must decompress to >=2 bytes so cap = len - 1 is positive"
        );

        let mut enc = GzEncoder::new(Vec::new(), GzLevel::best());
        enc.write_all(payload.as_bytes()).unwrap();
        let compressed = enc.finish().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("over.json.gz");
        std::fs::write(&path, &compressed).unwrap();

        // cap = decompressed_len - 1: the decompressed stream is one byte over the
        // cap, while the compressed file is tiny and clears the file-size guard.
        let cap = decompressed_len - 1;
        let compressed_len = u64::try_from(compressed.len()).unwrap();
        assert!(
            compressed_len <= cap,
            "test precondition: compressed ({compressed_len}) must clear the file-size guard \
             (cap {cap}) so the *decompressed* cap is what trips"
        );
        let err = read_snapshot_capped(&path, cap).unwrap_err();
        assert!(
            matches!(err, MemoryError::SnapshotTooLarge { cap: c } if c == cap),
            "expected SnapshotTooLarge {{ cap: {cap} }} one byte over the decompressed cap, \
             got {err:?}"
        );
    }

    // --- Embedding-dimension validation tests (#413) ---

    fn snapshot_with(
        facts: Vec<crate::types::Fact>,
        summaries: Vec<crate::types::Summary>,
        embedding_spaces: Vec<crate::inspect::types::EmbeddingSpaceSnapshot>,
        fact_vectors: Vec<crate::inspect::types::FactVectorSnapshot>,
    ) -> EngineSnapshot {
        EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 4,
            facts,
            edges: vec![],
            summaries,
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces,
            fact_vectors,
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        }
    }

    fn fact_with_embedding(id: i64, embedding: Vec<f32>) -> crate::types::Fact {
        use crate::types::Timestamp;
        crate::types::Fact {
            id,
            content: format!("f{id}"),
            content_hash: format!("h{id}"),
            embedding,
            fact_type: crate::types::FactType::Semantic,
            t_created: Timestamp::now(),
            t_expired: None,
            t_valid: None,
            t_invalid: None,
            source_event_id: None,
            base_importance: 0.0,
            access_count: 0,
            last_accessed: Timestamp::now(),
            metadata: serde_json::json!({}),
            scope_id: 1,
            is_pinned: false,
            importance_score: 0.0,
            surfaced_at: None,
        }
    }

    fn summary_with_embedding(id: i64, embedding: Vec<f32>) -> crate::types::Summary {
        use crate::types::Timestamp;
        crate::types::Summary {
            id,
            content: format!("s{id}"),
            embedding,
            level: crate::types::ConsolidationLevel::Local,
            source_fact_ids: vec![],
            created_at: Timestamp::now(),
            scope_id: 1,
        }
    }

    #[test]
    fn validate_rejects_fact_dim_mismatch() {
        // embed_dim is 4 but the fact carries a 3-vector.
        let snapshot = snapshot_with(
            vec![fact_with_embedding(1, vec![0.1, 0.2, 0.3])],
            vec![],
            vec![],
            vec![],
        );
        let err = validate_snapshot(&snapshot).unwrap_err();
        assert!(
            matches!(
                err,
                MemoryError::EmbeddingDimension {
                    expected: 4,
                    actual: 3
                }
            ),
            "expected EmbeddingDimension{{4,3}}, got {err:?}"
        );
    }

    #[test]
    fn validate_rejects_summary_dim_mismatch() {
        let snapshot = snapshot_with(
            vec![],
            vec![summary_with_embedding(1, vec![0.1, 0.2, 0.3, 0.4, 0.5])],
            vec![],
            vec![],
        );
        let err = validate_snapshot(&snapshot).unwrap_err();
        assert!(
            matches!(
                err,
                MemoryError::EmbeddingDimension {
                    expected: 4,
                    actual: 5
                }
            ),
            "expected EmbeddingDimension{{4,5}}, got {err:?}"
        );
    }

    #[test]
    fn validate_accepts_matching_dims() {
        let snapshot = snapshot_with(
            vec![fact_with_embedding(1, vec![0.1, 0.2, 0.3, 0.4])],
            vec![summary_with_embedding(1, vec![0.5, 0.6, 0.7, 0.8])],
            vec![],
            vec![],
        );
        validate_snapshot(&snapshot).unwrap();
    }

    #[test]
    fn validate_rejects_fact_vector_dim_mismatch_against_its_space() {
        use crate::inspect::types::{EmbeddingSpaceSnapshot, FactVectorSnapshot};
        // The "shadow" space declares dim 4, but its fact_vectors row is a 2-vector.
        let snapshot = snapshot_with(
            vec![fact_with_embedding(1, vec![0.1, 0.2, 0.3, 0.4])],
            vec![],
            vec![EmbeddingSpaceSnapshot {
                name: "shadow".into(),
                status: "populating".into(),
                fingerprint: crate::types::EmbeddingFingerprint::new("shadow-model", "test", 4),
            }],
            vec![FactVectorSnapshot {
                fact_id: 1,
                space_id: "shadow".into(),
                embedding: vec![0.7, 0.7],
            }],
        );
        let err = validate_snapshot(&snapshot).unwrap_err();
        assert!(
            matches!(
                err,
                MemoryError::EmbeddingDimension {
                    expected: 4,
                    actual: 2
                }
            ),
            "expected EmbeddingDimension{{4,2}}, got {err:?}"
        );
    }

    #[test]
    fn validate_accepts_different_dim_fact_vector_space() {
        // #742: a populating space may legitimately have a *different* dimension
        // than the active `embed_dim`. The fact_vectors row must be validated
        // against ITS space's dim (8), not the active dim (4) — so this snapshot,
        // whose shadow vectors are 8-wide for an 8-dim shadow space, must pass.
        use crate::inspect::types::{EmbeddingSpaceSnapshot, FactVectorSnapshot};
        let snapshot = snapshot_with(
            vec![fact_with_embedding(1, vec![0.1, 0.2, 0.3, 0.4])],
            vec![],
            vec![EmbeddingSpaceSnapshot {
                name: "shadow8".into(),
                status: "populating".into(),
                fingerprint: crate::types::EmbeddingFingerprint::new("big-model", "test", 8),
            }],
            vec![FactVectorSnapshot {
                fact_id: 1,
                space_id: "shadow8".into(),
                embedding: vec![0.0; 8],
            }],
        );
        validate_snapshot(&snapshot).unwrap();
    }

    #[test]
    fn validate_rejects_fact_vector_unknown_space() {
        use crate::inspect::types::FactVectorSnapshot;
        let snapshot = snapshot_with(
            vec![fact_with_embedding(1, vec![0.1, 0.2, 0.3, 0.4])],
            vec![],
            vec![], // no embedding_spaces — the fact_vectors space is unresolvable
            vec![FactVectorSnapshot {
                fact_id: 1,
                space_id: "ghost".into(),
                embedding: vec![0.7; 4],
            }],
        );
        let err = validate_snapshot(&snapshot).unwrap_err();
        assert!(
            matches!(err, MemoryError::Internal(ref m) if m.contains("unknown embedding space")),
            "expected unknown-space Internal error, got {err:?}"
        );
    }

    /// #1131: each of the six restored tables starts above the exported mark or its highest
    /// row, whichever is higher; a mark for a table restore does not write is ignored.
    #[test]
    fn restore_takes_each_exported_mark_or_the_highest_row() {
        const TABLES: [&str; 6] = ["scopes", "events", "facts", "edges", "summaries", "lineage"];
        let sequences_after = |marks: &[(&str, i64)]| {
            let mut snapshot =
                snapshot_with(vec![fact_with_embedding(1, vec![])], vec![], vec![], vec![]);
            snapshot.sequences = marks.iter().map(|&(t, s)| (t.to_owned(), s)).collect();
            let conn = open_memory().unwrap();
            init_schema(&conn).unwrap();
            migrate(&conn, None).unwrap();
            restore_snapshot_into(&conn, &snapshot).unwrap();
            let mut stmt = conn
                .prepare("SELECT name, seq FROM sqlite_sequence")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<BTreeMap<String, i64>>>()
                .unwrap()
        };

        let above: Vec<(&str, i64)> = TABLES
            .iter()
            .map(|&t| (t, if t == "facts" { 11 } else { 10 }))
            .chain([("activities", 99)])
            .collect();
        let restored = sequences_after(&above);
        for &(table, mark) in &above[..6] {
            assert_eq!(restored.get(table), Some(&mark), "{table}");
        }
        assert_ne!(
            restored.get("activities"),
            Some(&99),
            "restore writes no activities mark"
        );

        let below: Vec<(&str, i64)> = TABLES.iter().map(|&t| (t, -5)).collect();
        let restored = sequences_after(&below);
        assert_eq!(
            restored.get("facts"),
            Some(&1),
            "the highest restored row wins"
        );
        assert_eq!(restored.get("events"), Some(&0));
    }

    /// #1144: dedup's watermark and generation are restored only under the snapshot's `facts`
    /// id mark, which every new fact id then exceeds.
    #[test]
    fn restore_carries_dedup_state_only_under_the_facts_mark() {
        use crate::store::facts::{CONSOLIDATION_GENERATION, DEDUP_WATERMARK};
        let restored = |facts_mark: Option<i64>, watermark: Option<&str>| {
            let mut snapshot =
                snapshot_with(vec![fact_with_embedding(1, vec![])], vec![], vec![], vec![]);
            if let Some(mark) = facts_mark {
                snapshot.sequences.insert("facts".into(), mark);
            }
            if let Some(w) = watermark {
                snapshot.config.insert(DEDUP_WATERMARK.into(), w.into());
            }
            snapshot
                .config
                .insert(CONSOLIDATION_GENERATION.into(), "3".into());
            let conn = open_memory().unwrap();
            init_schema(&conn).unwrap();
            migrate(&conn, None).unwrap();
            restore_snapshot_into(&conn, &snapshot).unwrap();
            (
                get_config(&conn, DEDUP_WATERMARK).unwrap(),
                get_config(&conn, CONSOLIDATION_GENERATION).unwrap(),
            )
        };
        let some = |v: &str| Some(v.to_owned());
        assert_eq!(restored(None, Some("5")), (None, None), "no id marks");
        assert_eq!(restored(Some(5), Some("5")), (some("5"), some("3")));
        assert_eq!(restored(Some(5), Some("6")), (None, None), "above its mark");
        assert_eq!(restored(Some(5), None), (None, some("3")));
    }

    /// A restore whose facts all wait has no identity: the store records the validated
    /// header's dimension, never a snapshot's own config value for it (#1021).
    #[test]
    fn a_restored_store_whose_facts_all_wait_records_the_header_dimension() {
        let mut snapshot =
            snapshot_with(vec![fact_with_embedding(1, vec![])], vec![], vec![], vec![]);
        snapshot.config.insert("embed_dim".into(), "8".into());
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        restore_snapshot_into(&conn, &snapshot).unwrap();
        assert_eq!(
            get_config(&conn, "embed_dim").unwrap().as_deref(),
            Some("4")
        );
    }

    #[test]
    fn a_restored_store_without_an_identity_keeps_the_header_dimension() {
        // No waiting fact and no identity: an emptied store, or a pre-#613 dump whose only
        // dimension record was `config.embed_dim`, which restore no longer imports.
        let mut snapshot = snapshot_with(vec![], vec![], vec![], vec![]);
        snapshot.config.insert("embed_dim".into(), "8".into());
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        restore_snapshot_into(&conn, &snapshot).unwrap();
        assert_eq!(
            get_config(&conn, "embed_dim").unwrap().as_deref(),
            Some("4")
        );
    }

    #[cfg(feature = "test-util")]
    #[tokio::test]
    async fn a_waiting_fact_round_trips_through_dump_and_restore() {
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        engine
            .add_fact(
                &AddFactRequest {
                    content: "embedded fact".into(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                std::sync::Arc::new(crate::test_utils::MockEmbedder::fixed4())
                    as std::sync::Arc<dyn EmbeddingProvider>,
                None,
            )
            .await
            .unwrap();
        let waiting = crate::test_utils::seed_waiting_fact(&engine, "waiting fact", true).await;
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("dump.json");
        engine
            .dump_state(&DumpFormat::Json(json_path.clone()))
            .await
            .unwrap();

        let snapshot = read_snapshot(&json_path).unwrap();
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        restore_snapshot_into(&conn, &snapshot).unwrap();

        let (width, attempts, enqueued_at, next_attempt_at, failed_at): (
            i64,
            i64,
            String,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT length(f.embedding), q.attempts, q.enqueued_at, q.next_attempt_at, q.failed_at
                   FROM facts f JOIN embed_queue q ON q.fact_id = f.id WHERE f.id = ?1",
                [waiting],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!((width, attempts, failed_at), (0, 0, None), "queued again");
        assert_eq!(enqueued_at, next_attempt_at);
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM embed_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(queued, 1, "only the fact without a vector is queued");

        let wrong_width = snapshot_with(
            vec![fact_with_embedding(1, vec![0.1, 0.2, 0.3])],
            vec![],
            vec![],
            vec![],
        );
        assert!(matches!(
            validate_snapshot(&wrong_width),
            Err(MemoryError::EmbeddingDimension {
                expected: 4,
                actual: 3
            })
        ));
    }

    #[test]
    fn restore_rejects_dim_mismatch_end_to_end() {
        // The whole restore path refuses a dim-mismatched snapshot up front,
        // before any row is written (atomic refusal, not a partial import).
        let snapshot = snapshot_with(
            vec![fact_with_embedding(1, vec![0.1, 0.2, 0.3])], // 3 != embed_dim 4
            vec![],
            vec![],
            vec![],
        );
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        let err = restore_snapshot_into(&conn, &snapshot).unwrap_err();
        assert!(
            matches!(err, MemoryError::EmbeddingDimension { .. }),
            "expected EmbeddingDimension, got {err:?}"
        );
        // Nothing was imported.
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "no facts should be written on a rejected restore");
    }

    // --- Persisted-format serialization tests (super-qa #505) ---

    /// Equivalence guard: documents that the canonical serializers and the
    /// historical `Debug + to_lowercase` shape coincide on every current
    /// variant. This intentionally encodes the coincidence so the test fails
    /// the day a multi-word or renamed variant breaks it — the latent footgun
    /// the restore path used to rely on.
    #[test]
    fn canonical_serializers_match_debug_lowercase() {
        use crate::store::facts::fact_type_to_str;
        use crate::store::summaries::level_to_str;
        use crate::types::{ConsolidationLevel, FactType};

        for ft in [FactType::Episodic, FactType::Semantic, FactType::Procedural] {
            assert_eq!(
                fact_type_to_str(&ft),
                format!("{ft:?}").to_lowercase(),
                "fact_type_to_str diverged from Debug+to_lowercase for {ft:?}"
            );
        }

        for level in [
            ConsolidationLevel::Local,
            ConsolidationLevel::Cluster,
            ConsolidationLevel::Global,
        ] {
            assert_eq!(
                level_to_str(&level),
                format!("{level:?}").to_lowercase(),
                "level_to_str diverged from Debug+to_lowercase for {level:?}"
            );
        }
    }

    /// On-disk cross-path compatibility: a fact written via `FactStore::insert`
    /// and the same `FactType` written via `restore_facts` must produce the
    /// identical `fact_type` column string. Likewise for a summary's `level`
    /// column. Guards against the restore path drifting from the canonical
    /// write path (the read-side `str_to_*` parsers only accept the canonical
    /// strings).
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "exhaustive round-trip test covering all FactType and ConsolidationLevel variants; extracting helpers would scatter the assertions"
    )]
    fn restore_writes_canonical_column_strings() {
        use crate::store::facts::FactStore;
        use crate::types::Timestamp;
        use crate::types::{ConsolidationLevel, FactType, NewFact};

        // 1. Write one fact per FactType through the canonical insert path and
        //    record the raw on-disk fact_type column string.
        let canon = open_memory().unwrap();
        init_schema(&canon).unwrap();
        migrate(&canon, None).unwrap();
        let store = FactStore::new(&canon, DIM);
        let now = Timestamp::now();
        let mut canonical_ft: HashMap<FactType, String> = HashMap::new();
        for ft in [FactType::Episodic, FactType::Semantic, FactType::Procedural] {
            let id = store
                .insert(&NewFact {
                    content: format!("fact {ft:?}"),
                    content_hash: format!("ch{ft:?}"),
                    embedding: vec![0.1, 0.2, 0.3, 0.4],
                    fact_type: ft,
                    t_created: now,
                    t_expired: None,
                    t_valid: None,
                    t_invalid: None,
                    source_event_id: None,
                    base_importance: 0.0,
                    access_count: 0,
                    last_accessed: now,
                    metadata: serde_json::json!({}),
                    scope_id: 1,
                    is_pinned: false,
                })
                .unwrap();
            let col: String = canon
                .query_row("SELECT fact_type FROM facts WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap();
            canonical_ft.insert(ft, col);
        }

        // 2. Build a snapshot whose facts cover every FactType and whose
        //    summaries cover every ConsolidationLevel, then restore it into a
        //    fresh DB.
        let make_fact = |id: i64, ft: FactType| crate::types::Fact {
            id,
            content: format!("snap {ft:?}"),
            content_hash: format!("h{id}"),
            embedding: vec![0.1, 0.2, 0.3, 0.4],
            fact_type: ft,
            t_created: now,
            t_expired: None,
            t_valid: None,
            t_invalid: None,
            source_event_id: None,
            base_importance: 0.0,
            access_count: 0,
            last_accessed: now,
            metadata: serde_json::json!({}),
            scope_id: 1,
            is_pinned: false,
            importance_score: 0.0,
            surfaced_at: None,
        };
        let make_summary = |id: i64, level: ConsolidationLevel| crate::types::Summary {
            id,
            content: format!("summary {level:?}"),
            embedding: vec![0.1, 0.2, 0.3, 0.4],
            level,
            source_fact_ids: vec![],
            created_at: now,
            scope_id: 1,
        };
        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: DIM,
            facts: vec![
                make_fact(1, FactType::Episodic),
                make_fact(2, FactType::Semantic),
                make_fact(3, FactType::Procedural),
            ],
            edges: vec![],
            summaries: vec![
                make_summary(1, ConsolidationLevel::Local),
                make_summary(2, ConsolidationLevel::Cluster),
                make_summary(3, ConsolidationLevel::Global),
            ],
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![],
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        };

        let restored = open_memory().unwrap();
        init_schema(&restored).unwrap();
        migrate(&restored, None).unwrap();
        restore_snapshot_into(&restored, &snapshot).unwrap();

        // 3a. Raw fact_type column strings must be the canonical lowercase
        //     names AND must match the canonical insert path byte-for-byte.
        for (ft, expected_literal) in [
            (FactType::Episodic, "episodic"),
            (FactType::Semantic, "semantic"),
            (FactType::Procedural, "procedural"),
        ] {
            let col: String = restored
                .query_row(
                    "SELECT fact_type FROM facts WHERE content = ?1",
                    [format!("snap {ft:?}")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                col, expected_literal,
                "restore wrote wrong fact_type for {ft:?}"
            );
            assert_eq!(
                col, canonical_ft[&ft],
                "restore vs FactStore::insert disagree on fact_type column for {ft:?}"
            );
        }

        // 3b. Raw level column strings must be the canonical lowercase names.
        for (level, expected_literal) in [
            (ConsolidationLevel::Local, "local"),
            (ConsolidationLevel::Cluster, "cluster"),
            (ConsolidationLevel::Global, "global"),
        ] {
            let col: String = restored
                .query_row(
                    "SELECT level FROM summaries WHERE content = ?1",
                    [format!("summary {level:?}")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                col, expected_literal,
                "restore wrote wrong level for {level:?}"
            );
        }
    }

    // --- Serde backward-compat test ---

    #[test]
    fn event_deserializes_without_optional_fields() {
        // Simulate an older snapshot JSON that lacks origin_node_id, sequence_id.
        let json = r#"{
            "id": 1,
            "timestamp": "2026-01-01T00:00:00Z",
            "event_type": "Interaction",
            "payload": {},
            "source": "test",
            "session_id": null,
            "scope_id": 1,
            "created_at": null,
            "event_revision": 1
        }"#;
        let event: crate::types::Event = serde_json::from_str(json).unwrap();
        assert_eq!(event.origin_node_id, "local");
        assert_eq!(event.sequence_id, 0);
    }

    // --- fact_vectors dump/restore (#623 T5) ---

    #[tokio::test]
    async fn round_trip_preserves_fact_vectors() {
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        // Ingest facts (records the active "default" identity in facts.embedding).
        let mut ids = Vec::new();
        for c in ["a", "b"] {
            let id = engine
                .add_fact(
                    &AddFactRequest {
                        content: c.into(),
                        fact_type: FactType::Semantic,
                        source_event_id: None,
                        scope: None,
                        opts: None,
                    },
                    std::sync::Arc::new(crate::test_utils::MockEmbedder::fixed4())
                        as std::sync::Arc<dyn EmbeddingProvider>,
                    None,
                )
                .await
                .unwrap();
            ids.push(id);
        }
        // Stage a populating space with distinct shadow vectors (an in-progress
        // reconstruction): fact_vectors now holds non-active rows.
        let shadow_fp = crate::types::EmbeddingFingerprint::new("shadow-model", "test", DIM);
        engine
            .storage()
            .begin_populating_space("shadow", &shadow_fp)
            .await
            .unwrap();
        let rows: Vec<(i64, Vec<f32>)> = ids.iter().map(|&id| (id, vec![0.7_f32; DIM])).collect();
        engine
            .storage()
            .write_backfill_batch("shadow", rows)
            .await
            .unwrap();

        // Dump → the streamed snapshot carries the shadow vectors.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dump.json");
        engine
            .dump_state(&DumpFormat::Json(path.clone()))
            .await
            .unwrap();
        let snapshot = read_snapshot(&path).unwrap();
        assert_eq!(snapshot.fact_vectors.len(), 2, "shadow vectors captured");
        assert!(
            snapshot
                .fact_vectors
                .iter()
                .all(|fv| fv.space_id == "shadow" && fv.embedding == vec![0.7_f32; DIM])
        );

        // Restore into a fresh DB: the FK order (spaces → facts → fact_vectors) holds.
        let conn2 = open_memory().unwrap();
        init_schema(&conn2).unwrap();
        migrate(&conn2, None).unwrap();
        restore_snapshot_into(&conn2, &snapshot).unwrap();

        let n: i64 = conn2
            .query_row(
                "SELECT COUNT(*) FROM fact_vectors WHERE space_id = 'shadow'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2, "shadow vectors survived restore");
        // The active vectors (facts.embedding) round-trip unchanged.
        let blob: Vec<u8> = conn2
            .query_row("SELECT embedding FROM facts WHERE id = ?1", [ids[0]], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            crate::store::deserialize_embedding(&blob, DIM).unwrap(),
            vec![0.1, 0.2, 0.3, 0.4],
            "active vector unchanged (still in facts.embedding)"
        );
    }

    #[test]
    fn pre_623_snapshot_defaults_empty_fact_vectors() {
        // A snapshot predating #623 has no `fact_vectors` field — serde(default)
        // makes it deserialize to empty (the active vectors are in facts[].embedding).
        let json = r#"{"schema_version":13,"storage_epoch":1,"embed_dim":4,"facts":[],
            "edges":[],"summaries":[],"scopes":[],"events":[],"lineage":[],
            "embedding_spaces":[],"config":{}}"#;
        let snapshot: EngineSnapshot = serde_json::from_str(json).unwrap();
        assert!(
            snapshot.fact_vectors.is_empty(),
            "absent fact_vectors defaults to empty"
        );
    }

    // --- MANAGED_CONFIG_KEYS exclusion during restore (#316) ---

    /// Restore must NOT import the keys in [`MANAGED_CONFIG_KEYS`] from a snapshot's
    /// `config` map — those rows are owned by `init_schema`/`migrate`. A hand-crafted
    /// snapshot carrying `schema_version: "9999"` (and the other managed keys) must
    /// leave the DB's own managed values intact, while a non-managed `custom_key` IS
    /// imported.
    ///
    /// Non-vacuous & mutation-proof: the expected values are *asymmetric* — the
    /// managed `schema_version` must stay `CURRENT_SCHEMA_VERSION` and reject
    /// the snapshot's "9999"; `storage_epoch` must stay "1" and reject "9999"; the
    /// custom key must equal exactly "imported-value". If a regression dropped the
    /// `!MANAGED_CONFIG_KEYS.contains(...)` filter, `schema_version` would become
    /// "9999" and `storage_epoch` "9999" — both caught here. `embedding_meta` is the
    /// legacy managed key: it must NOT land in `config` (it is consumed by the
    /// embedding-space restore fallback instead), so its config row stays absent.
    #[test]
    fn restore_does_not_import_managed_config_keys() {
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();

        // Sanity: the DB's own managed values before restore.
        assert_eq!(
            get_config(&conn, "schema_version").unwrap().as_deref(),
            Some(CURRENT_SCHEMA_VERSION.to_string().as_str())
        );
        assert_eq!(
            get_config(&conn, "storage_epoch").unwrap().as_deref(),
            Some(STORAGE_EPOCH.to_string().as_str())
        );

        // A legacy embedding_meta value: valid fingerprint JSON so the embedding-space
        // restore fallback consumes it (embedding_spaces is empty) rather than erroring.
        let fp = crate::types::EmbeddingFingerprint::new("legacy", "test", 4);
        let mut config = BTreeMap::new();
        config.insert("schema_version".to_string(), "9999".to_string());
        config.insert("storage_epoch".to_string(), "9999".to_string());
        config.insert(
            "embedding_meta".to_string(),
            serde_json::to_string(&fp).unwrap(),
        );
        config.insert("custom_key".to_string(), "imported-value".to_string());
        // The last nightly run names units the snapshot does not carry (#1289).
        config.insert("nightly_last_run".to_string(), "{}".to_string());
        // What became of a list at the start of the server the snapshot came from (#1356).
        config.insert("denylist_at_start".to_string(), "{}".to_string());

        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 4,
            facts: vec![],
            edges: vec![],
            summaries: vec![],
            scopes: vec![],
            events: vec![],
            lineage: vec![],
            embedding_spaces: vec![], // empty → legacy embedding_meta fallback runs
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config,
        };

        restore_snapshot_into(&conn, &snapshot).unwrap();

        // Managed keys: the DB's own values survive; the snapshot's "9999" is rejected.
        assert_eq!(
            get_config(&conn, "schema_version").unwrap().as_deref(),
            Some(CURRENT_SCHEMA_VERSION.to_string().as_str()),
            "managed schema_version must NOT be overwritten by the snapshot"
        );
        assert_eq!(
            get_config(&conn, "storage_epoch").unwrap().as_deref(),
            Some(STORAGE_EPOCH.to_string().as_str()),
            "managed storage_epoch must NOT be overwritten by the snapshot"
        );
        // The legacy managed key is never copied into `config` (it routes to the
        // embedding-space registry instead).
        assert!(
            get_config(&conn, "embedding_meta").unwrap().is_none(),
            "embedding_meta is managed → must not be imported as a config row"
        );
        // ...but its value WAS consumed: the identity landed in the registry.
        assert_eq!(
            crate::store::embedding_meta::load(&conn).unwrap(),
            Some(fp),
            "legacy embedding_meta value reconstructed into the registry"
        );

        assert!(
            get_config(&conn, "nightly_last_run").unwrap().is_none(),
            "a restored store has had no nightly run"
        );
        assert!(
            get_config(&conn, "denylist_at_start").unwrap().is_none(),
            "no server has started on a restored store"
        );

        // The non-managed custom key IS imported, verbatim.
        assert_eq!(
            get_config(&conn, "custom_key").unwrap().as_deref(),
            Some("imported-value"),
            "non-managed config keys must be imported"
        );
    }

    // --- MAX_SNAPSHOT_SIZE file-cap guard for read_snapshot (#464) ---

    /// The 4 GiB cap of the *public* [`read_snapshot`] entry point fires on an
    /// oversized on-disk file — proved without materializing 4 GiB by `set_len`-ing
    /// a sparse file to `MAX_SNAPSHOT_SIZE + 1` (the proven technique from
    /// `engine/snapshot.rs`'s binary-loader cap). #877 added the cap+1 decompression
    /// logic and tests the *parameterized* `read_snapshot_capped`; the remaining gap
    /// is that the public `read_snapshot` actually wires [`MAX_SNAPSHOT_SIZE`] as its
    /// cap. This pins that wiring: a `MAX_SNAPSHOT_SIZE + 1` file is rejected with the
    /// distinct [`MemoryError::SnapshotTooLarge`] carrying exactly that cap.
    ///
    /// Mutation-proof: it asserts the error's `cap` equals `MAX_SNAPSHOT_SIZE` — a
    /// regression that passed a *different* cap (e.g. `u64::MAX`, disabling the guard)
    /// would either not fire at all or carry the wrong cap, failing the match. The
    /// sparse file occupies ~0 real disk bytes, so the test stays cheap.
    #[test]
    fn read_snapshot_rejects_file_over_max_snapshot_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.json");
        let f = File::create(&path).unwrap();
        // Sparse: logical length = cap + 1, physical bytes ~= 0.
        f.set_len(MAX_SNAPSHOT_SIZE + 1).unwrap();
        drop(f);

        let err = read_snapshot(&path).unwrap_err();
        assert!(
            matches!(err, MemoryError::SnapshotTooLarge { cap } if cap == MAX_SNAPSHOT_SIZE),
            "expected SnapshotTooLarge {{ cap: {MAX_SNAPSHOT_SIZE} }} from the public \
             read_snapshot, got {err:?}"
        );
    }

    // --- Lineage restore orchestration (#465) ---

    /// The restore *orchestration* (step 7 of [`restore_snapshot_into`]) must carry a
    /// non-empty `lineage` section through `LineageStore::insert_raw`, AND reset the
    /// lineage autoincrement so a post-restore insert gets an id strictly greater than
    /// any imported `lineage_id`. Every in-module restore fixture uses `lineage: vec![]`,
    /// so this step-7 wiring + the autoincrement reset were untested end-to-end.
    ///
    /// Non-vacuous & mutation-proof on *distinct* values:
    /// - The imported row preserves its explicit `lineage_id = 42` and
    ///   `wisdom_fact_id = 1` (asymmetric, so a column swap is caught).
    /// - `COUNT(lineage) == 1` (a dropped step-7 loop would give 0).
    /// - A fresh `insert_raw` afterwards lands at `lineage_id > 42` (a missing
    ///   autoincrement reset would collide/reuse a low id).
    #[test]
    fn restore_roundtrip_with_lineage() {
        use crate::types::Timestamp;
        use crate::types::{LineageSnapshotEntry, PromotionProvenance};

        // One wisdom fact + two source facts so the lineage references resolve.
        let wisdom = fact_with_embedding(1, vec![0.1, 0.2, 0.3, 0.4]);
        let src_a = fact_with_embedding(10, vec![0.1, 0.2, 0.3, 0.4]);
        let src_b = fact_with_embedding(20, vec![0.1, 0.2, 0.3, 0.4]);

        let imported_lineage_id = 42_i64;
        let entry = LineageSnapshotEntry {
            lineage_id: imported_lineage_id,
            wisdom_fact_id: 1,
            source_fact_ids: vec![10, 20],
            provenance: PromotionProvenance {
                source_count: 2,
                session_count: 1,
                date_range_start: Timestamp::now(),
                date_range_end: Timestamp::now(),
                confidence: 0.77,
                method_version: "test-v1".into(),
                representative_ids: vec![10, 20],
            },
        };

        let snapshot = EngineSnapshot {
            sequences: BTreeMap::new(),
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            storage_epoch: STORAGE_EPOCH,
            embed_dim: 4,
            facts: vec![wisdom, src_a, src_b],
            edges: vec![],
            summaries: vec![],
            scopes: vec![],
            events: vec![],
            lineage: vec![entry],
            embedding_spaces: vec![],
            fact_vectors: vec![],
            tombstones: vec![],
            lifecycle_receipts: vec![],
            lifecycle_segments: vec![],
            prompts: vec![],
            config: BTreeMap::new(),
        };

        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();
        restore_snapshot_into(&conn, &snapshot).unwrap();

        // Exactly one lineage row, with the imported PK + wisdom fact preserved.
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM lineage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "step-7 must import the one lineage row");
        let (lid, wfid): (i64, i64) = conn
            .query_row("SELECT lineage_id, wisdom_fact_id FROM lineage", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(lid, imported_lineage_id, "explicit lineage_id preserved");
        assert_eq!(
            wfid, 1,
            "wisdom_fact_id preserved (not swapped with lineage_id)"
        );

        // The source chain round-tripped through insert_raw.
        let store = LineageStore::new(&conn);
        assert_eq!(store.get_source_fact_ids(1).unwrap(), vec![10, 20]);

        // ID-continuity after restore: a fresh post-restore insert (via the
        // validating `insert`, which omits `lineage_id` and lets the table assign the
        // next AUTOINCREMENT value) must land STRICTLY ABOVE the imported id, never
        // colliding with or reusing it. This guards the consumer-visible guarantee
        // that imported provenance ids stay stable while new rows extend past them.
        //
        // Note: with an explicit `lineage_id = 42` row present, SQLite already raises
        // its internal AUTOINCREMENT floor to 42 on that insert, so this assertion
        // does not in isolation prove the manual `reset_autoincrement("lineage", …)`
        // call fires — it proves the end-to-end continuity property, which is what a
        // caller relies on. The step-7 import wiring is what the COUNT/id assertions
        // above pin; the `reset_autoincrement` floor-raise itself — the case where the
        // sequence must be lifted ABOVE the highest physically-inserted rowid — is
        // pinned non-vacuously by [`reset_autoincrement_raises_sequence_floor`].
        let new_id = store
            .insert(
                &crate::types::NewLineageRecord {
                    wisdom_fact_id: 10, // a different, existing fact (unique wisdom_fact_id)
                    source_fact_ids: vec![20],
                },
                &PromotionProvenance {
                    source_count: 1,
                    session_count: 1,
                    date_range_start: Timestamp::now(),
                    date_range_end: Timestamp::now(),
                    confidence: 0.5,
                    method_version: "post".into(),
                    representative_ids: vec![20],
                },
            )
            .unwrap();
        assert!(
            new_id > imported_lineage_id,
            "post-restore lineage id {new_id} must exceed imported {imported_lineage_id}"
        );
    }

    /// Direct, non-vacuous proof that [`reset_autoincrement`] *raises* a table's
    /// `sqlite_sequence` floor above the highest physically-inserted rowid — the case
    /// the end-to-end [`restore_roundtrip_with_lineage`] test cannot witness.
    ///
    /// The vacuity it closes: a snapshot restore inserts each row with its *explicit*
    /// `lineage_id`, and `SQLite` already lifts the AUTOINCREMENT floor to the largest
    /// inserted id on that very insert. So `reset_autoincrement(_, "lineage", max)`,
    /// where `max` equals the highest inserted id, is a no-op for the floor — asserting
    /// "next id > max" there proves nothing about the reset call. The genuine job of
    /// `reset_autoincrement` is to set the floor to a value the inserted rows did NOT
    /// reach, so subsequent caller inserts never collide with ids the snapshot reserved
    /// above its physical rows. This test exercises exactly that gap.
    ///
    /// Setup: a lineage table with one inserted row at `lineage_id = 5` (natural floor
    /// 5), then `reset_autoincrement(_, "lineage", 1000)`. A fresh AUTOINCREMENT insert
    /// must land at `1001` — proving the floor was lifted from 5 to 1000, not merely
    /// left at the natural 5.
    ///
    /// Mutation-proof: with the `reset_autoincrement` call removed (or its `max_id`
    /// lowered to ≤ 5, or the `INSERT INTO sqlite_sequence` dropped) the next id would
    /// be `6`, not `1001`, and the assertion fails. The `+1` floor semantics are pinned
    /// to a single value, so neither an off-by-one nor a swallowed reset survives.
    #[test]
    fn reset_autoincrement_raises_sequence_floor() {
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn, None).unwrap();

        // Two active wisdom facts so the lineage FKs resolve (lineage has a UNIQUE
        // index on wisdom_fact_id, so the seed row and the post-reset insert must
        // anchor to *different* facts). Fact 1 anchors the seed row; fact 2 the insert.
        conn.execute(
            "INSERT INTO facts (id, content, content_hash, embedding, fact_type, t_created, last_accessed) \
             VALUES (1, 'w1', 'h1', X'00', 'semantic', datetime('now'), datetime('now')), \
                    (2, 'w2', 'h2', X'00', 'semantic', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        let store = LineageStore::new(&conn);
        store
            .insert_raw(&crate::types::LineageSnapshotEntry {
                lineage_id: 5,
                wisdom_fact_id: 1,
                source_fact_ids: vec![],
                provenance: crate::types::PromotionProvenance {
                    source_count: 0,
                    session_count: 0,
                    date_range_start: crate::types::Timestamp::now(),
                    date_range_end: crate::types::Timestamp::now(),
                    confidence: 0.0,
                    method_version: "seed".into(),
                    representative_ids: vec![],
                },
            })
            .unwrap();

        // Precondition: the natural floor is 5 (set by the explicit insert above),
        // which is what a missing/no-op reset would leave behind.
        let floor_before: i64 = conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'lineage'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            floor_before, 5,
            "explicit insert sets the natural floor to 5"
        );

        // The unit under test: lift the floor to 1000 — far above the highest
        // physically-inserted rowid (5).
        reset_autoincrement(&conn, "lineage", 1000).unwrap();

        // A fresh AUTOINCREMENT insert (validating path omits lineage_id) must land at
        // 1001 — only possible if the floor was lifted from 5 to 1000. Anchors on the
        // *second* wisdom fact (the first already owns the seed row; wisdom_fact_id is
        // UNIQUE).
        let new_id = store
            .insert(
                &crate::types::NewLineageRecord {
                    wisdom_fact_id: 2,
                    source_fact_ids: vec![],
                },
                &crate::types::PromotionProvenance {
                    source_count: 0,
                    session_count: 0,
                    date_range_start: crate::types::Timestamp::now(),
                    date_range_end: crate::types::Timestamp::now(),
                    confidence: 0.0,
                    method_version: "after".into(),
                    representative_ids: vec![],
                },
            )
            .unwrap();
        assert_eq!(
            new_id, 1001,
            "reset_autoincrement must lift the floor to 1000 so the next id is 1001 \
             (natural floor was only 5) — a no-op/missing reset would yield 6"
        );
    }

    // --- NotImplemented compression arms when feature disabled (#466) ---

    /// gzip magic on a snapshot file, with `compress-gzip` disabled, must surface a
    /// clear [`MemoryError::NotImplemented`] (not a serde/Io error). Mutation-proof:
    /// asserts the variant AND that the message names "gzip" — a regression that
    /// returned a generic error or mislabelled the format fails the match/contains.
    #[cfg(not(feature = "compress-gzip"))]
    #[test]
    fn read_snapshot_gzip_without_feature_is_not_implemented() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.json.gz");
        // gzip magic [0x1f, 0x8b, ...] — detect_compression routes to read_gzip.
        std::fs::write(&path, [0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00]).unwrap();
        let err = read_snapshot(&path).unwrap_err();
        assert!(
            matches!(err, MemoryError::NotImplemented(ref m) if m.contains("gzip")),
            "expected NotImplemented naming gzip, got {err:?}"
        );
    }

    /// zstd magic on a snapshot file, with `compress-zstd` disabled, must surface a
    /// clear [`MemoryError::NotImplemented`] naming "zstd".
    #[cfg(not(feature = "compress-zstd"))]
    #[test]
    fn read_snapshot_zstd_without_feature_is_not_implemented() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.json.zst");
        // zstd magic [0x28, 0xb5, 0x2f, 0xfd] — routes to read_zstd.
        std::fs::write(&path, [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x00]).unwrap();
        let err = read_snapshot(&path).unwrap_err();
        assert!(
            matches!(err, MemoryError::NotImplemented(ref m) if m.contains("zstd")),
            "expected NotImplemented naming zstd, got {err:?}"
        );
    }

    // --- EngineSnapshot serde roundtrip proptest (#467) ---

    mod proptest_snapshot {
        use super::*;
        use crate::types::Timestamp;
        use crate::types::{
            ConsolidationLevel, Edge, Event, EventType, Fact, FactType, LineageSnapshotEntry,
            PromotionProvenance, ScopeNode, Summary,
        };
        use proptest::prelude::*;

        const PDIM: usize = 4;

        /// A bounded, valid UTC timestamp (avoids extreme-year edge cases
        /// that don't survive RFC3339; the snapshot wire format is RFC3339-based).
        fn arb_ts() -> impl Strategy<Value = Timestamp> {
            // 2000-01-01 .. ~2100 in seconds.
            (946_684_800_i64..4_102_444_800_i64)
                .prop_map(|s| Timestamp::from_timestamp(s, 0).expect("valid timestamp"))
        }

        fn arb_opt_ts() -> impl Strategy<Value = Option<Timestamp>> {
            proptest::option::of(arb_ts())
        }

        /// A finite embedding of exactly `PDIM` floats (NaN/inf don't survive JSON).
        fn arb_embedding() -> impl Strategy<Value = Vec<f32>> {
            proptest::collection::vec(-1.0e3_f32..1.0e3_f32, PDIM..=PDIM)
        }

        fn arb_fact_type() -> impl Strategy<Value = FactType> {
            prop_oneof![
                Just(FactType::Episodic),
                Just(FactType::Semantic),
                Just(FactType::Procedural),
            ]
        }

        fn arb_level() -> impl Strategy<Value = ConsolidationLevel> {
            prop_oneof![
                Just(ConsolidationLevel::Local),
                Just(ConsolidationLevel::Cluster),
                Just(ConsolidationLevel::Global),
            ]
        }

        fn arb_fact() -> impl Strategy<Value = Fact> {
            (
                1..10_000i64,
                ".*",
                arb_embedding(),
                arb_fact_type(),
                arb_ts(),
                arb_opt_ts(),
                arb_opt_ts(),
                arb_opt_ts(),
                proptest::option::of(1..10_000i64),
                any::<bool>(),
            )
                .prop_map(
                    |(
                        id,
                        content,
                        embedding,
                        ft,
                        t_created,
                        t_expired,
                        t_valid,
                        t_invalid,
                        sev,
                        pinned,
                    )| {
                        Fact {
                            id,
                            content,
                            content_hash: format!("h{id}"),
                            embedding,
                            fact_type: ft,
                            t_created,
                            t_expired,
                            t_valid,
                            t_invalid,
                            source_event_id: sev,
                            base_importance: 0.5,
                            access_count: i64::from(pinned),
                            last_accessed: t_created,
                            metadata: serde_json::json!({"k": id}),
                            scope_id: 1,
                            is_pinned: pinned,
                            importance_score: 0.25,
                            surfaced_at: None,
                        }
                    },
                )
        }

        fn arb_edge() -> impl Strategy<Value = Edge> {
            (
                1..10_000i64,
                1..10_000i64,
                1..10_000i64,
                arb_ts(),
                arb_opt_ts(),
            )
                .prop_map(|(id, src, tgt, t_created, t_expired)| Edge {
                    id,
                    source_fact_id: src,
                    target_fact_id: tgt,
                    relation_type: "rel".into(),
                    weight: 0.5,
                    t_created,
                    t_expired,
                    scope_id: 1,
                })
        }

        fn arb_summary() -> impl Strategy<Value = Summary> {
            (
                1..10_000i64,
                ".*",
                arb_embedding(),
                arb_level(),
                proptest::collection::vec(1..10_000i64, 0..4),
                arb_ts(),
            )
                .prop_map(|(id, content, embedding, level, src, created_at)| Summary {
                    id,
                    content,
                    embedding,
                    level,
                    source_fact_ids: src,
                    created_at,
                    scope_id: 1,
                })
        }

        fn arb_event() -> impl Strategy<Value = Event> {
            (1..10_000i64, arb_ts(), proptest::option::of(".*")).prop_map(
                |(id, timestamp, session_id)| Event {
                    id,
                    timestamp,
                    event_type: EventType::Interaction,
                    payload: serde_json::json!({"e": id}),
                    source: "test".into(),
                    session_id,
                    scope_id: 1,
                    origin_node_id: "local".into(),
                    sequence_id: id,
                    created_at: Some(timestamp),
                    event_revision: 1,
                },
            )
        }

        fn arb_lineage() -> impl Strategy<Value = LineageSnapshotEntry> {
            (
                1..10_000i64,
                1..10_000i64,
                proptest::collection::vec(1..10_000i64, 0..4),
                arb_ts(),
                arb_ts(),
            )
                .prop_map(|(lineage_id, wisdom_fact_id, src, start, end)| {
                    LineageSnapshotEntry {
                        lineage_id,
                        wisdom_fact_id,
                        source_fact_ids: src,
                        provenance: PromotionProvenance {
                            source_count: 1,
                            session_count: 1,
                            date_range_start: start,
                            date_range_end: end,
                            confidence: 0.5,
                            method_version: "v".into(),
                            representative_ids: vec![],
                        },
                    }
                })
        }

        fn arb_snapshot() -> impl Strategy<Value = EngineSnapshot> {
            (
                proptest::collection::vec(arb_fact(), 0..4),
                proptest::collection::vec(arb_edge(), 0..4),
                proptest::collection::vec(arb_summary(), 0..4),
                proptest::collection::vec(arb_event(), 0..4),
                proptest::collection::vec(arb_lineage(), 0..3),
            )
                .prop_map(|(facts, edges, summaries, events, lineage)| {
                    let scopes = vec![ScopeNode {
                        id: 1,
                        parent_id: None,
                        label: "root".into(),
                        depth: 0,
                    }];
                    let mut config = BTreeMap::new();
                    config.insert("custom".to_string(), "value".to_string());
                    EngineSnapshot {
                        sequences: BTreeMap::new(),
                        schema_version: SNAPSHOT_SCHEMA_VERSION,
                        storage_epoch: STORAGE_EPOCH,
                        embed_dim: PDIM,
                        facts,
                        edges,
                        summaries,
                        scopes,
                        events,
                        lineage,
                        embedding_spaces: vec![],
                        fact_vectors: vec![],
                        tombstones: vec![],
                        lifecycle_receipts: vec![],
                        lifecycle_segments: vec![],
                        prompts: vec![],
                        config,
                    }
                })
        }

        proptest! {
            /// `serialize → deserialize → serialize` is byte-stable for arbitrary
            /// `EngineSnapshot`s, and the scalar/length invariants survive. This is the
            /// dump↔restore wire contract: any serde drift (a renamed field, a
            /// non-round-tripping timestamp, a dropped collection element) breaks the
            /// JSON stability check or a length assertion.
            ///
            /// `EngineSnapshot` is not `PartialEq` (it nests `serde_json::Value` and
            /// float scores), so JSON-value stability stands in for structural equality
            /// — the same approach as the example-based `engine_snapshot_roundtrip`.
            #[test]
            fn engine_snapshot_serde_roundtrip(snapshot in arb_snapshot()) {
                let json1 = serde_json::to_value(&snapshot).expect("serialize #1");
                let recovered: EngineSnapshot =
                    serde_json::from_value(json1.clone()).expect("deserialize");
                let json2 = serde_json::to_value(&recovered).expect("serialize #2");
                prop_assert_eq!(&json1, &json2, "snapshot JSON not stable across roundtrip");

                // Scalar + collection-length invariants (catch a dropped/duplicated
                // element that a coincidental value-equality might miss).
                prop_assert_eq!(snapshot.schema_version, recovered.schema_version);
                prop_assert_eq!(snapshot.storage_epoch, recovered.storage_epoch);
                prop_assert_eq!(snapshot.embed_dim, recovered.embed_dim);
                prop_assert_eq!(snapshot.facts.len(), recovered.facts.len());
                prop_assert_eq!(snapshot.edges.len(), recovered.edges.len());
                prop_assert_eq!(snapshot.summaries.len(), recovered.summaries.len());
                prop_assert_eq!(snapshot.events.len(), recovered.events.len());
                prop_assert_eq!(snapshot.lineage.len(), recovered.lineage.len());
                prop_assert_eq!(snapshot.config, recovered.config);
            }
        }
    }
    // --- The lifecycle tables (#1025) ---

    use crate::types::lifecycle::{
        Actor, BodyFault, Content, Delivery, NeutralRecord, ParseClass, ParseFailure, Recorded,
        StopOutcome, ToolOutcome,
    };
    use crate::types::{
        EventType, NewEvent,
        inspect::{LifecycleReceiptSnapshot, LifecycleSegmentSnapshot},
    };

    const CALL: &str = "0123456789abcdef";

    async fn send(engine: &MemoryEngine, id: &str, secs: i64, content: Content) {
        let now = crate::types::Timestamp::now();
        let delivery = Delivery {
            machine: "laptop".into(),
            event_id: id.into(),
            time: crate::types::Timestamp::from_ymd_hms(2026, 11, 21, 9, 0, 0).unwrap()
                + crate::types::Duration::seconds(secs),
            seq: 1,
            harness: "claude-code".into(),
            client_version: "1.0.0".into(),
            body_sha256: *blake3::hash(id.as_bytes()).as_bytes(),
            body_size: 10,
            received_at: now,
            home: "user:u/project:p".into(),
            provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        };
        let record = NeutralRecord {
            session_id: "s".into(),
            actor: Actor::Main,
            cwd: None,
            harness_version: None,
            content,
        };
        let recorded = engine
            .record_lifecycle_event(&delivery, Ok(record), &[])
            .await
            .unwrap();
        assert!(
            matches!(recorded, Recorded::Stored { .. }),
            "{id}: {recorded:?}"
        );
    }

    /// An engine holding two segments of one session (the first ended, the second open), a
    /// quarantined body, and a tool event linked to an ME call record.
    async fn lifecycle_engine() -> MemoryEngine {
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        engine
        .ingest_at(
            "unscoped:laptop",
            &NewEvent {
                timestamp: crate::types::Timestamp::now(),
                event_type: EventType::MemoryOp,
                payload: serde_json::json!({ "call": CALL, "machine": "laptop", "tool": "recall" }),
                source: "mcp".into(),
                session_id: None,
                scope_id: 1,
                origin_node_id: "mcp".into(),
                sequence_id: 0,
                created_at: None,
            },
        )
        .await
        .unwrap();
        let start = |source: &str| Content::SessionStart {
            source: Some(source.into()),
        };
        send(&engine, "a", 0, start("startup")).await;
        let call = Content::ToolUse {
            tool: "recall".into(),
            input: serde_json::json!({}),
            result: Some(format!("call {CALL}\n{{}}")),
            outcome: ToolOutcome::Success,
            paths: vec![],
            call: Some(CALL.into()),
            dedup_window_secs: Some(300),
        };
        send(&engine, "b", 5, call).await;
        let stop = Content::Stop {
            outcome: StopOutcome::Completed,
            message: Some("the answer".into()),
        };
        send(&engine, "c", 6, stop).await;
        send(&engine, "d", 7, Content::SessionEnd { reason: None }).await;
        send(&engine, "e", 100, start("resume")).await;
        let torn = engine
            .record_lifecycle_event(
                &Delivery {
                    event_id: "q".into(),
                    ..quarantined_delivery()
                },
                Err(BodyFault::Parse(ParseFailure {
                    class: ParseClass::NotJson,
                    line: 1,
                    column: 2,
                })),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(torn, Recorded::Quarantined);
        engine
    }

    fn quarantined_delivery() -> Delivery {
        let now = crate::types::Timestamp::now();
        Delivery {
            machine: "laptop".into(),
            event_id: "q".into(),
            time: now,
            seq: 1,
            harness: "claude-code".into(),
            client_version: "1.0.0".into(),
            body_sha256: [9; 32],
            body_size: 5,
            received_at: now,
            home: "unscoped:laptop".into(),
            provenance: serde_json::json!({}),
        }
    }

    async fn dumped(engine: &MemoryEngine, dir: &std::path::Path, name: &str) -> EngineSnapshot {
        let path = dir.join(name);
        engine
            .dump_state(&DumpFormat::Json(path.clone()))
            .await
            .unwrap();
        read_snapshot(&path).unwrap()
    }

    #[tokio::test]
    async fn json_round_trip_keeps_lifecycle_rows() {
        let dir = tempfile::tempdir().unwrap();
        let source = lifecycle_engine().await;
        let before = dumped(&source, dir.path(), "before.json").await;
        assert_eq!(
            before.lifecycle_receipts.len(),
            6,
            "five events and a quarantine"
        );
        assert_eq!(before.lifecycle_segments.len(), 2);
        assert!(
            before
                .lifecycle_receipts
                .iter()
                .any(|r| r.call_event.is_some())
        );
        assert!(
            before
                .lifecycle_receipts
                .iter()
                .any(|r| r.quarantine.is_some())
        );
        let ended = before
            .lifecycle_segments
            .iter()
            .find(|s| s.ended_by.is_some())
            .unwrap();
        assert!(ended.final_fact.is_some() && ended.main_turns > 0);
        assert!(
            before
                .lifecycle_segments
                .iter()
                .any(|s| s.ended_by.is_none())
        );

        let db = dir.path().join("restored.db");
        let config = crate::engine::EngineConfig::new(db.clone(), DIM);
        let mut restored =
            MemoryEngine::restore_json(&dir.path().join("before.json"), &config).unwrap();
        let after = dumped(&restored, dir.path(), "after.json").await;

        assert_eq!(after.lifecycle_receipts, before.lifecycle_receipts);
        assert_eq!(after.lifecycle_segments, before.lifecycle_segments);
        // Idempotency survives the restore: a resend of the stored event is a duplicate, and the
        // quarantine count is kept.
        let again = restored
            .record_lifecycle_event(
                &Delivery {
                    event_id: "a".into(),
                    body_sha256: *blake3::hash(b"a").as_bytes(),
                    ..quarantined_delivery()
                },
                Err(BodyFault::Unmappable("resent")),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(again, Recorded::Duplicate);
        restored.close().await.unwrap();
        assert_eq!(crate::read_quarantined(&db).unwrap(), 1);
    }

    /// #1339: a restored export holds the same prompts and tombstones, names included; an older
    /// release's export, with no prompts and no names, restores as before; a tombstone that names
    /// a prompt the snapshot lacks is refused before the write.
    #[tokio::test]
    async fn json_round_trip_keeps_prompts_and_the_tombstones_that_name_them() {
        let dir = tempfile::tempdir().unwrap();
        let source = MemoryEngine::builder(DIM).build().unwrap();
        let recorded = source
            .record_lifecycle_event(
                &Delivery {
                    event_id: "p".into(),
                    home: "user:alice/project:demo".into(),
                    ..quarantined_delivery()
                },
                Ok(NeutralRecord {
                    session_id: "s".into(),
                    actor: Actor::Main,
                    cwd: None,
                    harness_version: None,
                    content: Content::Prompt {
                        text: Some("why does the heron wade in the shallows".into()),
                    },
                }),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(recorded, Recorded::Stored { fact: None });
        let mut before = dumped(&source, dir.path(), "before.json").await;
        let [prompt] = before.prompts.as_slice() else {
            panic!("one prompt: {:?}", before.prompts);
        };
        assert_eq!(prompt.content, "why does the heron wade in the shallows");
        // The forget of slice 2, written as the store keeps it: a tombstone that names the prompt.
        before.tombstones.push(crate::types::Tombstone {
            fact_id: None,
            content_hash: prompt.content_hash.clone(),
            reason: Some("typed by mistake".into()),
            forgotten_at: prompt.at,
            record_event_id: None,
            prior_t_expired: None,
            prior_t_invalid: None,
            prompt_event_id: Some(prompt.event_id),
        });
        let write = |name: &str, snapshot: &serde_json::Value| {
            let path = dir.path().join(name);
            std::fs::write(&path, serde_json::to_vec(snapshot).unwrap()).unwrap();
            path
        };
        let restore = |name: &str, path: &std::path::Path| {
            let config = crate::engine::EngineConfig::new(dir.path().join(name), DIM);
            MemoryEngine::restore_json(path, &config)
        };

        let full = write("full.json", &serde_json::to_value(&before).unwrap());
        let restored = restore("full.db", &full).unwrap();
        let after = dumped(&restored, dir.path(), "after.json").await;
        assert_eq!(after.prompts, before.prompts);
        assert_eq!(after.tombstones, before.tombstones);

        // An older release's export: no prompts, no name on the tombstone.
        let mut older = serde_json::to_value(&before).unwrap();
        older.as_object_mut().unwrap().remove("prompts").unwrap();
        older["tombstones"][0]
            .as_object_mut()
            .unwrap()
            .remove("prompt_event_id")
            .unwrap();
        let restored = restore("older.db", &write("older.json", &older)).unwrap();
        let after = dumped(&restored, dir.path(), "older-after.json").await;
        assert_eq!(after.prompts.len(), 0);
        assert_eq!(after.tombstones.len(), 1);
        assert_eq!(after.tombstones[0].prompt_event_id, None);

        // A name with no prompt behind it.
        let mut dangling = serde_json::to_value(&before).unwrap();
        dangling.as_object_mut().unwrap().remove("prompts").unwrap();
        let refused = restore("dangling.db", &write("dangling.json", &dangling)).unwrap_err();
        assert!(refused.to_string().contains("names prompt"), "{refused}");
    }

    #[tokio::test]
    async fn a_snapshot_without_lifecycle_rows_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let engine = MemoryEngine::builder(DIM).build().unwrap();
        let snapshot = dumped(&engine, dir.path(), "plain.json").await;
        let mut legacy = serde_json::to_value(&snapshot).unwrap();
        let object = legacy.as_object_mut().unwrap();
        object.remove("lifecycle_receipts").unwrap();
        object.remove("lifecycle_segments").unwrap();

        let loaded: EngineSnapshot = serde_json::from_value(legacy).unwrap();

        assert!(loaded.lifecycle_receipts.is_empty() && loaded.lifecycle_segments.is_empty());
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        restore_snapshot_into(&conn, &loaded).unwrap();
    }

    fn receipt(
        event_row: Option<i64>,
        quarantine: Option<serde_json::Value>,
    ) -> LifecycleReceiptSnapshot {
        LifecycleReceiptSnapshot {
            machine: "laptop".into(),
            event_id: "x".into(),
            body_sha256: "0".repeat(64),
            received_at: crate::types::Timestamp::now(),
            event_row,
            call_event: None,
            quarantine,
        }
    }

    #[test]
    fn restore_rejects_a_receipt_off_its_links() {
        let valid = |snapshot: &EngineSnapshot| validate_snapshot(snapshot).is_ok();
        let mut snapshot = snapshot_with(vec![], vec![], vec![], vec![]);
        snapshot.lifecycle_receipts = vec![receipt(None, Some(serde_json::json!({})))];
        assert!(valid(&snapshot), "a quarantine alone");

        let cases = [
            ("an event the snapshot lacks", receipt(Some(7), None)),
            (
                "both an event and a quarantine",
                receipt(Some(7), Some(serde_json::json!({}))),
            ),
            ("neither", receipt(None, None)),
            (
                "a call record the snapshot lacks",
                LifecycleReceiptSnapshot {
                    call_event: Some(8),
                    ..receipt(None, Some(serde_json::json!({})))
                },
            ),
            (
                "a short digest",
                LifecycleReceiptSnapshot {
                    body_sha256: "0".repeat(63),
                    ..receipt(None, Some(serde_json::json!({})))
                },
            ),
        ];
        for (name, bad) in cases {
            snapshot.lifecycle_receipts = vec![bad];
            assert!(!valid(&snapshot), "{name}");
        }

        let segment = |final_fact, ended_by: Option<&str>| LifecycleSegmentSnapshot {
            id: 1,
            machine: "laptop".into(),
            session_id: "s".into(),
            number: 1,
            start_key: "k".into(),
            last_key: "k".into(),
            received_at: crate::types::Timestamp::now(),
            counts: serde_json::json!({}),
            main_turns: 0,
            final_key: None,
            final_fact,
            ended_by: ended_by.map(str::to_owned),
            ended_at: None,
        };
        snapshot.lifecycle_receipts = vec![];
        snapshot.lifecycle_segments = vec![segment(None, Some("idle"))];
        assert!(valid(&snapshot), "an ended segment");
        for (name, bad) in [
            ("a fact the snapshot lacks", segment(Some(3), None)),
            ("an unknown end", segment(None, Some("bored"))),
        ] {
            snapshot.lifecycle_segments = vec![bad];
            assert!(!valid(&snapshot), "{name}");
        }
    }

    #[test]
    fn a_target_with_only_receipts_is_not_empty() {
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
        "INSERT INTO lifecycle_receipts (machine, event_id, body_sha256, received_at, quarantine)
             VALUES ('laptop', 'x', zeroblob(32), '2026-11-21T09:00:00.000000Z', '{}')",
        [],
    )
    .unwrap();

        let err = assert_empty_db(&conn).unwrap_err();

        assert!(err.to_string().contains("not empty"), "{err}");
    }
}
