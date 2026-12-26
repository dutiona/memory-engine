//! The nightly job's SQL (#1289): the mark of a segment whose units ran
//! (`lifecycle_segments.dreamt_at`) and one row per unit (`nightly_units`).

use me_types::error::{MemoryError, Result};
use me_types::types::Timestamp;
use me_types::types::nightly::UnitRecord;
use rusqlite::{Connection, params};

use super::classify;

/// Mark segment `id` as run at `at`.
///
/// # Errors
///
/// `NotFound` unless `id` is an ended segment without a mark, so a segment is marked once;
/// `Storage` on a SQL failure.
pub(crate) fn mark_segment(conn: &Connection, id: i64, at: Timestamp) -> Result<()> {
    let marked = conn
        .execute(
            "UPDATE lifecycle_segments SET dreamt_at = ?1
              WHERE id = ?2 AND ended_by IS NOT NULL AND dreamt_at IS NULL",
            params![at.to_utc_micros(), id],
        )
        .map_err(classify)?;
    if marked != 1 {
        return Err(MemoryError::NotFound(format!(
            "pending lifecycle segment {id}"
        )));
    }
    Ok(())
}

/// Keep `record` as one row and return the row's ID.
///
/// # Errors
///
/// `Serialization` when the record cannot be written as JSON, `Storage` on a SQL failure.
pub(crate) fn insert_unit(conn: &Connection, record: &UnitRecord) -> Result<i64> {
    let report = serde_json::to_string(record)?;
    conn.execute(
        "INSERT INTO nightly_units (run, home, report) VALUES (?1, ?2, ?3)",
        params![record.run, record.home, report],
    )
    .map_err(classify)?;
    Ok(conn.last_insert_rowid())
}

/// The Homes whose latest unit was full or failed, in scope ID order.
///
/// # Errors
///
/// `Storage` on a SQL failure.
pub(crate) fn backlog(conn: &Connection) -> Result<Vec<i64>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT home FROM nightly_units
              WHERE id IN (SELECT MAX(id) FROM nightly_units GROUP BY home)
                AND (json_extract(report, '$.more')
                     OR json_extract(report, '$.failed') IS NOT NULL)
              ORDER BY home",
        )
        .map_err(classify)?;
    let homes = stmt.query_map([], |r| r.get(0)).map_err(classify)?;
    Ok(homes.collect::<rusqlite::Result<_>>().map_err(classify)?)
}
