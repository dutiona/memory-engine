//! The closed metadata predicate set (#1237: moved here from `me-storage` so a query can carry
//! it).

/// A single metadata predicate — a **closed** set matching exactly the JSON1 shapes the store
/// uses (YAGNI on a general language). Each holds over a top-level key of a fact's `metadata`.
///
/// # Examples
///
/// ```
/// use me_types::types::MetadataPredicate;
///
/// // Every fact but a compaction summary, a fact without the key included.
/// let p = MetadataPredicate::KeyNotEquals("capture".into(), serde_json::json!("compaction_summary"));
/// assert_ne!(p, MetadataPredicate::KeyEquals("capture".into(), serde_json::json!("compaction_summary")));
/// ```
// `Eq` is intentionally NOT derived: `KeyEquals` carries a `serde_json::Value`,
// which is not `Eq` (it holds `f64`). clippy's `derive_partial_eq_without_eq`
// false-positives here — deriving `Eq` would not compile.
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Debug, Clone, PartialEq)]
pub enum MetadataPredicate {
    /// Key absent: `json_type(metadata, '$.k') IS NULL` (the dream-cycle "not yet
    /// marked" probe).
    KeyAbsent(String),
    /// Key present: `json_extract(metadata, '$.k') IS NOT NULL`.
    KeyPresent(String),
    /// Key equals a JSON value: `json_extract(metadata, '$.k') = ?`. `Null` holds only for a
    /// present JSON null.
    KeyEquals(String, serde_json::Value),
    /// The negation of [`KeyEquals`](Self::KeyEquals), with the same null semantics: an absent
    /// key passes, and `Null` refuses only a present JSON null.
    KeyNotEquals(String, serde_json::Value),
}

impl MetadataPredicate {
    /// Whether a fact whose metadata is `metadata` passes, with the store's SQL semantics:
    /// `KeyPresent` refuses a JSON null, an absent key passes `KeyNotEquals`, and numbers and
    /// booleans compare as SQL numbers (`true` equals `1`, `1` equals `1.0`), so an archived fact gets
    /// the answer a search gives it.
    ///
    /// # Examples
    ///
    /// ```
    /// use me_types::types::MetadataPredicate;
    /// use serde_json::json;
    ///
    /// let not_a_summary =
    ///     MetadataPredicate::KeyNotEquals("capture".into(), json!("compaction_summary"));
    /// assert!(not_a_summary.holds(&json!({})));
    /// assert!(!not_a_summary.holds(&json!({ "capture": "compaction_summary" })));
    /// ```
    #[must_use]
    pub fn holds(&self, metadata: &serde_json::Value) -> bool {
        let value = |key: &str| metadata.get(key);
        match self {
            Self::KeyAbsent(key) => value(key).is_none(),
            Self::KeyPresent(key) => value(key).is_some_and(|v| !v.is_null()),
            Self::KeyEquals(key, expected) => value(key).is_some_and(|v| same(v, expected)),
            Self::KeyNotEquals(key, expected) => !value(key).is_some_and(|v| same(v, expected)),
        }
    }
}

/// JSON equality as `SQLite` compares extracted scalars: a boolean is the integer `0` or `1`,
/// and an integer equals a real only when the real holds exactly that integer.
fn same(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
    let integer = |v: &Value| match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64(),
        _ => None,
    };
    let real = |v: &Value| match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    };
    match (integer(a), integer(b)) {
        (Some(x), Some(y)) => x == y,
        (Some(i), None) => real(b).is_some_and(|r| holds_exactly(r, i)),
        (None, Some(i)) => real(a).is_some_and(|r| holds_exactly(r, i)),
        #[expect(clippy::float_cmp, reason = "SQL compares two JSON reals exactly")]
        (None, None) => match (real(a), real(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
    }
}

/// Whether the real `r` is exactly the integer `i`, with no rounding of either.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the range and fraction checks make the cast exact"
)]
fn holds_exactly(r: f64, i: i64) -> bool {
    // 2^63 is exact as an f64; every integral real in [-2^63, 2^63) is an i64.
    const BOUND: f64 = 9_223_372_036_854_775_808.0;
    r.fract() == 0.0 && (-BOUND..BOUND).contains(&r) && r as i64 == i
}
