//! The nightly job's SQL (#1289): the mark of a segment whose units ran
//! (`lifecycle_segments.dreamt_at`) and one row per unit (`nightly_units`).

use me_types::error::{CycleError, MemoryError, Result};
use me_types::types::cycle_report::CycleDelta;
use me_types::types::nightly::{
    Decision, FoundMemory, HomeSignal, NextProposal, Proposal, ProposalChange, ProposalMemory,
    ProposalRefusal, ReportedDelta, RunLine, RunNames, RunUnit, SegmentName, UnitRecord, Verdict,
    Waiting, folded,
};
use me_types::types::{FactId, HOW_TO_TAGS, MemoryKind, Timestamp};
use rusqlite::{Connection, OptionalExtension as _, params};
use std::collections::{BTreeMap, HashMap, HashSet};

use super::{ScopeStore, classify, tombstones};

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

/// Every kept run, newest first, with what its units hold (#1365). A run that kept no unit has
/// no row here.
///
/// # Errors
///
/// `Storage` on a SQL failure.
pub fn runs(conn: &Connection) -> Result<Vec<RunLine>> {
    let mut stmt = conn
        .prepare(
            "SELECT run, COUNT(*),
                    COALESCE(SUM(json_extract(report, '$.failed') IS NOT NULL), 0),
                    COALESCE(SUM(json_array_length(report, '$.held')), 0),
                    COALESCE(SUM(json_extract(report, '$.observed_total')), 0)
               FROM nightly_units GROUP BY run ORDER BY run DESC",
        )
        .map_err(classify)?;
    let count = |row: &rusqlite::Row<'_>, n: usize| row.get::<_, i64>(n).map(i64::unsigned_abs);
    let lines = stmt
        .query_map([], |row| {
            Ok(RunLine {
                run: row.get(0)?,
                units: count(row, 1)?,
                failed: count(row, 2)?,
                held: count(row, 3)?,
                observed: count(row, 4)?,
                decided: Vec::new(),
            })
        })
        .map_err(classify)?;
    let mut lines: Vec<RunLine> = lines.collect::<rusqlite::Result<_>>().map_err(classify)?;
    // A decided proposal no longer waits.
    for line in &mut lines {
        line.decided = decisions_of(conn, &line.run)?;
        line.held = line.held.saturating_sub(line.decided.len() as u64);
    }
    Ok(lines)
}

/// The units of the run named `run`, in the order they were kept: any kept run, where
/// [`latest_units`] reads the last one only.
///
/// # Errors
///
/// `Serialization` when a row is not a record, `Storage` on a SQL failure.
pub fn units_of(conn: &Connection, run: &str) -> Result<Vec<RunUnit>> {
    let mut stmt = conn
        .prepare("SELECT id, report FROM nightly_units WHERE run = ?1 ORDER BY id")
        .map_err(classify)?;
    let mut rows = stmt.query([run]).map_err(classify)?;
    let mut units = Vec::new();
    while let Some(row) = rows.next().map_err(classify)? {
        let report: String = row.get(1).map_err(classify)?;
        units.push(RunUnit {
            id: Some(row.get(0).map_err(classify)?),
            record: serde_json::from_str(&report)?,
        });
    }
    Ok(units)
}

/// The kept unit `id`, if any.
///
/// # Errors
///
/// `Serialization` when the row is not a record, `Storage` on a SQL failure.
pub fn unit(conn: &Connection, id: i64) -> Result<Option<RunUnit>> {
    let report: Option<String> = conn
        .query_row(
            "SELECT report FROM nightly_units WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(classify)?;
    report
        .map(|report| {
            Ok(RunUnit {
                id: Some(id),
                record: serde_json::from_str(&report)?,
            })
        })
        .transpose()
}

/// The scope path of scope `id`, while the scope exists.
fn scope_path(conn: &Connection, id: i64) -> Result<Option<String>> {
    match ScopeStore::new(conn).chain(id) {
        Ok(chain) => {
            let labels: Vec<&str> = chain.iter().rev().map(|n| n.label.as_str()).collect();
            // The chain stops below the root, which the engine writes "/".
            Ok(Some(if labels.is_empty() {
                "/".to_owned()
            } else {
                labels.join("/")
            }))
        }
        Err(MemoryError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The memory `id` as a proposal shows it (#1365), `None` once it was erased. One projection of
/// `facts`, so a reader with no embedding dimension can make it.
///
/// # Errors
///
/// `Serialization` when its metadata is no JSON, `Storage` on a SQL failure.
pub fn found_memory(conn: &Connection, id: FactId) -> Result<Option<FoundMemory>> {
    let row: Option<(String, String, i64, bool)> = conn
        .query_row(
            "SELECT content, metadata, scope_id, t_expired IS NULL FROM facts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(classify)?;
    let Some((content, metadata, scope, active)) = row else {
        return Ok(None);
    };
    let kind = MemoryKind::of_metadata(&serde_json::from_str(&metadata)?);
    Ok(Some(FoundMemory {
        content,
        kind: kind.label().to_owned(),
        home: scope_path(conn, scope)?.unwrap_or_else(|| format!("scope {scope}")),
        active,
    }))
}

/// The proposal `held` at `unit`/`position`, with the memories it names as the store holds them
/// now and what was decided on it.
///
/// # Errors
///
/// `Serialization` when a memory's metadata is no JSON, `Storage` on a SQL failure.
pub fn proposal(
    conn: &Connection,
    unit: i64,
    position: usize,
    held: ReportedDelta,
) -> Result<Proposal> {
    let named = match &held.delta {
        CycleDelta::Promote { fact_id, .. } => vec![*fact_id],
        CycleDelta::Supersede { old_id, new_id } => vec![*old_id, *new_id],
        _ => Vec::new(),
    };
    let memories = named
        .into_iter()
        .map(|id| {
            Ok(ProposalMemory {
                id,
                found: found_memory(conn, id)?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Proposal {
        unit,
        position,
        held,
        memories,
        decision: decision_at(conn, unit, position)?,
    })
}

/// How many promotions [`waiting`] shows at once (the owner, 2026-12-30).
const NEXT: usize = 10;

/// What waits for the owner over every kept run (#1429), as [`Waiting`] says it.
///
/// Every kept report is read: the queue is what the owner left undecided, however old.
///
/// # Errors
///
/// `Serialization` when a row is not a record, `Storage` on a SQL failure.
pub fn waiting(conn: &Connection, now: Timestamp) -> Result<Waiting> {
    let mut stmt = conn
        .prepare("SELECT id, report FROM nightly_units ORDER BY id")
        .map_err(classify)?;
    let mut rows = stmt.query([]).map_err(classify)?;
    let mut promotions = Vec::new();
    // By copy, so that one proposed again keeps its latest address: a later unit retires every
    // copy for the same memory, where an earlier one may name a copy retired since.
    let mut copies = BTreeMap::new();
    while let Some(row) = rows.next().map_err(classify)? {
        let unit: i64 = row.get(0).map_err(classify)?;
        let report: String = row.get(1).map_err(classify)?;
        let record: UnitRecord = serde_json::from_str(&report)?;
        for (position, held) in record.held.into_iter().enumerate() {
            if decided(conn, &held.delta)? {
                continue;
            }
            if still(holds(conn, &held.delta, record.home, now))?.is_none() {
                continue;
            }
            match held.delta {
                CycleDelta::Promote { fact_id, .. } => {
                    promotions.push((fact_id, unit, position, held));
                }
                CycleDelta::Supersede { old_id, .. } => {
                    copies.insert(old_id, (unit, position));
                }
                _ => {}
            }
        }
    }
    let ids: Vec<FactId> = promotions.iter().map(|(id, ..)| *id).collect();
    for id in &ids {
        copies.remove(id);
    }
    let mut copies: Vec<(i64, usize)> = copies.into_values().collect();
    copies.sort_unstable();

    let worth = worth(conn, &ids)?;
    promotions.sort_by(|(a, a_unit, a_position, _), (b, b_unit, b_position, _)| {
        let (a, b) = (&worth[a], &worth[b]);
        b.shown_at
            .cmp(&a.shown_at)
            .then(b.importance.total_cmp(&a.importance))
            .then((a_unit, a_position).cmp(&(b_unit, b_position)))
    });
    // A decision on one promotion speaks for its text in its Home ([`decided`]): shown once.
    let mut texts = HashSet::new();
    promotions.retain(|(id, ..)| texts.insert(&worth[id].text));
    let waiting = promotions.len();
    let next = promotions
        .into_iter()
        .take(NEXT)
        .map(|(id, unit, position, held)| {
            Ok(NextProposal {
                proposal: proposal(conn, unit, position, held)?,
                shown_at: worth[&id].shown_at,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Waiting {
        next,
        promotions: waiting,
        copies,
    })
}

/// What orders the promotions that wait, and tells which are of one text.
struct Worth {
    /// When a session start was last served the memory.
    shown_at: Option<Timestamp>,
    importance: f64,
    /// Its Home and the hash of its text.
    text: (i64, String),
}

/// The [`Worth`] of each memory of `ids`. One scan of `recall_injections`, read as [`signals`]
/// reads it.
fn worth(conn: &Connection, ids: &[FactId]) -> Result<HashMap<FactId, Worth>> {
    let mut stmt = conn
        .prepare(
            "WITH served AS (
                 SELECT json_extract(r.items, i.fullkey || '.fact') AS fact, MAX(r.read_at) AS at
                   FROM recall_injections r, json_each(r.items) i
                  WHERE json_type(r.items, i.fullkey || '.fact') = 'integer'
                  GROUP BY 1)
             SELECT f.id, s.at, f.importance, f.scope_id, f.content_hash
               FROM facts f LEFT JOIN served s ON s.fact = f.id
              WHERE f.id IN (SELECT value FROM json_each(?1))",
        )
        .map_err(classify)?;
    stmt.query_map([serde_json::to_string(ids)?], |row| {
        let shown: Option<String> = row.get(1)?;
        let worth = Worth {
            shown_at: super::parse_optional_timestamp(shown.as_deref())?,
            importance: row.get(2)?,
            text: (row.get(3)?, row.get(4)?),
        };
        Ok((row.get(0)?, worth))
    })
    .map_err(classify)?
    .collect::<rusqlite::Result<_>>()
    .map_err(|error| classify(error).into())
}

/// A memory that stands as a held proposal's ground needs it.
pub(crate) struct Standing {
    pub content: String,
    pub is_pinned: bool,
    content_hash: String,
    kind: MemoryKind,
}

/// Memory `id` as a held proposal's ground needs it at `now`: it exists, is not expired, is
/// still valid, and is filed at the unit's Home. Otherwise it "changed since the report".
pub(crate) fn standing(
    conn: &Connection,
    id: FactId,
    home: i64,
    now: Timestamp,
) -> Result<Standing> {
    let row = conn
        .query_row(
            "SELECT content, is_pinned, content_hash, metadata, t_invalid FROM facts
              WHERE id = ?1 AND scope_id = ?2 AND t_expired IS NULL",
            params![id, home],
            |r| {
                let end: Option<String> = r.get(4)?;
                let end = super::parse_optional_timestamp(end.as_deref())?;
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?, end))
            },
        )
        .optional()
        .map_err(classify)?;
    match row {
        Some((content, is_pinned, content_hash, metadata, end))
            if end.is_none_or(|end| end > now) =>
        {
            Ok(Standing {
                content,
                is_pinned,
                content_hash,
                kind: MemoryKind::of_metadata(&serde_json::from_str(&metadata)?),
            })
        }
        _ => refused(ProposalRefusal::Changed(id)),
    }
}

/// What a check found, `None` when it refuses the proposal; a read that failed is the error it
/// was, never "changed".
pub(crate) fn still<T>(found: Result<T>) -> Result<Option<T>> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(MemoryError::Cycle(CycleError::Proposal(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The text of memory `id` while it stands. When an applied decision retired it for an identical
/// one, its text and those of the one kept, and so on along the chain (#1429). `None` when no
/// memory at its end stands.
pub(crate) fn texts_kept(
    conn: &Connection,
    mut id: FactId,
    home: i64,
    now: Timestamp,
) -> Result<Option<Vec<String>>> {
    let mut texts = Vec::new();
    loop {
        if let Some(memory) = still(standing(conn, id, home, now))? {
            texts.push(memory.content);
            return Ok(Some(texts));
        }
        // Only the expiry the decision wrote: a memory forgotten since is at no end of a chain.
        let retired: Option<(String, FactId)> = conn
            .query_row(
                "SELECT f.content, e.source_fact_id
                   FROM nightly_decisions d
                   JOIN facts f ON f.id = d.fact_id
                   JOIN edges e ON e.id = d.made
                  WHERE d.fact_id = ?1 AND d.change = 'retire' AND d.decision = 'applied'
                    AND d.reverted_at IS NULL AND f.scope_id = ?2 AND f.t_expired = d.decided_at",
                params![id, home],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(classify)?;
        let Some((text, kept)) = retired else {
            return Ok(None);
        };
        texts.push(text);
        id = kept;
    }
}

pub(crate) const fn refused<T>(refusal: ProposalRefusal) -> Result<T> {
    Err(MemoryError::Cycle(CycleError::Proposal(refusal)))
}

/// Check what the change `delta` of a unit over `home` needs of the store at `now`, before
/// anything is written, and name each check that passed. `apply` begins with it, and
/// [`waiting`] leaves out what it refuses.
///
/// # Errors
///
/// `CycleError::Proposal` with the refusal, `Storage` on a SQL failure.
pub(crate) fn holds(
    conn: &Connection,
    delta: &CycleDelta,
    home: i64,
    now: Timestamp,
) -> Result<Vec<&'static str>> {
    match delta {
        CycleDelta::Supersede { old_id, new_id } => {
            let copy = standing(conn, *old_id, home, now)?;
            let kept = standing(conn, *new_id, home, now)?;
            if copy.is_pinned
                || !copy.kind.is_captured()
                || folded(&copy.content) != folded(&kept.content)
            {
                return refused(ProposalRefusal::Changed(*old_id));
            }
            Ok(vec![
                "both memories stand at the unit's Home",
                "the copy is captured and not pinned",
                "the two texts are identical once folded",
            ])
        }
        CycleDelta::Promote { fact_id, .. } => {
            let source = standing(conn, *fact_id, home, now)?;
            let pinned_twin: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM facts
                      WHERE scope_id = ?1 AND content_hash = ?2 AND is_pinned = 1
                        AND t_expired IS NULL",
                    params![home, source.content_hash],
                    |row| row.get(0),
                )
                .map_err(classify)?;
            if source.is_pinned || pinned_twin || tombstones::blocks(conn, &source.content)? {
                return refused(ProposalRefusal::Changed(*fact_id));
            }
            Ok(vec![
                "the memory stands at the unit's Home",
                "no pinned memory of the Home has this text",
                "no forget blocks the text",
            ])
        }
        _ => refused(ProposalRefusal::Unsupported("this kind of proposal")),
    }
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
        if let Some(path) = scope_path(conn, record.home)? {
            names.homes.insert(record.home, path);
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

/// What a run orders `homes` by (#1366), one entry per Home in the order given: when a session
/// start was last served one of its memories, and whether it holds a how-to note still to read.
///
/// One scan of `recall_injections`: no index serves a search by served memory.
///
/// # Errors
///
/// `Storage` on a SQL failure.
pub(crate) fn signals(conn: &Connection, homes: &[i64]) -> Result<Vec<HomeSignal>> {
    let asked = serde_json::to_string(homes)?;
    let mut served = std::collections::HashMap::new();
    // An item names its memory under `fact`; the candidates are not what a session was shown.
    // The field is read by its path in the whole array: an item that is no object has none,
    // where reading it as a document of its own would fail the statement.
    let mut stmt = conn
        .prepare_cached(
            "SELECT f.scope_id, MAX(r.read_at)
               FROM recall_injections r, json_each(r.items) i
               JOIN facts f ON f.id = json_extract(r.items, i.fullkey || '.fact')
              WHERE json_type(r.items, i.fullkey || '.fact') = 'integer'
                AND f.scope_id IN (SELECT value FROM json_each(?1))
              GROUP BY f.scope_id",
        )
        .map_err(classify)?;
    let mut rows = stmt.query(params![asked]).map_err(classify)?;
    while let Some(row) = rows.next().map_err(classify)? {
        let at: String = row.get(1).map_err(classify)?;
        let at = super::parse_timestamp(&at).map_err(classify)?;
        served.insert(row.get::<_, i64>(0).map_err(classify)?, at);
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT f.scope_id
               FROM facts f, json_each(f.metadata, '$.concepts') c
              WHERE f.scope_id IN (SELECT value FROM json_each(?1))
                AND f.t_expired IS NULL
                AND json_type(f.metadata, '$.dream_cycle') IS NULL
                AND json_type(f.metadata, '$.concepts') = 'array'
                AND c.type = 'text'
                AND c.value IN (SELECT value FROM json_each(?2))",
        )
        .map_err(classify)?;
    let tagged: std::collections::HashSet<i64> = stmt
        .query_map(params![asked, serde_json::to_string(&HOW_TO_TAGS)?], |r| {
            r.get(0)
        })
        .map_err(classify)?
        .collect::<rusqlite::Result<_>>()
        .map_err(classify)?;
    Ok(homes
        .iter()
        .map(|&home| HomeSignal {
            home,
            served_at: served.get(&home).copied(),
            how_to: tagged.contains(&home),
        })
        .collect())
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

const DECISION_COLUMNS: &str =
    "unit, position, change, fact_id, decision, decided_at, made, reverted_at, trace";

fn row_to_decision(row: &rusqlite::Row<'_>) -> rusqlite::Result<Decision> {
    let text = |index: usize, value: String| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            format!("not a value of this column: {value}").into(),
        )
    };
    let at = |index: usize, value: String| {
        Timestamp::parse_rfc3339(&value).map_err(|_| text(index, value))
    };
    let change = match row.get::<_, String>(2)?.as_str() {
        "promote" => ProposalChange::Promote,
        "retire" => ProposalChange::Retire,
        other => return Err(text(2, other.to_owned())),
    };
    let decision = match row.get::<_, String>(4)?.as_str() {
        "applied" => Verdict::Applied,
        "rejected" => Verdict::Rejected,
        other => return Err(text(4, other.to_owned())),
    };
    let trace: String = row.get(8)?;
    Ok(Decision {
        unit: row.get(0)?,
        position: usize::try_from(row.get::<_, i64>(1)?).map_err(|_| text(1, "negative".into()))?,
        change,
        fact_id: row.get(3)?,
        decision,
        decided_at: at(5, row.get(5)?)?,
        made: row.get(6)?,
        reverted_at: row
            .get::<_, Option<String>>(7)?
            .map(|value| at(7, value))
            .transpose()?,
        trace: serde_json::from_str(&trace).map_err(|_| text(8, trace))?,
    })
}

/// The decision on the proposal at `unit`/`position`, if the owner made one (#1396).
///
/// # Errors
///
/// `Storage` on a SQL failure or a row that is no decision.
pub fn decision_at(conn: &Connection, unit: i64, position: usize) -> Result<Option<Decision>> {
    conn.query_row(
        &format!(
            "SELECT {DECISION_COLUMNS} FROM nightly_decisions WHERE unit = ?1 AND position = ?2"
        ),
        params![unit, i64::try_from(position).unwrap_or(i64::MAX)],
        row_to_decision,
    )
    .optional()
    .map_err(|error| classify(error).into())
}

/// Every decision on a proposal of the run `run`, by unit and position.
///
/// # Errors
///
/// `Storage` on a SQL failure or a row that is no decision.
pub fn decisions_of(conn: &Connection, run: &str) -> Result<Vec<Decision>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {DECISION_COLUMNS} FROM nightly_decisions
              WHERE unit IN (SELECT id FROM nightly_units WHERE run = ?1)
              ORDER BY unit, position"
        ))
        .map_err(classify)?;
    stmt.query_map([run], row_to_decision)
        .map_err(classify)?
        .collect::<rusqlite::Result<_>>()
        .map_err(|error| classify(error).into())
}

/// Keep `decision`. A proposal is decided once: a second row at its address is refused by the
/// table.
pub(crate) fn insert_decision(conn: &Connection, decision: &Decision) -> Result<()> {
    conn.execute(
        &format!("INSERT INTO nightly_decisions ({DECISION_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"),
        params![
            decision.unit,
            i64::try_from(decision.position).unwrap_or(i64::MAX),
            decision.change.as_str(),
            decision.fact_id,
            decision.decision.as_str(),
            decision.decided_at.to_rfc3339(),
            decision.made,
            decision.reverted_at.map(|at| at.to_rfc3339()),
            decision.trace.to_string(),
        ],
    )
    .map_err(classify)?;
    Ok(())
}

/// Mark the applied decision at `unit`/`position` as reverted at `at`.
pub(crate) fn mark_reverted(
    conn: &Connection,
    unit: i64,
    position: usize,
    at: Timestamp,
) -> Result<()> {
    let changed = conn
        .execute(
            "UPDATE nightly_decisions SET reverted_at = ?3
              WHERE unit = ?1 AND position = ?2 AND decision = 'applied' AND reverted_at IS NULL",
            params![
                unit,
                i64::try_from(position).unwrap_or(i64::MAX),
                at.to_rfc3339()
            ],
        )
        .map_err(classify)?;
    if changed == 1 {
        Ok(())
    } else {
        Err(MemoryError::Internal(
            "the decision to revert is not an applied one".into(),
        ))
    }
}

/// Whether the owner already decided the change `delta` makes, at any address (#1396).
///
/// A retirement of the same memory, whatever it is retired for; a promotion of the same memory,
/// or of one that has the text of a decided promotion's memory in the same Home. The text is
/// compared by the hash the memories already carry, and nothing of it is kept with a decision:
/// once that memory is erased, its decision matches nothing.
///
/// # Errors
///
/// `Storage` on a SQL failure.
pub fn decided(conn: &Connection, delta: &CycleDelta) -> Result<bool> {
    let Some((change, fact_id)) = ProposalChange::of(delta) else {
        return Ok(false);
    };
    let sql = match change {
        ProposalChange::Retire => {
            "SELECT COUNT(*) > 0 FROM nightly_decisions WHERE change = 'retire' AND fact_id = ?1"
        }
        ProposalChange::Promote => {
            "SELECT COUNT(*) > 0 FROM nightly_decisions d
              WHERE d.change = 'promote'
                AND (d.fact_id = ?1
                     OR EXISTS (SELECT 1 FROM facts theirs, facts mine
                                 WHERE theirs.id = d.fact_id AND mine.id = ?1
                                   AND theirs.content_hash = mine.content_hash
                                   AND theirs.scope_id = mine.scope_id))"
        }
    };
    conn.query_row(sql, [fact_id], |row| row.get(0))
        .map_err(|error| classify(error).into())
}

#[cfg(test)]
mod tests {
    use me_types::types::cycle_report::CycleDelta;
    use me_types::types::nightly::{Observation, ReportedDelta};

    use super::*;
    use crate::test_util::{seed_without_vector, setup_memory_db};

    fn record(run: &str, home: i64) -> UnitRecord {
        let at = Timestamp::from_ymd_hms(2026, 1, 1, 0, 0, 0).unwrap();
        UnitRecord {
            run: run.to_owned(),
            home,
            backend: "deterministic".into(),
            started_at: at,
            ended_at: at,
            failed: None,
            read: Vec::new(),
            more: false,
            segments: Vec::new(),
            no_summary: Vec::new(),
            applied: Vec::new(),
            held: Vec::new(),
            refused: Vec::new(),
            observed: Vec::new(),
            observed_total: 0,
            pairs_complete: true,
        }
    }

    fn held(fact_id: i64) -> ReportedDelta {
        ReportedDelta {
            delta: CycleDelta::Supersede {
                old_id: fact_id,
                new_id: fact_id + 1,
            },
            ground: "identical text".into(),
            before: None,
        }
    }

    /// Three runs of two, one and one units, kept in that order.
    fn store() -> Connection {
        let conn = crate::test_util::setup_memory_db();
        let first = "2026-01-01T03:00:00.000000Z";
        let second = "2026-01-02T03:00:00.000000Z";
        let third = "2026-01-03T03:00:00.000000Z";
        insert_unit(&conn, &record(first, 2)).unwrap();
        insert_unit(
            &conn,
            &UnitRecord {
                failed: Some("conflict".into()),
                ..record(first, 3)
            },
        )
        .unwrap();
        insert_unit(
            &conn,
            &UnitRecord {
                held: vec![held(10), held(20)],
                ..record(second, 2)
            },
        )
        .unwrap();
        // Seven observations, of which the list keeps one.
        insert_unit(
            &conn,
            &UnitRecord {
                observed: vec![Observation {
                    facts: vec![1, 2],
                    similarity: Some(0.9),
                    ground: "similar".into(),
                }],
                observed_total: 7,
                ..record(third, 2)
            },
        )
        .unwrap();
        conn
    }

    #[test]
    fn the_runs_are_listed_newest_first_with_their_counts() {
        let conn = store();
        let line = |run: &str, units, failed, held, observed| RunLine {
            run: run.to_owned(),
            units,
            failed,
            held,
            observed,
            decided: Vec::new(),
        };
        assert_eq!(
            runs(&conn).unwrap(),
            [
                line("2026-01-03T03:00:00.000000Z", 1, 0, 0, 7),
                line("2026-01-02T03:00:00.000000Z", 1, 0, 2, 0),
                line("2026-01-01T03:00:00.000000Z", 2, 1, 0, 0),
            ]
        );
        assert_eq!(runs(&crate::test_util::setup_memory_db()).unwrap(), []);
    }

    /// An older run is read whole, which `latest_units` cannot do: it stops at the first row of
    /// another run.
    #[test]
    fn the_units_of_an_older_run_are_read() {
        let conn = store();
        let first = "2026-01-01T03:00:00.000000Z";
        assert_eq!(latest_units(&conn, first).unwrap(), []);
        let units = units_of(&conn, first).unwrap();
        let homes: Vec<(Option<i64>, i64)> = units.iter().map(|u| (u.id, u.record.home)).collect();
        assert_eq!(homes, [(Some(1), 2), (Some(2), 3)]);
        assert_eq!(units_of(&conn, "2026-01-09T03:00:00.000000Z").unwrap(), []);

        assert_eq!(
            unit(&conn, 3).unwrap().unwrap().record.held,
            [held(10), held(20)]
        );
        assert_eq!(unit(&conn, 9).unwrap(), None);
    }

    /// A memory of `home` with `metadata`.
    fn memory(conn: &Connection, home: i64, content: &str, metadata: &str) -> i64 {
        conn.execute(
            "INSERT OR IGNORE INTO scopes (id, parent_id, label, depth) VALUES (?1, 1, ?2, 1)",
            params![home, format!("project:{home}")],
        )
        .unwrap();
        let id = seed_without_vector(conn, content);
        conn.execute(
            "UPDATE facts SET scope_id = ?1, metadata = ?2 WHERE id = ?3",
            params![home, metadata, id],
        )
        .unwrap();
        id
    }

    /// A session start read at `read_at` that was served `items` and held `candidates`.
    fn start(conn: &Connection, event: &str, read_at: &str, items: &str, candidates: &str) {
        conn.execute(
            "INSERT INTO recall_injections
                 (machine, event_id, session_id, start_key, read_at, duration_ms, settings,
                  candidates, items, block_bytes, status)
             VALUES ('laptop', ?1, 's', 'k', ?2, 1, '{}', ?3, ?4, 0, 'memory: OK')",
            params![event, read_at, candidates, items],
        )
        .unwrap();
    }

    /// #1366: a Home was served when a start's items name one of its memories under `fact`, at
    /// the latest such read; it holds a how-to note while a tagged memory is active and unread.
    #[test]
    fn the_signals_of_a_home() {
        let conn = setup_memory_db();
        let served = memory(&conn, 2, "served twice", "{}");
        let candidate = memory(&conn, 3, "only a candidate", "{}");
        memory(&conn, 4, "never named", "{}");
        let early = "2026-12-01T08:00:00.000000Z";
        let late = "2026-12-02T08:00:00.000000Z";
        start(
            &conn,
            "e1",
            late,
            &format!(r#"[{{"fact":{served}}}]"#),
            "[]",
        );
        start(
            &conn,
            "e2",
            early,
            &format!(r#"[{{"fact":{served}}}]"#),
            "[]",
        );
        // Named among the candidates only, by an entry with no `fact`, and by one that is no
        // integer: none of them is a memory a session was served.
        let named = format!(r#"[{{"fact":{candidate}}}]"#);
        start(&conn, "e3", late, "[]", &named);
        // An item that is no object is passed over too, and fails nothing.
        let odd = format!(r#"[{{"position":1}},{{"fact":"{candidate}"}},"unexpected",7,null]"#);
        start(&conn, "e4", late, &odd, "[]");

        let tagged = r#"{"concepts":["what-changed","gotcha"]}"#;
        memory(&conn, 5, "a how-to note", tagged);
        memory(
            &conn,
            6,
            "another concept",
            r#"{"concepts":["what-changed"]}"#,
        );
        // The signal reads the tags from a list only.
        memory(&conn, 9, "no list", r#"{"concepts":"gotcha"}"#);
        memory(
            &conn,
            7,
            "read already",
            r#"{"concepts":["pattern"],"dream_cycle":3}"#,
        );
        let expired = memory(&conn, 8, "expired", tagged);
        conn.execute(
            "UPDATE facts SET t_expired = '2026-12-03T00:00:00Z' WHERE id = ?1",
            [expired],
        )
        .unwrap();

        let signals = signals(&conn, &[8, 2, 3, 4, 5, 6, 7, 9]).unwrap();
        let read: Vec<(i64, Option<String>, bool)> = signals
            .iter()
            .map(|s| (s.home, s.served_at.map(Timestamp::to_utc_micros), s.how_to))
            .collect();
        assert_eq!(
            read,
            [
                (8, None, false),
                (2, Some(late.to_owned()), false),
                (3, None, false),
                (4, None, false),
                (5, None, true),
                (6, None, false),
                (7, None, false),
                (9, None, false),
            ]
        );
    }
}
