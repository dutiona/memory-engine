//! Erasure (#1023): the store's one hard delete, as one transaction's statements.
//!
//! [`erase`] takes the tables the lifecycle route added (#1025 the receipts and segments, #1029
//! the recall log; the backfill upload, #1026, adds no table, and every row it writes names its
//! machine where this already looks):
//! select what the target owns, then delete children before parents, each adding its count
//! to `deleted`. Every id set is bound as one JSON array, so no erasure meets SQLite's
//! bound-variable cap.

use std::collections::BTreeMap;

use me_types::types::Timestamp;
use rusqlite::{Connection, params};
use serde_json::json;

use me_types::error::{ConflictError, MemoryError, Result, StorageError};
use me_types::limits::check_json_size;
use me_types::types::{EraseReport, EraseTarget, is_dns_label, machine_bucket};

use super::UpcasterRegistry;
use super::edges::EdgeStore;
use super::facts::FactStore;
use super::tombstones::{self, append_maintenance};

fn ids(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(sql).map_err(StorageError::backend)?;
    stmt.query_map(params, |r| r.get(0))
        .map_err(StorageError::backend)?
        .collect::<rusqlite::Result<Vec<i64>>>()
        .map_err(|e| StorageError::backend(e).into())
}

fn json_ids(ids: &[i64]) -> Result<String> {
    serde_json::to_string(ids).map_err(|e| StorageError::backend(e).into())
}

fn exec(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<usize> {
    conn.execute(sql, params)
        .map_err(|e| StorageError::backend(e).into())
}

/// What an erasure takes: the bucket's path and subtree (by machine), the events it deletes, the
/// import events whose receipts it deletes, and every fact it deletes, wisdom closure included.
struct Selection {
    machine: Option<String>,
    bucket: Option<String>,
    subtree: Vec<i64>,
    events: Vec<i64>,
    imported: Vec<i64>,
    taken: Vec<i64>,
}

/// Refuse a target no erasure can mean, before anything is touched.
pub(crate) fn validate(target: &EraseTarget) -> Result<()> {
    match target {
        EraseTarget::Machine(machine) if !is_dns_label(machine.as_bytes()) => {
            Err(MemoryError::Conflict(ConflictError::PolicyParameter(
                format!("a machine is a lowercase DNS label: {machine:?}"),
            )))
        }
        _ => Ok(()),
    }
}

/// The events that recorded the import of `facts`, one receipt each.
///
/// # Errors
///
/// `Conflict(PolicyParameter)` when dropping a receipt would not bring one of them back: it has
/// none, or a forget blocks its text. Two kinds of fact name an event with a receipt and still
/// count as having none:
///
/// - a session's capture (only its event has a session): its segment counted the event, and would
///   count it again;
/// - a fact added by hand beside an import's event: the import made the first fact that names the
///   event, and stamped it with its machine.
fn import_events(conn: &Connection, facts: &[i64]) -> Result<Vec<i64>> {
    let mut stmt = conn
        .prepare(
            "SELECT f.id, f.content, e.id FROM facts f
             LEFT JOIN events e ON e.id = f.source_event_id AND e.session_id IS NULL
                   AND EXISTS (SELECT 1 FROM lifecycle_receipts r
                               WHERE r.event_row = e.id
                                 AND r.machine = json_extract(f.metadata, '$.machine'))
                   AND NOT EXISTS (SELECT 1 FROM facts a
                                   WHERE a.source_event_id = e.id AND a.id < f.id)
             WHERE f.id IN (SELECT value FROM json_each(?1)) ORDER BY f.id",
        )
        .map_err(StorageError::backend)?;
    let rows = stmt
        .query_map(params![json_ids(facts)?], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(StorageError::backend)?
        .collect::<rusqlite::Result<Vec<(i64, String, Option<i64>)>>>()
        .map_err(StorageError::backend)?;
    let (mut events, mut without, mut forgotten) = (Vec::new(), Vec::new(), Vec::new());
    for (fact, content, event) in rows {
        match event {
            None => without.push(fact),
            Some(_) if tombstones::blocks(conn, &content)? => forgotten.push(fact),
            Some(event) => events.push(event),
        }
    }
    let refuse = |why: String| {
        Err(MemoryError::Conflict(ConflictError::PolicyParameter(
            format!("nothing erased: {why}"),
        )))
    };
    if !without.is_empty() {
        return refuse(format!(
            "facts {without:?} have no import receipt to drop; only a memory imported from a \
             memory file or a claude-mem store has one"
        ));
    }
    if !forgotten.is_empty() {
        return refuse(format!(
            "a forget blocks the text of facts {forgotten:?}, so no upload could bring them back; \
             unforget them first"
        ));
    }
    Ok(events)
}

fn select(conn: &Connection, target: &EraseTarget) -> Result<Selection> {
    // The bucket subtree, the machine's events and the facts seeding the erasure.
    let (bucket, subtree, mut events, seed) = match target {
        EraseTarget::Fact(id) => (
            None,
            Vec::new(),
            Vec::new(),
            ids(conn, "SELECT id FROM facts WHERE id = ?1", params![id])?,
        ),
        EraseTarget::Facts(wanted) | EraseTarget::FactsWithReceipts(wanted) => (
            None,
            Vec::new(),
            Vec::new(),
            ids(
                conn,
                "SELECT id FROM facts WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY id",
                params![json_ids(wanted)?],
            )?,
        ),
        // `erase` answers a prompt before any selection.
        EraseTarget::Prompt(_) => (None, Vec::new(), Vec::new(), Vec::new()),
        EraseTarget::Machine(machine) => {
            let bucket = machine_bucket(machine);
            let subtree = ids(
                conn,
                "WITH RECURSIVE sub(id) AS (
                     SELECT id FROM scopes WHERE parent_id = 1 AND label = ?1
                     UNION SELECT s.id FROM scopes s JOIN sub ON s.parent_id = sub.id)
                 SELECT id FROM sub ORDER BY id",
                params![bucket],
            )?;
            let subtree_json = json_ids(&subtree)?;
            let events = ids(
                conn,
                "SELECT id FROM events
                 WHERE scope_id IN (SELECT value FROM json_each(?1))
                    OR CASE WHEN json_valid(payload)
                            THEN json_extract(payload, '$.machine') END = ?2
                 ORDER BY id",
                params![subtree_json, machine],
            )?;
            let seed = ids(
                conn,
                "SELECT id FROM facts
                 WHERE scope_id IN (SELECT value FROM json_each(?1))
                    OR json_extract(metadata, '$.machine') = ?2
                    OR source_event_id IN (SELECT value FROM json_each(?3))
                 ORDER BY id",
                params![subtree_json, machine, json_ids(&events)?],
            )?;
            (Some(bucket), subtree, events, seed)
        }
    };
    // Every wisdom fact derived from a taken fact, transitively.
    let taken = ids(
        conn,
        "WITH RECURSIVE taken(id) AS (
             SELECT value FROM json_each(?1)
             UNION
             SELECT l.wisdom_fact_id FROM lineage l, json_each(l.source_fact_ids) j, taken t
             WHERE j.value = t.id)
         SELECT id FROM taken ORDER BY id",
        params![json_ids(&seed)?],
    )?;
    let mut imported = Vec::new();
    if let EraseTarget::FactsWithReceipts(_) = target {
        imported = import_events(conn, &seed)?;
        events = ids(
            conn,
            "SELECT value FROM json_each(?1)
             WHERE NOT EXISTS (SELECT 1 FROM facts
                               WHERE source_event_id = value
                                 AND id NOT IN (SELECT value FROM json_each(?2)))",
            params![json_ids(&imported)?, json_ids(&taken)?],
        )?;
    }
    Ok(Selection {
        machine: match target {
            EraseTarget::Machine(machine) => Some(machine.clone()),
            EraseTarget::Fact(_)
            | EraseTarget::Facts(_)
            | EraseTarget::FactsWithReceipts(_)
            | EraseTarget::Prompt(_) => None,
        },
        bucket,
        subtree,
        events,
        imported,
        taken,
    })
}

/// Drop the deleted documents' tokens from the older segments of both full-text indexes.
fn optimize_text_indexes(conn: &Connection) -> Result<()> {
    exec(
        conn,
        "INSERT INTO facts_fts(facts_fts) VALUES ('optimize')",
        [],
    )?;
    super::prompts::optimize(conn)
}

/// The prompts of `events` (#1339): the events' foreign key takes them with their events, so they
/// are counted before.
fn prompts_of(conn: &Connection, events: &[i64]) -> Result<usize> {
    let prompts = conn
        .query_row(
            "SELECT COUNT(*) FROM prompts WHERE event_id IN (SELECT value FROM json_each(?1))",
            params![json_ids(events)?],
            |r| r.get::<_, i64>(0),
        )
        .map_err(StorageError::backend)?;
    Ok(usize::try_from(prompts).unwrap_or_default())
}

/// Delete what `sel` takes, children first, and count each kind.
fn delete(conn: &Connection, dim: usize, sel: &Selection) -> Result<BTreeMap<String, usize>> {
    let taken_json = json_ids(&sel.taken)?;
    // A tombstone keeps its hash: the block outlives its fact.
    exec(
        conn,
        "UPDATE fact_tombstones SET reason = NULL, prior_t_expired = NULL, prior_t_invalid = NULL
         WHERE fact_id IN (SELECT value FROM json_each(?1))",
        params![taken_json],
    )?;
    let summaries = exec(
        conn,
        "DELETE FROM summaries WHERE EXISTS (
             SELECT 1 FROM json_each(CASE WHEN json_valid(summaries.source_fact_ids)
                                          THEN summaries.source_fact_ids ELSE '[]' END) j
             WHERE j.value IN (SELECT value FROM json_each(?1)))",
        params![taken_json],
    )?;
    let edges = EdgeStore::new(conn).hard_delete_incident_to_facts(&sel.taken)?;
    let activities = exec(
        conn,
        "DELETE FROM activities
         WHERE promoted_fact_id IN (SELECT value FROM json_each(?1))
            OR scope_id IN (SELECT value FROM json_each(?2))
            OR machine = ?3",
        params![taken_json, json_ids(&sel.subtree)?, sel.machine],
    )?;
    let checkpoints = match &sel.bucket {
        Some(bucket) => exec(
            conn,
            "DELETE FROM session_checkpoints
             WHERE scope_path = ?1 OR substr(scope_path, 1, length(?1) + 1) = ?1 || '/'",
            params![bucket],
        )?,
        None => 0,
    };
    if let Some(machine) = &sel.machine {
        super::memory_folder::forget_machine(conn, machine)?;
    }
    // A machine's receipts name its events, which go below; a segment names a fact.
    let (receipts, quarantined, segments, injections, uptake) = if let Some(machine) = &sel.machine
    {
        (
            exec(
                conn,
                "DELETE FROM lifecycle_receipts WHERE machine = ?1 AND quarantine IS NULL",
                params![machine],
            )?,
            exec(
                conn,
                "DELETE FROM lifecycle_receipts WHERE machine = ?1 AND quarantine IS NOT NULL",
                params![machine],
            )?,
            exec(
                conn,
                "DELETE FROM lifecycle_segments WHERE machine = ?1",
                params![machine],
            )?,
            // The recall log names its machine and holds only event and fact IDs (#1029).
            exec(
                conn,
                "DELETE FROM recall_injections WHERE machine = ?1",
                params![machine],
            )?,
            exec(
                conn,
                "DELETE FROM recall_uptake WHERE machine = ?1",
                params![machine],
            )?,
        )
    } else {
        let freed = exec(
            conn,
            "DELETE FROM lifecycle_receipts
                 WHERE event_row IN (SELECT value FROM json_each(?1))",
            params![json_ids(&sel.imported)?],
        )?;
        (freed, 0, 0, 0, 0)
    };
    super::embed_queue::forget_errors_of(conn, &sel.taken)?;
    let facts = FactStore::new(conn, dim).hard_delete_ids(&sel.taken)?;
    let prompts = prompts_of(conn, &sel.events)?;
    let events = exec(
        conn,
        "DELETE FROM events WHERE id IN (SELECT value FROM json_each(?1))",
        params![json_ids(&sel.events)?],
    )?;
    optimize_text_indexes(conn)?;
    Ok([
        ("activities", activities),
        ("checkpoints", checkpoints),
        ("edges", edges),
        ("events", events),
        ("facts", facts),
        ("injections", injections),
        ("prompts", prompts),
        ("quarantined", quarantined),
        ("receipts", receipts),
        ("segments", segments),
        ("summaries", summaries),
        ("uptake", uptake),
    ]
    .into_iter()
    .map(|(kind, n)| (kind.to_owned(), n))
    .collect())
}

/// Erase `target` per [`Retraction::erase`](me_storage::Retraction::erase), inside the
/// caller's transaction, without the post-commit purge. Returns the report with
/// `purged == false`.
///
/// # Errors
///
/// `Conflict(PolicyParameter)` for an invalid machine name, `Conflict(PayloadTooLarge)`
/// for an oversized record, `MemoryError::Storage` on SQL failure.
pub fn erase(
    conn: &Connection,
    registry: &UpcasterRegistry,
    target: &EraseTarget,
    dim: usize,
    now: Timestamp,
) -> Result<EraseReport> {
    validate(target)?;
    if let EraseTarget::Prompt(event_id) = target {
        return erase_prompt(conn, registry, *event_id, now);
    }
    let sel = select(conn, target)?;
    let taken_json = json_ids(&sel.taken)?;
    // What the erasure leaves behind, read before any edge goes.
    let orphaned = ids(
        conn,
        "SELECT DISTINCT e.target_fact_id FROM edges e JOIN facts f ON f.id = e.target_fact_id
         WHERE e.source_fact_id IN (SELECT value FROM json_each(?1))
           AND e.target_fact_id NOT IN (SELECT value FROM json_each(?1))
           AND e.relation_type IN ('supersedes', 'contradicts')
           AND f.t_expired IS NOT NULL
         ORDER BY e.target_fact_id",
        params![taken_json],
    )?;
    let copies = ids(
        conn,
        "SELECT id FROM facts
         WHERE id NOT IN (SELECT value FROM json_each(?1))
           AND content IN (SELECT content FROM facts
                           WHERE id IN (SELECT value FROM json_each(?1)))
         ORDER BY id",
        params![taken_json],
    )?;
    // The #1020 link: each erased fact whose source event survives.
    let mut stmt = conn
        .prepare(
            "SELECT id, source_event_id FROM facts
             WHERE id IN (SELECT value FROM json_each(?1)) AND source_event_id IS NOT NULL
               AND source_event_id NOT IN (SELECT value FROM json_each(?2))
             ORDER BY id",
        )
        .map_err(StorageError::backend)?;
    let linked = stmt
        .query_map(params![taken_json, json_ids(&sel.events)?], |r| {
            Ok(json!({ "fact": r.get::<_, i64>(0)?, "source_event": r.get::<_, i64>(1)? }))
        })
        .map_err(StorageError::backend)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::backend)?;

    let deleted = delete(conn, dim, &sel)?;
    if deleted.values().any(|n| *n > 0) {
        let payload = json!({
            "op": "erase",
            "target": target,
            "linked": linked,
            "orphaned": orphaned.len(),
            "copies": copies.len(),
            "deleted": deleted,
        });
        check_json_size(&payload, "erase record")?;
        append_maintenance(conn, registry, payload, now)?;
    }
    Ok(EraseReport {
        target: target.clone(),
        deleted,
        erased_facts: sel.taken,
        orphaned,
        copies,
        purged: false,
        purge_error: None,
    })
}

/// Erase one prompt (#1339): [`prompts::erase`](super::prompts::erase) and its maintenance
/// record. A prompt that is not kept deletes nothing and records nothing.
fn erase_prompt(
    conn: &Connection,
    registry: &UpcasterRegistry,
    event_id: i64,
    now: Timestamp,
) -> Result<EraseReport> {
    let target = EraseTarget::Prompt(event_id);
    let erased = super::prompts::erase(conn, event_id, now)?;
    let deleted: BTreeMap<String, usize> = [("prompts".to_owned(), usize::from(erased))].into();
    if erased {
        append_maintenance(
            conn,
            registry,
            json!({ "op": "erase", "target": target, "deleted": deleted }),
            now,
        )?;
    }
    Ok(EraseReport {
        target,
        deleted,
        erased_facts: Vec::new(),
        orphaned: Vec::new(),
        copies: Vec::new(),
        purged: false,
        purge_error: None,
    })
}
