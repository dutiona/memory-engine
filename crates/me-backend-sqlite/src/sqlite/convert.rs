//! `FactFilter` → `FilterSql` translation for the `SQLite` search path.
//!
//! The [`SearchIndex`](me_storage::SearchIndex) trait takes a rich
//! [`FactFilter`]; this renders **all** of its dimensions into a parametrized SQL
//! boolean fragment ([`FilterSql`]) that the shared `search/{fts,vector}` cores
//! drop after `WHERE`/`AND` (#684). Each predicate transcribes the *exact* `SQLite`
//! SQL shape the hand-written store queries already use, so the lexical/vector path
//! stays parity-faithful to the row store:
//!
//! | Dimension              | SQL (oracle in `store/facts.rs`)                          |
//! |------------------------|-----------------------------------------------------------|
//! | `Active`               | `t_expired IS NULL`                                       |
//! | `IncludeExpired`       | *(no system-time predicate)*                              |
//! | `AsOf(t)`              | `t_expired IS NULL AND (t_valid IS NULL OR t_valid <= ?) AND (t_invalid IS NULL OR t_invalid > ?)` |
//! | `ValidDue(t)`          | `t_expired IS NULL AND t_valid IS NOT NULL AND t_valid <= ? AND t_valid > t_created AND (t_invalid IS NULL OR t_invalid > ?)` |
//! | `InPeriod{start,end}`  | `t_expired IS NULL AND (t_valid IS NULL OR t_valid < end) AND (t_invalid IS NULL OR t_invalid > start)`; `0` when `start >= end` |
//! | `fact_type`            | `fact_type = ?`                                           |
//! | `scope_ids` / `ids`    | `<col> IN (SELECT value FROM json_each(?))`              |
//! | `pinned`               | `is_pinned = ?` (`1`/`0`)                                 |
//! | `min_importance`       | `importance_score >= ?`                                   |
//! | `KeyAbsent(k)`         | `json_type(metadata, ?) IS NULL`                         |
//! | `KeyPresent(k)`        | `json_extract(metadata, ?) IS NOT NULL`                  |
//! | `KeyEquals(k, v)`      | `json_extract(metadata, ?) = ?`                          |
//! | `KeyNotEquals(k, v)`   | `json_extract(metadata, '$."k"') IS NOT ?`               |
//!
//! Timestamps bind as RFC3339 strings — the on-disk encoding (`facts.rs` writes
//! `to_rfc3339()`), so lexicographic `<=`/`>` ordering is correct for years
//! 0000-9999. Past 9999 the year gains a `+` sign and sorts before every stored
//! instant, so a valid-time instant outside that range is refused, never bound. The JSON path
//! (`$.k`) binds as a **parameter**, not interpolated, closing the injection seam
//! the store left open for its trusted-literal callers. `KeyNotEquals` alone writes the path of an
//! `[A-Za-z0-9_]+` key into the SQL, because an expression index matches nothing else.

use rusqlite::ToSql;
use serde_json::Value;

use crate::search::{FilterSql, serialize_scope_ids};
use crate::store::facts::fact_type_to_str;
use me_storage::{FactFilter, MetadataPredicate, TemporalFilter};
use me_types::error::{ConflictError, MemoryError, Result};
use me_types::types::Timestamp;

/// Translate a [`FactFilter`] into a [`FilterSql`] fragment for the search cores.
///
/// `prefix` qualifies every column reference (`"f."` for the FTS5 join, `""` for
/// the bare-table vector scan). The rendered `where_clause` is never empty (an
/// unconstrained filter — e.g. `IncludeExpired` with no other dimension — renders
/// the literal `1`).
///
/// # Errors
/// - [`MemoryError::Serialization`] if `scope_ids`/`ids` fail to serialize
///   (unreachable for `&[i64]`).
/// - [`MemoryError::Internal`] if a `KeyEquals` carries a null, a non-scalar JSON
///   value (array/object), or an unrepresentable number — `json_extract` equality
///   is defined only for non-null scalars (`= NULL` never matches) — or if the
///   `temporal` variant has no `SQLite` rendering.
/// - [`MemoryError::Conflict`] (`QueryValidation`) if a valid-time instant lies
///   outside years 0000-9999.
pub(super) fn build_filter_sql(filter: &FactFilter, prefix: &str) -> Result<FilterSql> {
    let mut preds: Vec<String> = Vec::new();
    let mut params: Vec<Box<dyn ToSql>> = Vec::new();

    push_temporal(filter.temporal, prefix, &mut preds, &mut params)?;

    if let Some(ft) = filter.fact_type {
        preds.push(format!("{prefix}fact_type = ?"));
        params.push(Box::new(fact_type_to_str(&ft).to_string()));
    }
    if let Some(ref scope_ids) = filter.scope_ids {
        push_id_membership(
            &format!("{prefix}scope_id"),
            scope_ids,
            &mut preds,
            &mut params,
        )?;
    }
    if let Some(ref ids) = filter.ids {
        push_id_membership(&format!("{prefix}id"), ids, &mut preds, &mut params)?;
    }
    if let Some(pinned) = filter.pinned {
        preds.push(format!("{prefix}is_pinned = ?"));
        params.push(Box::new(i64::from(pinned)));
    }
    if let Some(min) = filter.min_importance {
        preds.push(format!("{prefix}importance_score >= ?"));
        params.push(Box::new(min));
    }
    for predicate in &filter.metadata {
        push_metadata(predicate, prefix, &mut preds, &mut params)?;
    }

    let where_clause = if preds.is_empty() {
        "1".to_string()
    } else {
        preds.join(" AND ")
    };
    // `ValidDue` keeps the plan it has: no search reads it. An empty period renders `0`, which does
    // not imply the index's own `t_expired IS NULL`.
    let active = match filter.temporal {
        TemporalFilter::Active | TemporalFilter::AsOf(_) => true,
        TemporalFilter::InPeriod { start, end } => start < end,
        _ => false,
    };
    Ok(FilterSql {
        where_clause,
        params,
        by_home: active && filter.scope_ids.is_some() && filter.ids.is_none(),
    })
}

/// The metadata keys that `idx_facts_home` holds.
const HOME_KEYS: [&str; 2] = ["capture", "source"];

/// The part of `filter` that the Home index answers by itself, to find the facts before any is
/// read; the whole filter is then tested on those. `None` when the whole filter is that part, or
/// when the index does not serve it.
///
/// It MUST clear every condition that index does not hold: one left in reads every fact of the
/// Homes at each session start (#1243). Of the metadata it keeps what [`HOME_KEYS`] answer, and not
/// the session, which a start that goes on leaves out (#1382).
///
/// # Errors
/// As [`build_filter_sql`].
pub(super) fn home_part(filter: &FactFilter, prefix: &str) -> Result<Option<FilterSql>> {
    let home = FactFilter {
        temporal: TemporalFilter::Active,
        pinned: None,
        min_importance: None,
        metadata: filter
            .metadata
            .iter()
            .filter(|predicate| match predicate {
                // Against a null the predicate asks for the key's type, which is not in the index.
                MetadataPredicate::KeyNotEquals(key, value) => {
                    !value.is_null() && HOME_KEYS.contains(&key.as_str())
                }
                _ => false,
            })
            .cloned()
            .collect(),
        ..filter.clone()
    };
    if home == *filter || !build_filter_sql(filter, prefix)?.by_home {
        return Ok(None);
    }
    build_filter_sql(&home, prefix).map(Some)
}

/// Append the bi-temporal visibility predicate (and its params) for `temporal`.
///
/// Transcribes the five shapes documented on [`TemporalFilter`]; `IncludeExpired`
/// contributes no predicate (all rows visible). `AsOf`/`ValidDue` bind their
/// instant twice (once per `t_valid`/`t_invalid` comparison) as an RFC3339 string;
/// `InPeriod` binds `end`, then `start`, and renders `0` for an empty period.
///
/// # Errors
/// [`MemoryError::Conflict`] (`QueryValidation`) for an instant outside years
/// 0000-9999; [`MemoryError::Internal`] for a variant this backend cannot render.
fn push_temporal(
    temporal: TemporalFilter,
    prefix: &str,
    preds: &mut Vec<String>,
    params: &mut Vec<Box<dyn ToSql>>,
) -> Result<()> {
    match temporal {
        TemporalFilter::AsOf(t) | TemporalFilter::ValidDue(t) => orderable(t)?,
        TemporalFilter::InPeriod { start, end } => {
            orderable(start)?;
            orderable(end)?;
        }
        _ => {}
    }
    match temporal {
        TemporalFilter::Active => preds.push(format!("{prefix}t_expired IS NULL")),
        TemporalFilter::IncludeExpired => {}
        TemporalFilter::AsOf(t) => {
            // System-time guard included to match the store oracle `list_active_at`
            // (`facts.rs`): AsOf is "active AND valid at t", so soft-deleted rows
            // never surface — only `IncludeExpired` does.
            preds.push(format!(
                "{prefix}t_expired IS NULL \
                 AND ({prefix}t_valid IS NULL OR {prefix}t_valid <= ?) \
                 AND ({prefix}t_invalid IS NULL OR {prefix}t_invalid > ?)"
            ));
            params.push(Box::new(t.to_rfc3339()));
            params.push(Box::new(t.to_rfc3339()));
        }
        TemporalFilter::ValidDue(t) => {
            // Same system-time guard, matching the store oracle `list_due`.
            preds.push(format!(
                "{prefix}t_expired IS NULL \
                 AND {prefix}t_valid IS NOT NULL AND {prefix}t_valid <= ? \
                 AND {prefix}t_valid > {prefix}t_created \
                 AND ({prefix}t_invalid IS NULL OR {prefix}t_invalid > ?)"
            ));
            params.push(Box::new(t.to_rfc3339()));
            params.push(Box::new(t.to_rfc3339()));
        }
        TemporalFilter::InPeriod { start, end } if start >= end => preds.push("0".to_string()),
        TemporalFilter::InPeriod { start, end } => {
            // Same system-time guard, matching the store oracle `list_active_in_period`.
            preds.push(format!(
                "{prefix}t_expired IS NULL \
                 AND ({prefix}t_valid IS NULL OR {prefix}t_valid < ?) \
                 AND ({prefix}t_invalid IS NULL OR {prefix}t_invalid > ?)"
            ));
            params.push(Box::new(end.to_rfc3339()));
            params.push(Box::new(start.to_rfc3339()));
        }
        _ => {
            return Err(MemoryError::Internal(format!(
                "{temporal:?} has no SQLite rendering"
            )));
        }
    }
    Ok(())
}

/// Refuse a valid-time instant the RFC3339 text encoding cannot order (years outside 0000-9999).
fn orderable(t: Timestamp) -> Result<()> {
    if (0..=9999).contains(&t.year()) {
        Ok(())
    } else {
        Err(MemoryError::Conflict(ConflictError::QueryValidation(
            "valid-time instant outside years 0000-9999".into(),
        )))
    }
}

/// Append a `<col> IN (SELECT value FROM json_each(?))` membership predicate.
///
/// Preserves the `Some(empty)` = matches-nothing contract: an empty slice
/// serializes to `[]`, yielding an empty `json_each` that excludes every row.
fn push_id_membership(
    col: &str,
    ids: &[i64],
    preds: &mut Vec<String>,
    params: &mut Vec<Box<dyn ToSql>>,
) -> Result<()> {
    // `serialize_scope_ids(Some(_))` always yields `Some(json)`, so this `if let`
    // never drops the clause — it just reuses the shared `&[i64] -> json` helper.
    if let Some(json) = serialize_scope_ids(Some(ids))? {
        preds.push(format!("{col} IN (SELECT value FROM json_each(?))"));
        params.push(Box::new(json));
    }
    Ok(())
}

/// Append a metadata predicate, transcribing the store's JSON1 idioms.
///
/// `json_type(...) IS NULL` for **absence** (an absent key is `NULL`; a
/// present-`null` value has type `"null"`), `json_extract(...) IS NOT NULL` for
/// **presence** (collapses absent and present-`null` — the deliberate asymmetry
/// documented in `facts.rs`). The `$.k` path binds as a parameter.
fn push_metadata(
    predicate: &MetadataPredicate,
    prefix: &str,
    preds: &mut Vec<String>,
    params: &mut Vec<Box<dyn ToSql>>,
) -> Result<()> {
    match predicate {
        MetadataPredicate::KeyAbsent(key) => {
            preds.push(format!("json_type({prefix}metadata, ?) IS NULL"));
            params.push(Box::new(json_path(key)));
        }
        MetadataPredicate::KeyPresent(key) => {
            preds.push(format!("json_extract({prefix}metadata, ?) IS NOT NULL"));
            params.push(Box::new(json_path(key)));
        }
        // Present-and-explicitly-null: `json_extract(..) = NULL` is never true, so
        // null equality is `json_type(..) = 'null'` (the 'null' type is returned
        // only for a present JSON null, not for an absent key). The literal is
        // inline (not a bind) — it is a fixed SQL string, not caller input.
        MetadataPredicate::KeyEquals(key, Value::Null) => {
            preds.push(format!("json_type({prefix}metadata, ?) = 'null'"));
            params.push(Box::new(json_path(key)));
        }
        MetadataPredicate::KeyEquals(key, value) => {
            preds.push(format!("json_extract({prefix}metadata, ?) = ?"));
            params.push(Box::new(json_path(key)));
            params.push(value_to_sql(value)?);
        }
        // The negations: an absent key has no type, and `IS NOT` is null-safe, so it passes.
        MetadataPredicate::KeyNotEquals(key, Value::Null) => {
            preds.push(format!("json_type({prefix}metadata, ?) IS NOT 'null'"));
            params.push(Box::new(json_path(key)));
        }
        MetadataPredicate::KeyNotEquals(key, value) => {
            // `IS NOT` is null-safe, so an absent key passes. The module doc says why a plain key's
            // path is written out.
            let plain =
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if plain {
                preds.push(format!(
                    "json_extract({prefix}metadata, '{}') IS NOT ?",
                    json_path(key)
                ));
            } else {
                preds.push(format!("json_extract({prefix}metadata, ?) IS NOT ?"));
                params.push(Box::new(json_path(key)));
            }
            params.push(value_to_sql(value)?);
        }
    }
    Ok(())
}

/// Render a metadata key as a JSON path expression for the path argument of
/// `json_extract`/`json_type`.
///
/// The key is **double-quoted and escaped** (`$."key"`) so any valid JSON object
/// key works — an unquoted `$.user-id` is a `SQLite` JSON-path syntax error.
/// Quoting is identity-preserving for simple keys, so it stays parity-faithful to
/// the store's unquoted `'$.dream_cycle'` literals.
fn json_path(key: &str) -> String {
    let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
    format!("$.\"{escaped}\"")
}

/// Bind a non-null scalar `serde_json::Value` for comparison against a
/// `json_extract` result, matching how `SQLite` surfaces extracted JSON scalars
/// (text / integer / real; booleans as `1`/`0`).
///
/// `Null`, composite values (array/object), and non-finite numbers are rejected:
/// `= NULL` is never true in SQL, and equality against an extracted JSON scalar is
/// undefined for composites — so failing loud beats silently never matching.
fn value_to_sql(value: &Value) -> Result<Box<dyn ToSql>> {
    match value {
        Value::String(s) => Ok(Box::new(s.clone())),
        Value::Bool(b) => Ok(Box::new(i64::from(*b))),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Ok(Box::new(i)),
            (None, Some(f)) => Ok(Box::new(f)),
            (None, None) => Err(MemoryError::Internal(format!(
                "metadata KeyEquals: unrepresentable JSON number {n}"
            ))),
        },
        // `json_extract(...) = NULL` is never true in SQL, so a bound NULL would
        // silently match nothing. Reject and direct callers to KeyAbsent/KeyPresent,
        // which express null-ness correctly via `json_type`/`json_extract IS NULL`.
        Value::Null => Err(MemoryError::Internal(
            "metadata KeyEquals does not support a null value (`= NULL` never matches in SQL); \
             use KeyAbsent or KeyPresent to test for null/absence"
                .into(),
        )),
        Value::Array(_) | Value::Object(_) => Err(MemoryError::Internal(
            "metadata KeyEquals supports scalar JSON values only (string/number/bool); \
             got a composite value"
                .into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconstrained_active_filter_renders_expiry_only() {
        let sql = build_filter_sql(&FactFilter::new(), "f.").unwrap();
        assert_eq!(sql.where_clause, "f.t_expired IS NULL");
        assert!(sql.params.is_empty());
    }

    #[test]
    fn include_expired_with_no_other_dimension_renders_always_true() {
        let f = FactFilter::new().temporal(TemporalFilter::IncludeExpired);
        let sql = build_filter_sql(&f, "f.").unwrap();
        assert_eq!(sql.where_clause, "1");
        assert!(sql.params.is_empty());
    }

    #[test]
    fn asof_binds_instant_twice() {
        let t = me_types::types::Timestamp::now();
        let f = FactFilter::new().temporal(TemporalFilter::AsOf(t));
        let sql = build_filter_sql(&f, "").unwrap();
        assert!(sql.where_clause.contains("t_valid <= ?"));
        assert!(sql.where_clause.contains("t_invalid > ?"));
        assert_eq!(sql.params.len(), 2, "AsOf binds its instant twice");
    }

    fn period(start: &str, end: &str) -> TemporalFilter {
        TemporalFilter::InPeriod {
            start: start.parse().expect("start"),
            end: end.parse().expect("end"),
        }
    }

    #[test]
    fn in_period_renders_overlap_and_binds_its_bounds() {
        let f = FactFilter::new().temporal(period("2026-02-01T00:00:00Z", "2026-04-01T00:00:00Z"));
        let sql = build_filter_sql(&f, "f.").unwrap();
        assert_eq!(
            sql.where_clause,
            "f.t_expired IS NULL AND (f.t_valid IS NULL OR f.t_valid < ?) \
             AND (f.t_invalid IS NULL OR f.t_invalid > ?)"
        );
        let binds: Vec<_> = sql.params.iter().map(|p| p.to_sql().unwrap()).collect();
        assert_eq!(
            binds,
            [
                rusqlite::types::ToSqlOutput::from("2026-04-01T00:00:00+00:00"),
                rusqlite::types::ToSqlOutput::from("2026-02-01T00:00:00+00:00"),
            ],
            "t_valid compares with the end, t_invalid with the start"
        );
    }

    #[test]
    fn empty_period_renders_a_predicate_that_admits_nothing() {
        for f in [
            period("2026-02-01T00:00:00Z", "2026-02-01T00:00:00Z"),
            period("2026-04-01T00:00:00Z", "2026-02-01T00:00:00Z"),
        ] {
            let sql = build_filter_sql(&FactFilter::new().temporal(f), "").unwrap();
            assert_eq!(sql.where_clause, "0");
            assert!(sql.params.is_empty());
        }
    }

    #[test]
    fn instant_past_year_9999_is_refused() {
        let start = me_types::types::Timestamp::now();
        let max = me_types::types::Timestamp::MAX;
        for temporal in [
            TemporalFilter::AsOf(max),
            TemporalFilter::ValidDue(max),
            TemporalFilter::InPeriod { start, end: max },
        ] {
            let refused = build_filter_sql(&FactFilter::new().temporal(temporal), "");
            assert!(
                matches!(
                    refused,
                    Err(MemoryError::Conflict(ConflictError::QueryValidation(_)))
                ),
                "{temporal:?} must be refused"
            );
        }
    }

    #[test]
    fn every_dimension_contributes_exactly_one_clause_and_its_params() {
        let f = FactFilter::new()
            .fact_type(me_types::types::FactType::Semantic)
            .scope_ids(vec![1, 2])
            .ids(vec![10])
            .pinned(true)
            .with_metadata(MetadataPredicate::KeyAbsent("dream_cycle".into()));
        let sql = build_filter_sql(&f, "f.").unwrap();
        // Active expiry + fact_type + scope + ids + pinned + metadata = 6 clauses.
        assert_eq!(sql.where_clause.matches(" AND ").count(), 5);
        assert!(sql.where_clause.contains("f.fact_type = ?"));
        assert!(
            sql.where_clause
                .contains("f.id IN (SELECT value FROM json_each(?))")
        );
        assert!(sql.where_clause.contains("f.is_pinned = ?"));
        assert!(
            sql.where_clause
                .contains("json_type(f.metadata, ?) IS NULL")
        );
        // params: fact_type, scope_json, ids_json, pinned, metadata-path = 5.
        assert_eq!(sql.params.len(), 5);
    }

    #[test]
    fn key_equals_rejects_composite_value() {
        let f = FactFilter::new().with_metadata(MetadataPredicate::KeyEquals(
            "k".into(),
            serde_json::json!([1, 2, 3]),
        ));
        assert!(matches!(
            build_filter_sql(&f, ""),
            Err(MemoryError::Internal(_))
        ));
    }

    #[test]
    fn key_equals_null_renders_json_type_null_predicate() {
        // `= NULL` is never true in SQL; present-null equality is `json_type(..) = 'null'`.
        let f = FactFilter::new().with_metadata(MetadataPredicate::KeyEquals(
            "k".into(),
            serde_json::Value::Null,
        ));
        let sql = build_filter_sql(&f, "").unwrap();
        assert!(
            sql.where_clause.contains("json_type(metadata, ?) = 'null'"),
            "got: {}",
            sql.where_clause
        );
        // Only the path param — the 'null' literal is inline, not bound.
        assert_eq!(sql.params.len(), 1);
    }

    #[test]
    fn key_not_equals_keeps_an_absent_key_and_drops_the_value() {
        let f = FactFilter::new().with_metadata(MetadataPredicate::KeyNotEquals(
            "capture".into(),
            serde_json::json!("compaction_summary"),
        ));
        let sql = build_filter_sql(&f, "f.").unwrap();
        assert!(
            sql.where_clause
                .contains(r#"json_extract(f.metadata, '$."capture"') IS NOT ?"#),
            "got: {}",
            sql.where_clause
        );
        // The path is in the SQL, as in the index; the value is bound.
        assert_eq!(sql.params.len(), 1);
        let kept = |metadata: &str| matches(&f, metadata);
        assert!(kept("{}"), "an absent key passes");
        assert!(kept(r#"{"capture":"final_message"}"#));
        assert!(kept(r#"{"capture":null}"#), "a JSON null is not the value");
        assert!(!kept(r#"{"capture":"compaction_summary"}"#));
    }

    /// A key that is not a plain identifier never reaches the SQL text, quotes included.
    #[test]
    fn key_not_equals_binds_the_path_of_an_unusual_key() {
        for key in ["user-id", "it's", "a\"b", "", "é"] {
            let f = FactFilter::new().with_metadata(MetadataPredicate::KeyNotEquals(
                key.into(),
                serde_json::json!("x"),
            ));
            let sql = build_filter_sql(&f, "").unwrap();
            assert!(
                sql.where_clause
                    .ends_with("json_extract(metadata, ?) IS NOT ?"),
                "{key:?}: {}",
                sql.where_clause
            );
            assert_eq!(sql.params.len(), 2, "{key:?}");
            assert!(matches(&f, "{}"), "{key:?}");
            assert!(
                !matches(&f, &serde_json::json!({ key: "x" }).to_string()),
                "{key:?}"
            );
        }
    }

    #[test]
    fn key_not_equals_null_keeps_absent_drops_explicit_null() {
        let f = FactFilter::new().with_metadata(MetadataPredicate::KeyNotEquals(
            "k".into(),
            serde_json::Value::Null,
        ));
        let sql = build_filter_sql(&f, "").unwrap();
        assert!(
            sql.where_clause
                .contains("json_type(metadata, ?) IS NOT 'null'"),
            "got: {}",
            sql.where_clause
        );
        assert_eq!(sql.params.len(), 1);
        assert!(matches(&f, "{}"), "an absent key passes");
        assert!(matches(&f, r#"{"k":1}"#));
        assert!(!matches(&f, r#"{"k":null}"#));
    }

    /// `MetadataPredicate::holds`, which filters where no SQL runs (the archive search),
    /// agrees with the SQL the store compiles, over every shape and the scalars SQL coerces.
    #[test]
    fn holds_agrees_with_the_sql() {
        use serde_json::json;
        let values = [
            json!(true),
            json!(false),
            json!(1),
            json!(0),
            json!(1.0),
            json!(1.5),
            json!(9_007_199_254_740_993_i64),
            json!(9_007_199_254_740_992.0),
            json!(i64::MIN),
            json!(i64::MAX),
            json!(u64::MAX),
            json!(9_223_372_036_854_775_808.0),
            json!(-0.0),
            json!(1e300),
            json!("1"),
            json!("true"),
            json!("x"),
            json!(null),
        ];
        let metadata = std::iter::once("{}".to_owned())
            .chain(values.iter().map(|v| json!({ "k": v }).to_string()));
        for metadata in metadata {
            let parsed: Value = serde_json::from_str(&metadata).unwrap();
            let mut predicates = vec![
                MetadataPredicate::KeyAbsent("k".into()),
                MetadataPredicate::KeyPresent("k".into()),
            ];
            for v in &values {
                predicates.push(MetadataPredicate::KeyEquals("k".into(), v.clone()));
                predicates.push(MetadataPredicate::KeyNotEquals("k".into(), v.clone()));
            }
            for p in predicates {
                let f = FactFilter::new().with_metadata(p.clone());
                assert_eq!(
                    p.holds(&parsed),
                    matches(&f, &metadata),
                    "{p:?} over {metadata}"
                );
            }
        }
    }

    /// Whether a row holding `metadata` passes `filter`'s metadata predicates, evaluated by
    /// `SQLite` itself.
    fn matches(filter: &FactFilter, metadata: &str) -> bool {
        let mut preds = Vec::new();
        let mut params: Vec<Box<dyn ToSql>> = vec![Box::new(metadata.to_owned())];
        for p in &filter.metadata {
            push_metadata(p, "", &mut preds, &mut params).unwrap();
        }
        let sql = format!(
            "SELECT count(*) FROM (SELECT ? AS metadata) WHERE {}",
            preds.join(" AND ")
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let refs: Vec<&dyn ToSql> = params.iter().map(AsRef::as_ref).collect();
        conn.query_row(&sql, refs.as_slice(), |r| r.get::<_, i64>(0))
            .unwrap()
            == 1
    }

    #[test]
    fn json_path_quotes_and_escapes_special_keys() {
        assert_eq!(json_path("dream_cycle"), "$.\"dream_cycle\"");
        assert_eq!(json_path("user-id"), "$.\"user-id\"");
        // Embedded quote/backslash must be escaped, not break out of the path.
        assert_eq!(json_path("a\"b"), "$.\"a\\\"b\"");
        assert_eq!(json_path("a\\b"), "$.\"a\\\\b\"");
    }

    #[test]
    fn empty_scope_ids_round_trips_to_empty_json_each() {
        // Some(empty) must render the membership clause (matches nothing), NOT omit it.
        let f = FactFilter::new().scope_ids(Vec::<i64>::new());
        let sql = build_filter_sql(&f, "").unwrap();
        assert!(
            sql.where_clause
                .contains("scope_id IN (SELECT value FROM json_each(?))")
        );
        assert_eq!(sql.params.len(), 1);
    }
}
