//! The prompts of past sessions, kept for `recall` (#1339): the `prompts` table, one row per
//! main-agent prompt event, with its full-text index (`prompts_fts`, kept by triggers) and its
//! vector.
//!
//! A row is written whether a tombstone blocks its text or not: every read filters. Each vector
//! and each refusal is stamped with the digest of the embedding identity that made it
//! (`embedded_by`), so the table needs nothing from `embedding_spaces`: a row stamped otherwise
//! is made again, and a search compares only vectors of its query's own identity.

use me_types::error::{MemoryError, Result, StorageError};
use me_types::types::inspect::PromptSnapshot;
use me_types::types::search::RRF_K;
use me_types::types::{
    AddedPrompts, EmbeddingFailure, NewPrompt, NextPrompt, PendingPrompt, PromptHit,
    PromptQueueStatus, PromptSearch, StoredPrompt, Timestamp,
};
use rusqlite::{Connection, OptionalExtension, params};

use super::facts::content_hash;
use super::{
    classify, deserialize_embedding, parse_optional_timestamp, parse_timestamp, serialize_embedding,
};

/// What the drain still has to do under `?1`: every row but one this identity already embedded
/// or refused.
const DUE: &str = "NOT (embedded_by IS ?1 AND (embedding IS NOT NULL OR failed_at IS NOT NULL))";

/// The backlog, whoever asks: no vector and no refusal. The predicate of `idx_prompts_waiting`.
const WAITING: &str = "embedding IS NULL AND failed_at IS NULL";

/// What another identity embedded or refused, the rest of [`DUE`], read stamp by stamp from
/// `idx_prompts_stamped`, whose predicate opens each: the earliest prompt of the first stamp
/// after `?1`, below `?2` in the first, and the earliest prompt with no stamp at all. Each is
/// one seek in the index's own order, and a store has few stamps, one per model it knew.
const STALE_BELOW: &str = "(embedding IS NOT NULL OR failed_at IS NOT NULL)
                           AND embedded_by > ?1 AND embedded_by < ?2";
const STALE_ABOVE: &str = "(embedding IS NOT NULL OR failed_at IS NOT NULL) AND embedded_by > ?1";
const STALE_NONE: &str = "(embedding IS NOT NULL OR failed_at IS NOT NULL) AND embedded_by IS NULL";

/// Keep the prompt of event `event_id`, due for its vector at `now`; `false` when the event
/// already has its row.
///
/// # Errors
///
/// `MemoryError::Storage` on a write failure.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert(
    conn: &Connection,
    event_id: i64,
    scope_id: i64,
    machine: &str,
    session_id: &str,
    at: Timestamp,
    content: &str,
    now: Timestamp,
) -> Result<bool> {
    let added = conn
        .execute(
            "INSERT INTO prompts (event_id, scope_id, machine, session_id, at, content,
                                  content_hash, next_attempt_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (event_id) DO NOTHING",
            params![
                event_id,
                scope_id,
                machine,
                session_id,
                at.to_rfc3339(),
                content,
                content_hash(content),
                now.to_rfc3339()
            ],
        )
        .map_err(classify)?;
    Ok(added == 1)
}

/// The prompt the drain embeds next under `identity`, among the rows this identity has neither
/// embedded nor refused.
///
/// The backlog goes first: the prompt with no vector and no refusal that has the smallest
/// `(next_attempt_at, event_id)`, when it is due. Only when none of those is due does a prompt
/// that another identity embedded or refused go: new prompts are found by their vectors before
/// the old ones are made again. Those are read stamp by stamp, the earliest prompt of each, so
/// a prompt that keeps backing off never hides a due one of another model. When none is due,
/// the answer is the earliest time any of them is.
///
/// # Errors
///
/// `MemoryError::Storage` on a query failure or an unparseable timestamp.
pub fn next(conn: &Connection, now: Timestamp, identity: &str) -> Result<NextPrompt> {
    // The backlog first (`idx_prompts_waiting`), then what another identity stamped
    // (`idx_prompts_stamped`): indexed reads in their index's order, so a step of the drain
    // reads a few candidate rows, however many prompts are kept.
    let read = |filter: &str, order: &str, bounds: &[&str]| {
        conn.query_row(
            &format!(
                "SELECT event_id, content, attempts, next_attempt_at, embedded_by FROM prompts
                  WHERE {filter} ORDER BY {order} LIMIT 1"
            ),
            rusqlite::params_from_iter(bounds),
            |r| {
                Ok((
                    PendingPrompt {
                        event_id: r.get(0)?,
                        content: r.get(1)?,
                        attempts: u32::try_from(r.get::<_, i64>(2)?).unwrap_or(u32::MAX),
                    },
                    parse_timestamp(&r.get::<_, String>(3)?)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(StorageError::backend)
    };
    // The earliest candidate so far: once one is due, it is the answer.
    let mut best: Option<(PendingPrompt, Timestamp)> = None;
    let mut offer = |item: PendingPrompt, at: Timestamp| {
        if best
            .as_ref()
            .is_none_or(|(held, held_at)| (at, item.event_id) < (*held_at, held.event_id))
        {
            best = Some((item, at));
        }
        at <= now
    };
    let by_stamp = "embedded_by, next_attempt_at, event_id";
    let mut due = read(WAITING, "next_attempt_at, event_id", &[])?
        .is_some_and(|(item, at, _)| offer(item, at));
    if !due && let Some((item, at, _)) = read(STALE_NONE, by_stamp, &[])? {
        due = offer(item, at);
    }
    // Stamp by stamp on each side of the asker's: a stamp whose earliest prompt backs off
    // must not hide the next stamp's, which may be due.
    for (filter, before) in [(STALE_BELOW, Some(identity)), (STALE_ABOVE, None)] {
        let mut after = if before.is_some() {
            String::new()
        } else {
            identity.to_owned()
        };
        while !due {
            let bounds: Vec<&str> = std::iter::once(after.as_str()).chain(before).collect();
            let Some((item, at, stamp)) = read(filter, by_stamp, &bounds)? else {
                break;
            };
            due = offer(item, at);
            // The filter gives rows with a stamp only.
            let Some(stamp) = stamp else { break };
            after = stamp;
        }
    }
    Ok(match best {
        None => NextPrompt::Idle,
        Some((item, at)) if at <= now => NextPrompt::Due(item),
        Some((_, at)) => NextPrompt::NotBefore(at),
    })
}

/// Write the vector `identity` made for prompt `event_id`, over any other.
///
/// `false` when the prompt is gone.
///
/// # Errors
///
/// `MemoryError::EmbeddingDimension` if `embedding` is not `expected_dim` wide, or
/// `MemoryError::Storage` on a write failure; nothing is written on any error.
pub fn complete(
    conn: &Connection,
    event_id: i64,
    embedding: &[f32],
    identity: &str,
    expected_dim: usize,
) -> Result<bool> {
    if embedding.len() != expected_dim {
        return Err(MemoryError::EmbeddingDimension {
            expected: expected_dim,
            actual: embedding.len(),
        });
    }
    let written = conn
        .execute(
            "UPDATE prompts SET embedding = ?2, embedded_by = ?3, attempts = 0, last_error = NULL,
                                failed_at = NULL
              WHERE event_id = ?1",
            params![event_id, serialize_embedding(embedding), identity],
        )
        .map_err(classify)?;
    Ok(written == 1)
}

/// Record a failed attempt of `identity` on prompt `event_id`.
///
/// `Retry` reschedules it, `Fail` refuses it under this identity and drops a vector another
/// one made, `Hold` changes nothing. `error` is kept on the row, already redacted.
///
/// # Errors
///
/// `MemoryError::Storage` on a write failure.
pub fn record_failure(
    conn: &Connection,
    event_id: i64,
    error: &str,
    failure: EmbeddingFailure,
    identity: &str,
    now: Timestamp,
) -> Result<()> {
    match failure {
        EmbeddingFailure::Retry { at, .. } => conn.execute(
            "UPDATE prompts SET attempts = attempts + 1, next_attempt_at = ?2, last_error = ?3
              WHERE event_id = ?1",
            params![event_id, at.to_rfc3339(), error],
        ),
        EmbeddingFailure::Fail => conn.execute(
            "UPDATE prompts SET attempts = attempts + 1, failed_at = ?2, last_error = ?3,
                                embedded_by = ?4, embedding = NULL
              WHERE event_id = ?1",
            params![event_id, now.to_rfc3339(), error, identity],
        ),
        EmbeddingFailure::Hold { .. } => Ok(0),
    }
    .map_err(classify)?;
    Ok(())
}

/// The prompts kept, those the drain still has to embed and those the embedder refused.
///
/// `status` reads it with no provider, so it counts under the identity the store records: a
/// server starts only with that one, so a vector another model made counts as waiting. A store
/// that records none (no memory embedded yet) counts a prompt as waiting while it has no vector.
///
/// # Errors
///
/// `MemoryError::Storage` on a query failure.
pub fn status(conn: &Connection) -> Result<PromptQueueStatus> {
    let recorded = super::embedding_meta::load(conn)?.map(|identity| identity.digest());
    let (waiting, failed) = if recorded.is_some() {
        (
            DUE.to_owned(),
            "embedded_by IS ?1 AND failed_at IS NOT NULL",
        )
    } else {
        (
            "?1 IS NULL AND embedding IS NULL AND failed_at IS NULL".to_owned(),
            "failed_at IS NOT NULL",
        )
    };
    conn.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM({waiting}), 0), COALESCE(SUM({failed}), 0) FROM prompts"
        ),
        [recorded],
        |r| {
            let count = |n: usize| r.get::<_, i64>(n).map(i64::unsigned_abs);
            Ok(PromptQueueStatus {
                kept: count(0)?,
                waiting: count(1)?,
                failed: count(2)?,
            })
        },
    )
    .map_err(|e| StorageError::backend(e).into())
}

/// How deep each channel of a search reads before the two are fused, when the caller asks for
/// no more: a search that asks for more texts than this reads that many (#1411).
const DEPTH: usize = 50;

/// What a session may be shown of the Homes `?1` (a JSON array), asked from machine `?2`: not a
/// prompt whose text a tombstone blocks, and not one of a session that has an open segment on
/// that machine, which is how the calling session's own prompts are left out.
const VISIBLE: &str = "p.scope_id IN (SELECT value FROM json_each(?1))
     AND NOT EXISTS (SELECT 1 FROM fact_tombstones t WHERE t.content_hash = p.content_hash)
     AND NOT EXISTS (SELECT 1 FROM lifecycle_segments s
                      WHERE s.machine = ?2 AND s.session_id = p.session_id AND s.ended_by IS NULL)";

fn hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<PromptHit> {
    let at: String = row.get(4)?;
    Ok(PromptHit {
        event_id: row.get(0)?,
        scope_id: row.get(1)?,
        machine: row.get(2)?,
        session_id: row.get(3)?,
        at: parse_timestamp(&at)?,
        content: row.get(5)?,
        text: None,
        vector: None,
        score: 0.0,
    })
}

/// The prompt `event_id`, when a search of `homes` from `machine` could return it: in one of the
/// Homes, its text not blocked, its session not open on that machine.
///
/// # Errors
///
/// `MemoryError::Storage` on a query failure.
pub fn get(
    conn: &Connection,
    event_id: i64,
    homes: &[i64],
    machine: &str,
) -> Result<Option<PromptHit>> {
    let homes = serde_json::to_string(homes).map_err(StorageError::backend)?;
    conn.query_row(
        &format!(
            "SELECT p.event_id, p.scope_id, p.machine, p.session_id, p.at, p.content
               FROM prompts p WHERE p.event_id = ?3 AND {VISIBLE}"
        ),
        params![homes, machine, event_id],
        hit,
    )
    .optional()
    .map_err(|e| StorageError::backend(e).into())
}

/// The newest prompt of each text in `texts` (content hashes) that may still be shown.
///
/// The read after the ranking: it applies [`VISIBLE`] again, so a forget that commits in
/// between hides its prompt, and it takes the newest copy whether or not that copy has a vector.
fn shown(
    conn: &Connection,
    homes: &str,
    machine: &str,
    texts: &[&str],
) -> Result<Vec<(String, PromptHit)>> {
    let wanted = serde_json::to_string(texts).map_err(StorageError::backend)?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT p.event_id, p.scope_id, p.machine, p.session_id, p.at, p.content, p.content_hash
               FROM prompts p
              WHERE p.content_hash IN (SELECT value FROM json_each(?3)) AND {VISIBLE}
              ORDER BY p.at DESC, p.event_id DESC"
        ))
        .map_err(classify)?;
    let mut rows = stmt
        .query(params![homes, machine, wanted])
        .map_err(classify)?;
    let mut newest: Vec<(String, PromptHit)> = Vec::new();
    while let Some(row) = rows.next().map_err(classify)? {
        let text: String = row.get(6).map_err(classify)?;
        if newest.iter().all(|(seen, _)| *seen != text) {
            newest.push((text, hit(row).map_err(classify)?));
        }
    }
    Ok(newest)
}

/// The full-text channel: the `depth` best texts for `terms`, by content hash, each with its
/// BM25 score. The copies of a text score alike and count once.
fn by_words(
    conn: &Connection,
    homes: &str,
    machine: &str,
    terms: &str,
    depth: usize,
) -> Result<Vec<(String, f64)>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT p.content_hash, bm25(prompts_fts) AS score
               FROM prompts_fts JOIN prompts p ON p.event_id = prompts_fts.rowid
              WHERE prompts_fts MATCH ?3 AND {VISIBLE}
              ORDER BY score, p.event_id"
        ))
        .map_err(classify)?;
    let mut rows = stmt
        .query(params![homes, machine, terms])
        .map_err(classify)?;
    let mut seen = std::collections::HashSet::new();
    let mut found: Vec<(String, f64)> = Vec::new();
    while found.len() < depth {
        let Some(row) = rows.next().map_err(classify)? else {
            break;
        };
        let text: String = row.get(0).map_err(classify)?;
        if seen.insert(text.clone()) {
            found.push((text, row.get(1).map_err(classify)?));
        }
    }
    Ok(found)
}

/// The vector channel: the `depth` texts nearest to `query` among those `identity` embedded,
/// by content hash, each with its cosine. The copies of a text hold one vector: one is compared.
fn by_vectors(
    conn: &Connection,
    homes: &str,
    machine: &str,
    query: &[f32],
    identity: &str,
    depth: usize,
) -> Result<Vec<(String, f32)>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT p.content_hash, p.embedding, p.event_id FROM prompts p
              WHERE p.embedded_by = ?3 AND p.embedding IS NOT NULL AND {VISIBLE}
              ORDER BY p.event_id"
        ))
        .map_err(classify)?;
    let mut rows = stmt
        .query(params![homes, machine, identity])
        .map_err(classify)?;
    let mut texts = std::collections::HashSet::new();
    let mut found: Vec<(String, f32, i64)> = Vec::new();
    while let Some(row) = rows.next().map_err(classify)? {
        let text: String = row.get(0).map_err(classify)?;
        if texts.contains(&text) {
            continue;
        }
        let blob: Vec<u8> = row.get(1).map_err(classify)?;
        // A vector of another width is not this identity's: it is not compared.
        if blob.len() == query.len() * 4 {
            let stored = deserialize_embedding(&blob, query.len())?;
            let cosine = me_types::math::cosine_similarity(query, &stored);
            texts.insert(text.clone());
            found.push((text, cosine, row.get(2).map_err(classify)?));
        }
    }
    found.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.cmp(&b.2)));
    found.truncate(depth);
    Ok(found
        .into_iter()
        .map(|(text, cosine, _)| (text, cosine))
        .collect())
}

/// The prompts of `search.homes` nearest to the query, at most `limit`, best first.
///
/// Two channels, each as deep as the larger of [`DEPTH`] and `limit`: the full-text index, and the vectors that the
/// query's own embedding identity made, compared by cosine. Both rank texts, not rows, so the
/// copies of a text take no other text's place. They are fused by reciprocal rank as the
/// memories' are. A text comes once, as its newest copy. The texts are fetched after the
/// ranking by a read that applies [`VISIBLE`] again, so a forget that commits in between hides
/// its prompt.
///
/// # Errors
///
/// `MemoryError::Storage` on a query failure or a vector that is no whole number of `f32`.
pub fn search(conn: &Connection, search: &PromptSearch, limit: usize) -> Result<Vec<PromptHit>> {
    let homes = serde_json::to_string(&search.homes).map_err(StorageError::backend)?;
    let depth = DEPTH.max(limit);
    let text = match &search.terms {
        None => Vec::new(),
        Some(terms) => by_words(conn, &homes, &search.machine, terms, depth)?,
    };
    let vector = match &search.vector {
        None => Vec::new(),
        Some((query, identity)) => {
            by_vectors(conn, &homes, &search.machine, query, identity, depth)?
        }
    };
    let mut ranked: Vec<&str> = text
        .iter()
        .map(|(hash, _)| hash.as_str())
        .chain(vector.iter().map(|(hash, _)| hash.as_str()))
        .collect();
    ranked.sort_unstable();
    ranked.dedup();
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    let mut fused: std::collections::HashMap<String, PromptHit> =
        shown(conn, &homes, &search.machine, &ranked)?
            .into_iter()
            .collect();

    // Reciprocal rank fusion, as `me_query::rrf_merge` does for the memories.
    let reciprocal = |rank: usize| {
        1.0 / f64::from(RRF_K.saturating_add(u32::try_from(rank).unwrap_or(u32::MAX)))
    };
    for (place, (hash, score)) in text.iter().enumerate() {
        if let Some(hit) = fused.get_mut(hash) {
            hit.text = Some((place + 1, *score));
            hit.score += reciprocal(place + 1);
        }
    }
    for (place, (hash, cosine)) in vector.iter().enumerate() {
        if let Some(hit) = fused.get_mut(hash) {
            hit.vector = Some((place + 1, *cosine));
            hit.score += reciprocal(place + 1);
        }
    }
    let mut hits: Vec<PromptHit> = fused.into_values().collect();
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.event_id.cmp(&b.event_id))
    });
    hits.truncate(limit);
    Ok(hits)
}

/// The stored events after row `after` that may be a main agent's prompt and have no row among
/// the kept prompts, in row order, at most `limit` (#1352).
///
/// A main agent's prompt event comes with its text, or with none when its payload holds none.
/// An interaction event whose payload is no JSON comes too, marked: it cannot be told from a
/// prompt.
///
/// # Errors
///
/// `MemoryError::Storage` on a query failure.
pub fn stored(conn: &Connection, after: i64, limit: usize) -> Result<Vec<StoredPrompt>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT e.id, e.scope_id, e.session_id, e.timestamp, e.source, json_valid(e.payload),
                    CASE WHEN json_valid(e.payload) AND json_type(e.payload, '$.machine') = 'text'
                         THEN json_extract(e.payload, '$.machine') END,
                    CASE WHEN json_valid(e.payload) AND json_type(e.payload, '$.prompt') = 'text'
                         THEN json_extract(e.payload, '$.prompt') END
               FROM events e
              WHERE e.id > ?1 AND e.event_type = 'Interaction'
                AND CASE WHEN json_valid(e.payload)
                         THEN json_extract(e.payload, '$.kind') = 'prompt'
                              AND json_extract(e.payload, '$.actor') = 'main'
                         ELSE 1 END
                AND NOT EXISTS (SELECT 1 FROM prompts p WHERE p.event_id = e.id)
              ORDER BY e.id LIMIT ?2",
        )
        .map_err(classify)?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let found = stmt
        .query_map(params![after, limit], |r| {
            let at: String = r.get(3)?;
            Ok(StoredPrompt {
                event_id: r.get(0)?,
                scope_id: r.get(1)?,
                session_id: r.get(2)?,
                at: parse_timestamp(&at)?,
                source: r.get(4)?,
                malformed: !r.get::<_, bool>(5)?,
                machine: r.get(6)?,
                text: r.get(7)?,
            })
        })
        .map_err(classify)?;
    Ok(found.collect::<rusqlite::Result<_>>().map_err(classify)?)
}

/// Keep `prompts`, due for their vectors at `now`, in one transaction (#1352).
///
/// A prompt whose text a tombstone blocks is left out and counted, so a forgotten or erased
/// prompt stays so. The tombstone holds the hash of the text as it was kept then, so the text
/// before today's redaction is looked up too. An event that already has its row adds nothing.
/// A `dry_run` decides the same, for prompts of distinct events, and writes nothing.
///
/// # Errors
///
/// `MemoryError::Storage` on a write failure.
pub fn add(
    conn: &Connection,
    prompts: &[NewPrompt],
    now: Timestamp,
    dry_run: bool,
) -> Result<AddedPrompts> {
    let tx = conn.unchecked_transaction().map_err(classify)?;
    let mut outcome = AddedPrompts::default();
    for prompt in prompts {
        let earlier = prompt.earlier_text.as_deref().unwrap_or(&prompt.text);
        let blocked: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM fact_tombstones WHERE content_hash IN (?1, ?2))",
                [content_hash(&prompt.text), content_hash(earlier)],
                |r| r.get(0),
            )
            .map_err(classify)?;
        if blocked {
            outcome.blocked += 1;
            continue;
        }
        let added = if dry_run {
            !tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM prompts WHERE event_id = ?1)",
                [prompt.event_id],
                |r| r.get::<_, bool>(0),
            )
            .map_err(classify)?
        } else {
            insert(
                &tx,
                prompt.event_id,
                prompt.scope_id,
                &prompt.machine,
                &prompt.session_id,
                prompt.at,
                &prompt.text,
                now,
            )?
        };
        if added {
            outcome.added += 1;
            outcome.bytes += prompt.text.len();
        }
    }
    tx.commit().map_err(classify)?;
    Ok(outcome)
}

/// The blocks that name no memory: how many there are, and how many of them match neither a
/// kept prompt nor one of `texts` (#1352).
///
/// A forget or an erasure of a prompt leaves such a block, and so does a forgotten memory once
/// it is erased; the store cannot tell them apart. One that matches nothing may be a prompt's
/// block whose text today's rules no longer give.
///
/// # Errors
///
/// `MemoryError::Storage` on a query failure.
pub fn unmatched_blocks(conn: &Connection, texts: &[String]) -> Result<(usize, usize)> {
    let mut known: std::collections::HashSet<String> =
        texts.iter().map(|text| content_hash(text)).collect();
    let mut stmt = conn
        .prepare("SELECT content_hash FROM prompts")
        .map_err(classify)?;
    for hash in stmt.query_map([], |r| r.get(0)).map_err(classify)? {
        known.insert(hash.map_err(classify)?);
    }
    let mut stmt = conn
        .prepare("SELECT content_hash FROM fact_tombstones WHERE fact_id IS NULL")
        .map_err(classify)?;
    let (mut blocks, mut unmatched) = (0, 0);
    for hash in stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(classify)?
    {
        blocks += 1;
        unmatched += usize::from(!known.contains(&hash.map_err(classify)?));
    }
    Ok((blocks, unmatched))
}

/// Take prompt `event_id` out of recall for good; `false` when no such prompt is kept.
///
/// Its row goes, with its index entry and its vector, and a tombstone that names nothing
/// blocks its text, so no `unforget` lifts it. A tombstone that named the prompt loses the
/// name with the row. The event keeps the text.
///
/// # Errors
///
/// `MemoryError::Storage` on a write failure.
pub(crate) fn erase(conn: &Connection, event_id: i64, now: Timestamp) -> Result<bool> {
    let hash: Option<String> = conn
        .query_row(
            "SELECT content_hash FROM prompts WHERE event_id = ?1",
            [event_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(classify)?;
    let Some(hash) = hash else {
        return Ok(false);
    };
    conn.execute(
        "INSERT INTO fact_tombstones (content_hash, forgotten_at) VALUES (?1, ?2)",
        params![hash, now.to_rfc3339()],
    )
    .map_err(classify)?;
    conn.execute("DELETE FROM prompts WHERE event_id = ?1", [event_id])
        .map_err(classify)?;
    optimize(conn)?;
    Ok(true)
}

/// Drop the deleted prompts' tokens from the older full-text segments.
///
/// # Errors
///
/// `MemoryError::Storage` on a write failure.
pub(crate) fn optimize(conn: &Connection) -> Result<()> {
    conn.execute(
        "INSERT INTO prompts_fts(prompts_fts) VALUES ('optimize')",
        [],
    )
    .map_err(classify)?;
    Ok(())
}

/// Every prompt, in event order, one at a time (the JSON export streams them).
///
/// A vector is read at its own width: after a change of model to another dimension, the
/// prompts keep the vectors of the model before until the drain makes them again.
///
/// # Errors
///
/// `MemoryError::Storage` on a query failure or a vector whose bytes are no whole number of
/// `f32`; the error of `f`, which stops the read.
pub fn for_each(conn: &Connection, f: &mut dyn FnMut(PromptSnapshot) -> Result<()>) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "SELECT event_id, scope_id, machine, session_id, at, content, content_hash, embedding,
                    embedded_by, attempts, next_attempt_at, last_error, failed_at
               FROM prompts ORDER BY event_id",
        )
        .map_err(classify)?;
    let mut rows = stmt.query([]).map_err(classify)?;
    while let Some(r) = rows.next().map_err(classify)? {
        let at: String = r.get(4).map_err(classify)?;
        let next_attempt_at: String = r.get(10).map_err(classify)?;
        let failed_at: Option<String> = r.get(12).map_err(classify)?;
        let blob: Option<Vec<u8>> = r.get(7).map_err(classify)?;
        let blob = blob.unwrap_or_default();
        f(PromptSnapshot {
            event_id: r.get(0).map_err(classify)?,
            scope_id: r.get(1).map_err(classify)?,
            machine: r.get(2).map_err(classify)?,
            session_id: r.get(3).map_err(classify)?,
            at: parse_timestamp(&at).map_err(classify)?,
            content: r.get(5).map_err(classify)?,
            content_hash: r.get(6).map_err(classify)?,
            embedding: if blob.len().is_multiple_of(4) {
                deserialize_embedding(&blob, blob.len() / 4)?
            } else {
                return Err(StorageError::backend(format!(
                    "prompt {}: a vector of {} bytes is no whole number of f32",
                    r.get::<_, i64>(0).map_err(classify)?,
                    blob.len()
                ))
                .into());
            },
            embedded_by: r.get(8).map_err(classify)?,
            attempts: u32::try_from(r.get::<_, i64>(9).map_err(classify)?).unwrap_or(u32::MAX),
            next_attempt_at: parse_timestamp(&next_attempt_at).map_err(classify)?,
            last_error: r.get(11).map_err(classify)?,
            failed_at: parse_optional_timestamp(failed_at.as_deref()).map_err(classify)?,
        })?;
    }
    Ok(())
}

/// Write `prompts` back as exported (the JSON restore), after the events and scopes they name
/// and before the tombstones that name them.
///
/// # Errors
///
/// `MemoryError::Storage` on a write failure.
pub fn restore(conn: &Connection, prompts: &[PromptSnapshot]) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "INSERT INTO prompts (event_id, scope_id, machine, session_id, at, content,
                                  content_hash, embedding, embedded_by, attempts,
                                  next_attempt_at, last_error, failed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )
        .map_err(StorageError::backend)?;
    for prompt in prompts {
        let vector = (!prompt.embedding.is_empty()).then(|| serialize_embedding(&prompt.embedding));
        stmt.execute(params![
            prompt.event_id,
            prompt.scope_id,
            prompt.machine,
            prompt.session_id,
            prompt.at.to_rfc3339(),
            prompt.content,
            prompt.content_hash,
            vector,
            prompt.embedded_by,
            prompt.attempts,
            prompt.next_attempt_at.to_rfc3339(),
            prompt.last_error,
            prompt.failed_at.map(|at| at.to_rfc3339()),
        ])
        .map_err(classify)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use me_types::types::EraseTarget;
    use rusqlite::Connection;

    use super::*;
    use crate::store::{UpcasterRegistry, erase, tombstones};

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_ymd_hms(2026, 1, 1, 0, 0, 0).unwrap()
            + me_types::types::Duration::seconds(secs)
    }

    /// A store with one prompt per `texts` entry, events 1.., all of machine `laptop`.
    fn store(texts: &[&str]) -> Connection {
        let conn = crate::test_util::setup_memory_db();
        for (n, text) in (1_i64..).zip(texts) {
            conn.execute(
                "INSERT INTO events (id, timestamp, event_type, payload, source, session_id, scope_id)
                 VALUES (?1, '2026-01-01T00:00:00Z', 'Interaction', '{\"machine\":\"laptop\"}',
                         'lifecycle', 's', 1)",
                [n],
            )
            .unwrap();
            assert!(insert(&conn, n, 1, "laptop", "s", at(n), text, at(n)).unwrap());
        }
        conn
    }

    fn list_all(conn: &Connection) -> Vec<PromptSnapshot> {
        let mut all = Vec::new();
        for_each(conn, &mut |prompt| {
            all.push(prompt);
            Ok(())
        })
        .unwrap();
        all
    }

    fn due(conn: &Connection, identity: &str) -> Option<i64> {
        match next(conn, at(1_000), identity).unwrap() {
            NextPrompt::Due(item) => Some(item.event_id),
            NextPrompt::NotBefore(_) | NextPrompt::Idle => None,
        }
    }

    fn matching(conn: &Connection, word: &str) -> Vec<i64> {
        conn.prepare("SELECT rowid FROM prompts_fts WHERE prompts_fts MATCH ?1 ORDER BY rowid")
            .unwrap()
            .query_map([word], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn check_index(conn: &Connection) {
        conn.execute(
            "INSERT INTO prompts_fts(prompts_fts, rank) VALUES ('integrity-check', 1)",
            [],
        )
        .expect("prompts_fts matches prompts");
    }

    #[test]
    fn an_event_has_one_prompt_found_by_its_words() {
        let conn = store(&["why does the heron wade"]);
        assert!(!insert(&conn, 1, 1, "laptop", "s", at(1), "another text", at(1)).unwrap());
        assert_eq!(matching(&conn, "heron"), [1]);
        assert_eq!(matching(&conn, "another"), Vec::<i64>::new());
        assert_eq!(
            status(&conn).unwrap(),
            PromptQueueStatus {
                kept: 1,
                waiting: 1,
                failed: 0
            }
        );
    }

    /// Decision 11: a vector or a refusal counts only for the identity that made it, on a store
    /// that records no identity at all.
    #[test]
    fn a_prompt_is_taken_once_per_identity() {
        let conn = store(&["why does the heron wade", "where does the kestrel nest"]);
        // A refusal before any vector exists is taken once, not in a loop.
        assert_eq!(due(&conn, "a"), Some(1));
        record_failure(&conn, 1, "too long", EmbeddingFailure::Fail, "a", at(10)).unwrap();
        assert_eq!(due(&conn, "a"), Some(2));
        assert!(complete(&conn, 2, &[1.0, 0.0, 0.0, 0.0], "a", 4).unwrap());
        assert_eq!(next(&conn, at(1_000), "a").unwrap(), NextPrompt::Idle);
        assert_eq!(
            status(&conn).unwrap(),
            PromptQueueStatus {
                kept: 2,
                waiting: 0,
                failed: 1
            }
        );

        // Another identity takes both again: the refusal and the vector were not its own.
        assert_eq!(due(&conn, "b"), Some(1));
        assert!(complete(&conn, 1, &[0.0, 1.0, 0.0, 0.0], "b", 4).unwrap());
        assert_eq!(due(&conn, "b"), Some(2));
        record_failure(&conn, 2, "too long", EmbeddingFailure::Fail, "b", at(20)).unwrap();
        assert_eq!(next(&conn, at(1_000), "b").unwrap(), NextPrompt::Idle);
        // The refused prompt keeps no vector of the model before.
        let vectors: Vec<(i64, Option<String>)> = conn
            .prepare("SELECT event_id, embedded_by FROM prompts WHERE embedding IS NOT NULL")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(vectors, [(1, Some("b".to_owned()))]);
        // And the first identity, back, has both to do again.
        assert_eq!(due(&conn, "a"), Some(1));
    }

    /// Once the store records an identity, `status` counts as waiting what that identity has
    /// not embedded; a prompt's vector sets none.
    #[test]
    fn status_counts_under_the_identity_the_store_records() {
        use me_types::types::EmbeddingFingerprint;
        let conn = store(&["why does the heron wade", "where does the kestrel nest"]);
        let (old, new) = (
            EmbeddingFingerprint::new("old", "provider", 4),
            EmbeddingFingerprint::new("new", "provider", 4),
        );
        complete(&conn, 1, &[1.0, 0.0, 0.0, 0.0], &old.digest(), 4).unwrap();
        assert_eq!(crate::store::embedding_meta::load(&conn).unwrap(), None);
        assert_eq!(status(&conn).unwrap().waiting, 1);

        // The store now records the new model: the old model's vector is work to do again.
        let tx = conn.unchecked_transaction().unwrap();
        crate::store::embedding_meta::store(&tx, &new).unwrap();
        tx.commit().unwrap();
        assert_eq!(status(&conn).unwrap().waiting, 2);
        complete(&conn, 1, &[0.0, 1.0, 0.0, 0.0], &new.digest(), 4).unwrap();
        record_failure(
            &conn,
            2,
            "too long",
            EmbeddingFailure::Fail,
            &new.digest(),
            at(9),
        )
        .unwrap();
        assert_eq!(
            status(&conn).unwrap(),
            PromptQueueStatus {
                kept: 2,
                waiting: 0,
                failed: 1
            }
        );
    }

    #[test]
    fn a_vector_that_is_no_whole_number_of_floats_is_a_storage_error() {
        let conn = store(&["why does the heron wade"]);
        conn.execute(
            "UPDATE prompts SET embedding = x'0102030405', embedded_by = 'a'",
            [],
        )
        .unwrap();
        let error = for_each(&conn, &mut |_| Ok(())).unwrap_err();
        assert!(matches!(error, MemoryError::Storage(_)), "{error}");
    }

    /// Two models before left vectors, and the earliest prompt of the first one backs off: it
    /// does not hide the prompt of the second, which is due.
    #[test]
    fn a_prompt_that_backs_off_hides_no_due_prompt_of_another_stamp() {
        let conn = store(&[
            "why does the heron wade",
            "where does the kestrel nest",
            "when does the osprey fish",
        ]);
        complete(&conn, 1, &[1.0, 0.0, 0.0, 0.0], "a", 4).unwrap();
        complete(&conn, 2, &[1.0, 0.0, 0.0, 0.0], "b", 4).unwrap();
        complete(&conn, 3, &[1.0, 0.0, 0.0, 0.0], "c", 4).unwrap();
        let retry = |minute| EmbeddingFailure::Retry {
            at: at(minute),
            answered: true,
        };
        // Asked from above the three stamps, then from below them.
        for asker in ["z", "0"] {
            record_failure(&conn, 1, "busy", retry(5_000), asker, at(10)).unwrap();
            assert_eq!(due(&conn, asker), Some(2), "{asker}");
            record_failure(&conn, 2, "busy", retry(4_000), asker, at(10)).unwrap();
            assert_eq!(due(&conn, asker), Some(3), "{asker}");
            // None is due: the earliest time any of them is.
            record_failure(&conn, 3, "busy", retry(6_000), asker, at(10)).unwrap();
            assert_eq!(
                next(&conn, at(1_000), asker).unwrap(),
                NextPrompt::NotBefore(at(4_000)),
                "{asker}"
            );
            for id in 1..=3 {
                conn.execute(
                    "UPDATE prompts SET next_attempt_at = ?2 WHERE event_id = ?1",
                    params![id, at(id).to_rfc3339()],
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn a_retry_waits_for_its_time_and_a_hold_changes_nothing() {
        let conn = store(&["why does the heron wade"]);
        let hold = EmbeddingFailure::Hold { paused: true };
        record_failure(&conn, 1, "no key", hold, "a", at(10)).unwrap();
        assert_eq!(due(&conn, "a"), Some(1));

        let retry = EmbeddingFailure::Retry {
            at: at(2_000),
            answered: true,
        };
        record_failure(&conn, 1, "busy", retry, "a", at(10)).unwrap();
        assert_eq!(
            next(&conn, at(1_000), "a").unwrap(),
            NextPrompt::NotBefore(at(2_000))
        );
        let NextPrompt::Due(item) = next(&conn, at(2_000), "a").unwrap() else {
            panic!("due at its time");
        };
        assert_eq!(item.attempts, 1);
        let wrong = complete(&conn, 1, &[1.0], "a", 4).unwrap_err();
        assert!(matches!(wrong, MemoryError::EmbeddingDimension { .. }));
    }

    /// Decision 9: an erased prompt leaves no row, index entry or quoted error; its text stays
    /// blocked by a tombstone that names nothing, and the one that named it loses the name.
    #[test]
    fn an_erased_prompt_is_gone_and_its_text_stays_blocked() {
        let conn = store(&["why does the heron wade", "where does the kestrel nest"]);
        let registry = UpcasterRegistry::new();
        record_failure(
            &conn,
            1,
            "the heron text was refused",
            EmbeddingFailure::Fail,
            "a",
            at(5),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fact_tombstones (content_hash, forgotten_at, prompt_event_id)
             VALUES (?1, '2026-01-02T00:00:00Z', 1)",
            [content_hash("why does the heron wade")],
        )
        .unwrap();

        let report = erase::erase(&conn, &registry, &EraseTarget::Prompt(1), 4, at(30)).unwrap();
        assert_eq!(report.deleted, [("prompts".to_owned(), 1)].into());

        assert_eq!(matching(&conn, "heron"), Vec::<i64>::new());
        assert_eq!(matching(&conn, "kestrel"), [2]);
        check_index(&conn);
        let (rows, quoted): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(last_error LIKE '%heron%'), 0) FROM prompts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rows, quoted), (1, 0));
        assert!(tombstones::blocks(&conn, "why does the heron wade").unwrap());
        let (stones, named): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(prompt_event_id) FROM fact_tombstones",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((stones, named), (2, 0));
        // The event keeps the text: only `erase --machine` removes it from the log.
        let events: i64 = conn
            .query_row("SELECT COUNT(*) FROM events WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(events, 1);

        // A second erase finds nothing and records nothing.
        let again = erase::erase(&conn, &registry, &EraseTarget::Prompt(1), 4, at(40)).unwrap();
        assert_eq!(again.deleted, [("prompts".to_owned(), 0)].into());
    }

    #[test]
    fn erasing_a_machine_takes_its_prompts_with_their_events() {
        let conn = store(&["why does the heron wade", "where does the kestrel nest"]);
        let registry = UpcasterRegistry::new();
        let target = EraseTarget::Machine("laptop".to_owned());
        let report = erase::erase(&conn, &registry, &target, 4, at(30)).unwrap();
        assert_eq!(report.deleted["prompts"], 2);
        assert_eq!(report.deleted["events"], 2);
        assert_eq!(status(&conn).unwrap().kept, 0);
        assert_eq!(matching(&conn, "heron"), Vec::<i64>::new());
        check_index(&conn);
    }

    /// The vectors come back at their own width: after a change of model to another dimension
    /// the prompts keep the old ones until the drain makes them again, and an export must not
    /// fail meanwhile.
    #[test]
    fn an_export_restored_holds_the_same_prompts() {
        let conn = store(&[
            "why does the heron wade",
            "where does the kestrel nest",
            "when does the osprey fish",
        ]);
        complete(&conn, 1, &[1.0, 0.0, 0.0, 0.0], "a", 4).unwrap();
        record_failure(&conn, 2, "too long", EmbeddingFailure::Fail, "a", at(10)).unwrap();
        complete(&conn, 3, &[1.0, 0.0], "narrow", 2).unwrap();
        let exported = list_all(&conn);
        assert_eq!(exported[0].embedding, [1.0, 0.0, 0.0, 0.0]);
        assert!(exported[1].embedding.is_empty() && exported[1].failed_at == Some(at(10)));
        assert_eq!(exported[2].embedding, [1.0, 0.0]);

        conn.execute("DELETE FROM prompts", []).unwrap();
        restore(&conn, &exported).unwrap();
        assert_eq!(list_all(&conn), exported);
        assert_eq!(matching(&conn, "kestrel"), [2]);
        check_index(&conn);
    }

    /// The backlog is read through its index, and another identity's work only when the
    /// backlog holds nothing due.
    #[test]
    fn the_backlog_is_read_through_its_index() {
        let conn = store(&["why does the heron wade", "where does the kestrel nest"]);
        let plan: Vec<String> = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT event_id FROM prompts WHERE {WAITING}
                 ORDER BY next_attempt_at, event_id LIMIT 1"
            ))
            .unwrap()
            .query_map([], |r| r.get(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|step| step.contains("idx_prompts_waiting")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        // What another identity stamped is found by a seek in its own index, in the index's
        // order: with every stamp the asker's, a step of the drain reads no row.
        let seeks: [(&str, &[&str]); 3] = [
            (STALE_BELOW, &["", "new"]),
            (STALE_ABOVE, &["new"]),
            (STALE_NONE, &[]),
        ];
        for (range, bounds) in seeks {
            let plan: Vec<String> = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN SELECT event_id FROM prompts WHERE {range}
                     ORDER BY embedded_by, next_attempt_at, event_id LIMIT 1"
                ))
                .unwrap()
                .query_map(rusqlite::params_from_iter(bounds), |r| r.get(3))
                .unwrap()
                .map(std::result::Result::unwrap)
                .collect();
            assert!(
                plan.iter()
                    .all(|step| step.starts_with("SEARCH prompts USING INDEX idx_prompts_stamped")),
                "{range}: {plan:?}"
            );
        }

        // A prompt of the backlog that backs off does not hide what another identity left due.
        complete(&conn, 1, &[1.0, 0.0, 0.0, 0.0], "old", 4).unwrap();
        let retry = EmbeddingFailure::Retry {
            at: at(5_000),
            answered: true,
        };
        record_failure(&conn, 2, "busy", retry, "new", at(10)).unwrap();
        assert_eq!(due(&conn, "new"), Some(1));
        assert_eq!(
            next(&conn, at(1_000), "old").unwrap(),
            NextPrompt::NotBefore(at(5_000))
        );
    }

    /// A prompt of `session` in scope `scope`, sent at `at(secs)`.
    fn prompt(conn: &Connection, id: i64, scope: i64, session: &str, secs: i64, text: &str) {
        conn.execute(
            "INSERT OR IGNORE INTO scopes (id, parent_id, label, depth) VALUES (?1, 1, ?2, 1)",
            params![scope, format!("project:{scope}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (id, timestamp, event_type, payload, source, session_id, scope_id)
             VALUES (?1, '2026-01-01T00:00:00Z', 'Interaction', '{}', 'lifecycle', ?2, ?3)",
            params![id, session, scope],
        )
        .unwrap();
        assert!(insert(conn, id, scope, "laptop", session, at(secs), text, at(secs)).unwrap());
    }

    /// A segment of `session` on `machine`, open unless `ended`.
    fn segment(conn: &Connection, machine: &str, session: &str, ended: bool) {
        conn.execute(
            "INSERT INTO lifecycle_segments
                 (machine, session_id, number, start_key, last_key, received_at, ended_by, ended_at)
             VALUES (?1, ?2, 1, 'k', 'k', '2026-01-01T00:00:00Z', ?3, ?4)",
            params![
                machine,
                session,
                ended.then_some("idle"),
                ended.then_some("2026-01-01T01:00:00Z")
            ],
        )
        .unwrap();
    }

    fn asked(homes: &[i64], terms: Option<&str>, vector: Option<(&[f32], &str)>) -> PromptSearch {
        PromptSearch {
            homes: homes.to_vec(),
            terms: terms.map(str::to_owned),
            vector: vector.map(|(v, identity)| (v.to_vec(), identity.to_owned())),
            machine: "laptop".to_owned(),
        }
    }

    fn found(conn: &Connection, search: &PromptSearch) -> Vec<i64> {
        super::search(conn, search, 5)
            .unwrap()
            .iter()
            .map(|hit| hit.event_id)
            .collect()
    }

    /// #1351: a prompt is found by its words and by the vectors of the query's own identity,
    /// in the Homes read only, and the two channels are fused.
    #[test]
    fn prompts_are_found_by_words_and_by_vectors_of_the_querys_identity() {
        let conn = crate::test_util::setup_memory_db();
        prompt(
            &conn,
            1,
            2,
            "s1",
            1,
            "why does the heron wade in the shallows",
        );
        prompt(
            &conn,
            2,
            2,
            "s2",
            2,
            "where does the kestrel build its nest",
        );
        prompt(&conn, 3, 3, "s3", 3, "the heron of another project");
        complete(&conn, 1, &[1.0, 0.0, 0.0, 0.0], "model", 4).unwrap();
        complete(&conn, 2, &[0.0, 1.0, 0.0, 0.0], "model", 4).unwrap();

        // Words alone: the Home read, never another.
        assert_eq!(found(&conn, &asked(&[2], Some("heron"), None)), [1]);
        assert_eq!(found(&conn, &asked(&[2, 3], Some("heron"), None)), [3, 1]);
        assert_eq!(
            found(&conn, &asked(&[2], Some("osprey"), None)),
            Vec::<i64>::new()
        );
        // The vector alone: nearest first, and only what the same identity embedded.
        let near_two = [0.1, 0.9, 0.0, 0.0];
        assert_eq!(
            found(&conn, &asked(&[2], None, Some((&near_two, "model")))),
            [2, 1]
        );
        assert_eq!(
            found(&conn, &asked(&[2], None, Some((&near_two, "another")))),
            Vec::<i64>::new()
        );
        // Both: a prompt found by both channels ranks before one found by one.
        let hits = super::search(
            &conn,
            &asked(&[2], Some("heron"), Some((&near_two, "model"))),
            5,
        )
        .unwrap();
        assert_eq!(hits.iter().map(|h| h.event_id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(hits[0].text.map(|(rank, _)| rank), Some(1));
        assert_eq!(hits[0].vector.map(|(rank, _)| rank), Some(2));
        assert_eq!(
            (hits[1].text, hits[1].vector.map(|(rank, _)| rank)),
            (None, Some(1))
        );
        assert!(hits[0].score > hits[1].score);
        assert_eq!(hits[0].machine, "laptop");
        assert_eq!((hits[0].session_id.as_str(), hits[0].at), ("s1", at(1)));
    }

    /// #1351, decisions 4 and 9: not the prompts of a session open on the calling machine, and
    /// not a text that a tombstone blocks; both by search and by ID.
    #[test]
    fn a_blocked_text_and_an_open_session_are_not_shown() {
        let conn = crate::test_util::setup_memory_db();
        prompt(&conn, 1, 2, "open", 1, "why does the heron wade");
        prompt(&conn, 2, 2, "ended", 2, "the heron fishes at dawn");
        prompt(&conn, 3, 2, "elsewhere", 3, "a heron on the desktop");
        segment(&conn, "laptop", "open", false);
        segment(&conn, "laptop", "ended", true);
        segment(&conn, "desktop", "elsewhere", false);
        let heron = asked(&[2], Some("heron"), None);
        assert_eq!(found(&conn, &heron), [2, 3]);
        assert_eq!(get(&conn, 1, &[2], "laptop").unwrap(), None);
        assert_eq!(get(&conn, 2, &[2], "laptop").unwrap().unwrap().event_id, 2);
        assert_eq!(get(&conn, 2, &[3], "laptop").unwrap(), None);
        // The same session, asked from the machine it is not open on.
        assert_eq!(get(&conn, 1, &[2], "desktop").unwrap().unwrap().event_id, 1);

        conn.execute(
            "INSERT INTO fact_tombstones (content_hash, forgotten_at) VALUES (?1, '2026-01-02T00:00:00Z')",
            [content_hash("the heron fishes at dawn")],
        )
        .unwrap();
        assert_eq!(found(&conn, &heron), [3]);
        assert_eq!(get(&conn, 2, &[2], "laptop").unwrap(), None);
        conn.execute("DELETE FROM fact_tombstones", []).unwrap();
        assert_eq!(found(&conn, &heron), [2, 3]);
    }

    /// A forget that commits after the ranking and before the texts are read hides its prompt.
    #[test]
    fn a_forget_between_the_ranking_and_the_read_hides_the_prompt() {
        let conn = crate::test_util::setup_memory_db();
        prompt(&conn, 1, 2, "s1", 1, "why does the heron wade");
        prompt(&conn, 2, 2, "s2", 2, "the heron fishes at dawn");
        let ranked = found(&conn, &asked(&[2], Some("heron"), None));
        assert_eq!(ranked.len(), 2);
        conn.execute(
            "INSERT INTO fact_tombstones (content_hash, forgotten_at) VALUES (?1, '2026-01-02T00:00:00Z')",
            [content_hash("the heron fishes at dawn")],
        )
        .unwrap();
        let texts = [
            content_hash("why does the heron wade"),
            content_hash("the heron fishes at dawn"),
        ];
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let read: Vec<i64> = shown(&conn, "[2]", "laptop", &texts)
            .unwrap()
            .iter()
            .map(|(_, hit)| hit.event_id)
            .collect();
        assert_eq!(read, [1]);
    }

    /// A text comes once, at its newest date, and at most `limit` prompts come.
    #[test]
    fn a_text_comes_once_at_its_newest_date() {
        let conn = crate::test_util::setup_memory_db();
        prompt(&conn, 1, 2, "s1", 10, "run the heron suite again");
        prompt(&conn, 2, 2, "s2", 30, "run the heron suite again");
        prompt(&conn, 3, 2, "s3", 20, "run the heron suite again");
        for id in 4..12 {
            prompt(&conn, id, 2, "s4", id, &format!("heron note number {id}"));
        }
        // Eleven prompts name the heron: five come.
        let hits = super::search(&conn, &asked(&[2], Some("heron"), None), 5).unwrap();
        assert_eq!(hits.len(), 5);
        // Three hold the same text: it comes once, at the date of its newest copy.
        let hits = super::search(&conn, &asked(&[2], Some("suite"), None), 5).unwrap();
        let once: Vec<(i64, Timestamp)> = hits.iter().map(|hit| (hit.event_id, hit.at)).collect();
        assert_eq!(once, [(2, at(30))]);
    }

    /// More copies of a text than a channel is deep hide neither its newest copy nor another
    /// text.
    #[test]
    fn the_copies_of_a_text_take_no_other_texts_place() {
        let conn = crate::test_util::setup_memory_db();
        prompt(
            &conn,
            1,
            2,
            "s0",
            1,
            "the heron suite failed twice on the laptop today",
        );
        for id in 2..=70 {
            prompt(&conn, id, 2, "s1", id, "run the heron suite again");
        }
        let hits = super::search(&conn, &asked(&[2], Some("heron"), None), 5).unwrap();
        let mut once: Vec<(i64, Timestamp)> =
            hits.iter().map(|hit| (hit.event_id, hit.at)).collect();
        once.sort_unstable();
        assert_eq!(once, [(1, at(1)), (70, at(70))]);

        // The same by vectors: the copies hold one vector, nearer to the query than the other text's.
        complete(&conn, 1, &[0.9, 0.1, 0.0, 0.0], "model", 4).unwrap();
        for id in 2..=70 {
            complete(&conn, id, &[1.0, 0.0, 0.0, 0.0], "model", 4).unwrap();
        }
        let query = [1.0, 0.0, 0.0, 0.0];
        assert_eq!(
            found(&conn, &asked(&[2], None, Some((&query, "model")))),
            [70, 1]
        );
    }

    /// #1411: a search that asks for more texts than a channel's usual depth reads that many.
    #[test]
    fn a_limit_past_the_channel_depth_is_read() {
        let conn = crate::test_util::setup_memory_db();
        for id in 1..=60 {
            let text = format!("the heron suite failed in run{id}");
            prompt(&conn, id, 2, "s0", id, &text);
        }
        let search = asked(&[2], Some("heron"), None);
        assert_eq!(super::search(&conn, &search, 60).unwrap().len(), 60);
        // A search that asks for five reads as before.
        assert_eq!(super::search(&conn, &search, 5).unwrap().len(), 5);
    }

    /// A text found through an older copy's vector comes at its newest copy, one that still waits
    /// for its vector included, and takes both channels' ranks.
    #[test]
    fn a_text_found_by_an_older_copys_vector_comes_at_its_newest_date() {
        let conn = crate::test_util::setup_memory_db();
        prompt(&conn, 1, 2, "s1", 10, "run the heron suite again");
        prompt(&conn, 2, 2, "s2", 20, "run the heron suite again");
        complete(&conn, 1, &[1.0, 0.0, 0.0, 0.0], "model", 4).unwrap();
        let query = [1.0, 0.0, 0.0, 0.0];
        let hits = super::search(&conn, &asked(&[2], None, Some((&query, "model"))), 5).unwrap();
        let once: Vec<(i64, Timestamp)> = hits.iter().map(|hit| (hit.event_id, hit.at)).collect();
        assert_eq!(once, [(2, at(20))]);
        let both = asked(&[2], Some("heron"), Some((&query, "model")));
        let hits = super::search(&conn, &both, 5).unwrap();
        let ranks: Vec<_> = hits
            .iter()
            .map(|hit| (hit.event_id, hit.text.map(|t| t.0), hit.vector.map(|v| v.0)))
            .collect();
        assert_eq!(ranks, [(2, Some(1), Some(1))]);
    }

    /// A stored event of scope 2 and session `s`, with `payload` as written.
    fn stored_event(conn: &Connection, id: i64, event_type: &str, payload: &str) {
        conn.execute(
            "INSERT OR IGNORE INTO scopes (id, parent_id, label, depth) VALUES (2, 1, 'project:2', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (id, timestamp, event_type, payload, source, session_id, scope_id)
             VALUES (?1, '2026-01-01T00:00:07Z', ?2, ?3, 'lifecycle', 's', 2)",
            params![id, event_type, payload],
        )
        .unwrap();
    }

    fn main_prompt(text: &str) -> String {
        serde_json::json!({ "kind": "prompt", "actor": "main", "machine": "laptop", "prompt": text })
            .to_string()
    }

    fn new_prompt(event_id: i64, text: &str) -> NewPrompt {
        NewPrompt {
            event_id,
            scope_id: 2,
            machine: "laptop".into(),
            session_id: "s".into(),
            at: at(7),
            text: text.into(),
            earlier_text: None,
        }
    }

    /// #1352: the walk returns the main agent's prompt events that have no row, in row order,
    /// and an interaction event whose payload is no JSON; nothing else.
    #[test]
    fn stored_prompt_events_are_those_without_a_row() {
        let conn = crate::test_util::setup_memory_db();
        prompt(&conn, 1, 2, "s", 1, "this one already has its row");
        stored_event(
            &conn,
            2,
            "Interaction",
            &main_prompt("why does the heron wade"),
        );
        let subagent = r#"{"kind":"prompt","actor":"subagent","machine":"laptop","prompt":"x"}"#;
        stored_event(&conn, 3, "Interaction", subagent);
        let stop = r#"{"kind":"stop","actor":"main","machine":"laptop","message":"done"}"#;
        stored_event(&conn, 4, "Interaction", stop);
        stored_event(
            &conn,
            5,
            "ToolCall",
            &main_prompt("a tool event is never a prompt"),
        );
        stored_event(
            &conn,
            6,
            "Interaction",
            r#"{"kind":"prompt","actor":"main"}"#,
        );
        stored_event(&conn, 7, "Interaction", "not json");
        stored_event(
            &conn,
            8,
            "Interaction",
            &main_prompt("the heron fishes at dawn"),
        );

        let found = stored(&conn, 0, 10).unwrap();
        let read: Vec<_> = found
            .iter()
            .map(|p| {
                (
                    p.event_id,
                    p.text.as_deref(),
                    p.machine.as_deref(),
                    p.malformed,
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                (2, Some("why does the heron wade"), Some("laptop"), false),
                (6, None, None, false),
                (7, None, None, true),
                (8, Some("the heron fishes at dawn"), Some("laptop"), false),
            ]
        );
        assert_eq!(
            (
                found[0].scope_id,
                found[0].session_id.as_deref(),
                found[0].at
            ),
            (2, Some("s"), at(7))
        );
        assert_eq!(found[0].source, "lifecycle");
        // After a row, and at most the limit.
        let next: Vec<i64> = stored(&conn, 2, 2)
            .unwrap()
            .iter()
            .map(|p| p.event_id)
            .collect();
        assert_eq!(next, [6, 7]);
    }

    /// #1352: a text that a forget or an erasure blocks is not added, and is counted.
    #[test]
    fn a_blocked_text_is_not_added() {
        let conn = crate::test_util::setup_memory_db();
        for (id, text) in [
            (1, "forgotten heron text here"),
            (2, "erased heron text here"),
        ] {
            prompt(&conn, id, 2, "s", id, text);
        }
        tombstones::forget(&conn, -1, &[2], "typed by mistake", at(50), {
            conn.execute(
                "INSERT INTO events (timestamp, event_type, payload, source, scope_id)
                 VALUES ('2026-01-02T00:00:00Z', 'MemoryOp', '{}', 'mcp', 1)",
                [],
            )
            .unwrap();
            conn.last_insert_rowid()
        })
        .unwrap();
        assert!(super::erase(&conn, 2, at(60)).unwrap());
        stored_event(
            &conn,
            10,
            "Interaction",
            &main_prompt("forgotten heron text here"),
        );
        stored_event(
            &conn,
            11,
            "Interaction",
            &main_prompt("erased heron text here"),
        );
        stored_event(
            &conn,
            12,
            "Interaction",
            &main_prompt("a heron text nobody blocked"),
        );
        let batch = [
            new_prompt(10, "forgotten heron text here"),
            new_prompt(11, "erased heron text here"),
            new_prompt(12, "a heron text nobody blocked"),
        ];

        let outcome = add(&conn, &batch, at(100), false).unwrap();
        let one = AddedPrompts {
            added: 1,
            blocked: 2,
            bytes: "a heron text nobody blocked".len(),
        };
        assert_eq!(outcome, one);
        let rows: Vec<i64> = list_all(&conn).iter().map(|p| p.event_id).collect();
        assert_eq!(rows, [1, 12]);
        // A second run adds nothing: the event has its row.
        let again = add(&conn, &batch, at(100), false).unwrap();
        let blocked = |blocked| AddedPrompts {
            blocked,
            ..AddedPrompts::default()
        };
        assert_eq!(again, blocked(2));

        // A tombstone holds the hash of the text as it was kept then: a prompt that today's
        // redaction changed is blocked by the forget of its earlier text.
        stored_event(
            &conn,
            13,
            "Interaction",
            &main_prompt("forgotten heron text here"),
        );
        let changed = NewPrompt {
            earlier_text: Some("forgotten heron text here".into()),
            ..new_prompt(13, "forgotten [REDACTED:denylist] text here")
        };
        assert_eq!(add(&conn, &[changed], at(100), false).unwrap(), blocked(1));
    }

    /// #1352: a block that names no memory is matched by a kept prompt or by a text the walk
    /// gives; one that matches neither is counted, and a memory's own forget is not a such block.
    #[test]
    fn a_block_that_matches_no_prompt_is_counted() {
        let conn = crate::test_util::setup_memory_db();
        prompt(&conn, 1, 2, "s", 1, "a kept heron prompt that is forgotten");
        let block = |text: &str| {
            conn.execute(
                "INSERT INTO fact_tombstones (content_hash, forgotten_at)
                 VALUES (?1, '2026-01-02T00:00:00Z')",
                [content_hash(text)],
            )
            .unwrap();
        };
        block("a kept heron prompt that is forgotten");
        block("an erased heron prompt whose event is walked");
        block("a text that no prompt gives any more");
        // A forgotten memory's block names its memory.
        let memory = crate::test_util::seed_without_vector(&conn, "a forgotten memory");
        conn.execute(
            "INSERT INTO fact_tombstones (fact_id, content_hash, forgotten_at)
             VALUES (?1, ?2, '2026-01-02T00:00:00Z')",
            params![memory, content_hash("a forgotten memory")],
        )
        .unwrap();
        let walked = ["an erased heron prompt whose event is walked".to_owned()];
        assert_eq!(unmatched_blocks(&conn, &walked).unwrap(), (3, 1));
        assert_eq!(unmatched_blocks(&conn, &[]).unwrap(), (3, 2));
    }

    /// #1352: a dry run decides as the write does and writes nothing; the row it would write is
    /// the one a live capture writes.
    #[test]
    fn a_dry_add_writes_nothing_and_counts_the_same() {
        let conn = crate::test_util::setup_memory_db();
        stored_event(
            &conn,
            1,
            "Interaction",
            &main_prompt("why does the heron wade"),
        );
        let batch = [new_prompt(1, "why does the heron wade")];
        let dry = add(&conn, &batch, at(100), true).unwrap();
        let one = AddedPrompts {
            added: 1,
            blocked: 0,
            bytes: "why does the heron wade".len(),
        };
        assert_eq!(dry, one);
        assert_eq!(list_all(&conn).len(), 0);
        assert_eq!(add(&conn, &batch, at(100), false).unwrap(), dry);
        let rows = list_all(&conn);
        assert_eq!(
            (
                rows[0].event_id,
                rows[0].scope_id,
                rows[0].content.as_str(),
                rows[0].at
            ),
            (1, 2, "why does the heron wade", at(7))
        );
        assert_eq!(
            (rows[0].machine.as_str(), rows[0].session_id.as_str()),
            ("laptop", "s")
        );
        // Due for its vector, and found by its words at once.
        assert_eq!(found(&conn, &asked(&[2], Some("heron"), None)), [1]);
    }

    /// #1351, decision 9, each rule in both directions: a prompt's forget hides every prompt of
    /// its text and is reversed by its own `unforget` and by no other; a memory's forget or an
    /// erasure of the same text keeps its block.
    #[test]
    fn a_prompt_is_forgotten_and_unforgotten_by_the_tombstone_that_names_it() {
        use me_types::types::ForgetOutcome;
        let conn = crate::test_util::setup_memory_db();
        let registry = UpcasterRegistry::new();
        prompt(&conn, 1, 2, "s1", 1, "run the heron suite again");
        prompt(&conn, 2, 2, "s2", 2, "run the heron suite again");
        prompt(&conn, 3, 2, "s3", 3, "the heron fishes at dawn");
        let heron = asked(&[2], Some("heron"), None);
        let record = |conn: &Connection| {
            conn.execute(
                "INSERT INTO events (timestamp, event_type, payload, source, scope_id)
                 VALUES ('2026-01-02T00:00:00Z', 'MemoryOp', '{}', 'mcp', 1)",
                [],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        let forget = |conn: &Connection, id: i64, homes: &[i64]| {
            let record = record(conn);
            tombstones::forget(conn, id, homes, "typed by mistake", at(50), record)
                .unwrap()
                .0
        };
        let stones = |conn: &Connection| -> Vec<(Option<i64>, Option<i64>)> {
            conn.prepare("SELECT prompt_event_id, record_event_id FROM fact_tombstones ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };

        // A prompt outside the caller's Homes answers as a missing one, and nothing is written.
        assert_eq!(forget(&conn, -1, &[3]), ForgetOutcome::NotFound);
        assert_eq!(forget(&conn, -99, &[2]), ForgetOutcome::NotFound);
        assert_eq!(stones(&conn), []);

        // One tombstone that names the prompt hides both prompts of its text.
        assert_eq!(forget(&conn, -1, &[2]), ForgetOutcome::Forgotten);
        assert_eq!(found(&conn, &heron), [3]);
        assert_eq!(forget(&conn, -2, &[2]), ForgetOutcome::AlreadyForgotten);
        assert_eq!(forget(&conn, -1, &[2]), ForgetOutcome::AlreadyForgotten);
        assert_eq!(stones(&conn).len(), 1);
        assert_eq!(stones(&conn)[0].0, Some(1));

        // `unforget` on the prompt no tombstone names changes nothing; on the named one both
        // show again.
        assert_eq!(
            tombstones::unforget_prompt(&conn, &registry, 2, at(60)).unwrap(),
            None
        );
        assert_eq!(found(&conn, &heron).len(), 1);
        assert_eq!(
            tombstones::unforget_prompt(&conn, &registry, 1, at(60)).unwrap(),
            Some(true)
        );
        assert_eq!(stones(&conn), []);
        let mut back = found(&conn, &heron);
        back.sort_unstable();
        assert_eq!(
            back,
            [2, 3],
            "the text once, at its newest copy, and the other prompt"
        );

        // A forgotten memory of the same text that was then erased left a tombstone with no fact:
        // with its forget record or without, a prompt's `unforget` never lifts it.
        for with_record in [true, false] {
            let kept = with_record.then(|| record(&conn));
            conn.execute(
                "INSERT INTO fact_tombstones (content_hash, forgotten_at, record_event_id)
                 VALUES (?1, '2026-01-03T00:00:00Z', ?2)",
                params![content_hash("run the heron suite again"), kept],
            )
            .unwrap();
            assert_eq!(found(&conn, &heron), [3]);
            assert_eq!(forget(&conn, -1, &[2]), ForgetOutcome::AlreadyForgotten);
            for id in [1, 2] {
                assert_eq!(
                    tombstones::unforget_prompt(&conn, &registry, id, at(70)).unwrap(),
                    None
                );
            }
            assert_eq!(
                found(&conn, &heron),
                [3],
                "the erased memory keeps its block"
            );
            conn.execute("DELETE FROM fact_tombstones", []).unwrap();
        }

        // A prompt's forget, then another block on the same text: `unforget` removes the
        // prompt's own tombstone and says that the text is still out of recall.
        assert_eq!(forget(&conn, -3, &[2]), ForgetOutcome::Forgotten);
        conn.execute(
            "INSERT INTO fact_tombstones (content_hash, forgotten_at) VALUES (?1, '2026-01-03T00:00:00Z')",
            [content_hash("the heron fishes at dawn")],
        )
        .unwrap();
        assert_eq!(
            tombstones::unforget_prompt(&conn, &registry, 3, at(80)).unwrap(),
            Some(false)
        );
        assert_eq!(stones(&conn), [(None, None)]);
        assert_eq!(found(&conn, &heron).len(), 1);

        // Forgotten, then erased: the name goes with the row, and no `unforget` finds it.
        conn.execute("DELETE FROM fact_tombstones", []).unwrap();
        assert_eq!(forget(&conn, -3, &[2]), ForgetOutcome::Forgotten);
        assert!(erase(&conn, 3, at(90)).unwrap());
        assert_eq!(
            tombstones::unforget_prompt(&conn, &registry, 3, at(95)).unwrap(),
            None
        );
        assert!(tombstones::blocks(&conn, "the heron fishes at dawn").unwrap());
        assert!(stones(&conn).iter().all(|(named, _)| named.is_none()));
    }
}
