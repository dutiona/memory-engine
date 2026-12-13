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
