//! The nightly job's SQL (#1289): the mark of a segment whose units ran
//! (`lifecycle_segments.dreamt_at`) and one row per unit (`nightly_units`).

use me_types::error::{MemoryError, Result};
use me_types::types::Timestamp;
use me_types::types::nightly::{RunNames, RunUnit, SegmentName, UnitRecord};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::{ScopeStore, classify};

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

/// The units kept last, while they are of the run named `run`, in the order they were kept.
///
/// # Errors
///
/// `Serialization` when a row is not a record, `Storage` on a SQL failure.
pub fn latest_units(conn: &Connection, run: &str) -> Result<Vec<RunUnit>> {
    let mut stmt = conn
        .prepare("SELECT id, run, report FROM nightly_units ORDER BY id DESC")
        .map_err(classify)?;
    let mut rows = stmt.query([]).map_err(classify)?;
    let mut units = Vec::new();
    while let Some(row) = rows.next().map_err(classify)? {
        if row.get::<_, String>(1).map_err(classify)? != run {
            break;
        }
        let report: String = row.get(2).map_err(classify)?;
        units.push(RunUnit {
            id: Some(row.get(0).map_err(classify)?),
            record: serde_json::from_str(&report)?,
        });
    }
    units.reverse();
    Ok(units)
}

/// The names of what `units` point at: each Home's scope path and the session of each segment
/// without a summary. An ID whose row is gone has no entry.
///
/// # Errors
///
/// `Storage` on a SQL failure.
pub fn names(conn: &Connection, units: &[RunUnit]) -> Result<RunNames> {
    let mut names = RunNames::default();
    for RunUnit { record, .. } in units {
        match ScopeStore::new(conn).chain(record.home) {
            Ok(chain) => {
                let labels: Vec<&str> = chain.iter().rev().map(|n| n.label.as_str()).collect();
                // The chain stops below the root, which the engine writes "/".
                let path = if labels.is_empty() {
                    "/".to_owned()
                } else {
                    labels.join("/")
                };
                names.homes.insert(record.home, path);
            }
            Err(MemoryError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        for &(id, _) in &record.no_summary {
            let name = conn
                .query_row(
                    "SELECT machine, session_id, number FROM lifecycle_segments WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(SegmentName {
                            machine: row.get(0)?,
                            session_id: row.get(1)?,
                            number: row.get(2)?,
                        })
                    },
                )
                .optional()
                .map_err(classify)?;
            names.segments.extend(name.map(|name| (id, name)));
        }
    }
    Ok(names)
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
