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
use me_types::types::{EmbeddingFailure, NextPrompt, PendingPrompt, PromptQueueStatus, Timestamp};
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
}
