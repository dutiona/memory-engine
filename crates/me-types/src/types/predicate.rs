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
    /// `KeyPresent` refuses a JSON null, and an absent key passes `KeyNotEquals`.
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
            Self::KeyEquals(key, expected) => value(key) == Some(expected),
            Self::KeyNotEquals(key, expected) => value(key) != Some(expected),
        }
    }
}
