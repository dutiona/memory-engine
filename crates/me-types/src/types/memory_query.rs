//! [`MemoryQuery`] — the fluent query-builder DTO.
//!
//! Relocated here from `me-query` (Wave 2 #816 / S4, sub-PR 3a): it is pure data
//! + builder logic (only sibling `me-types` vocabulary — zero
//! `me-query`-internal dependencies), so it belongs beside its sibling search DTOs
//! (`SearchQuery`, `SearchResult`, `QueryResponse`, …) in `types::search` rather
//! than in the L3 retrieval crate. This is the prerequisite that lets the
//! forthcoming `me-archive` crate (an L3 leaf) depend on `MemoryQuery` without
//! creating an illegal L3-to-L3 sibling edge onto `me-query`.
//!
//! Kept as its own module (rather than folded directly into `search.rs`) purely
//! for file-size hygiene; re-exported from [`super::search`] as the single public
//! path `me_types::types::search::MemoryQuery`.

use crate::types::Timestamp;

use crate::types::search::SearchMode;
use crate::types::{FactType, MetadataPredicate, ScopeQuery};

/// Default limit for queries when not explicitly set.
const DEFAULT_LIMIT: usize = 50;

/// Fluent query builder for composing memory extraction queries.
///
/// All filters are optional and combine with AND semantics.
/// An empty query returns all temporally-valid active facts sorted by `importance_score`.
/// Future-dated facts (`t_valid > now`) are excluded by default (scheduling model invariant).
///
/// This is the pure data + builder type; a `MemoryEngine`-driven end-to-end
/// example (constructing an engine, adding a fact, and executing a query against it)
/// lives on the facade's re-export at `memory_engine::MemoryQuery`, where the engine
/// and its consumer traits are in scope.
///
/// # Examples
///
/// ```
/// use me_types::types::search::MemoryQuery;
///
/// let query = MemoryQuery::new()
///     .scope_subtree("user:michael")
///     .limit(20)
///     .pinned_only();
///
/// assert!(query.scope.is_some());
/// assert_eq!(query.limit, Some(20));
/// assert!(query.pinned_only);
/// assert!(!query.has_search()); // no text/embedding set
/// ```
#[derive(Debug, Clone, Default)]
pub struct MemoryQuery {
    /// Scope filter (exact, subtree, ancestors, or inherited).
    pub scope: Option<ScopeQuery>,
    /// Period overlap start (inclusive). Must be set together with `period_end`, and
    /// before it: an empty or reversed period is a validation error.
    pub period_start: Option<Timestamp>,
    /// Period overlap end (exclusive). Must be set together with `period_start`.
    pub period_end: Option<Timestamp>,
    /// Text query for FTS search.
    pub text: Option<String>,
    /// Embedding vector for vector similarity search.
    pub embedding: Option<Vec<f32>>,
    /// Search mode override. When `None`, inferred from `text`/`embedding` presence (D7).
    pub search_mode: Option<SearchMode>,
    /// Filter by fact type (Episodic, Semantic, Procedural).
    pub fact_type: Option<FactType>,
    /// Minimum materialized importance score threshold (filters on `Fact.importance_score`).
    pub min_importance_score: Option<f64>,
    /// Return only pinned (never pruned) facts.
    pub pinned_only: bool,
    /// Maximum number of results. Default: 50.
    pub limit: Option<usize>,
    /// Point-in-time temporal filter (mutually exclusive with `period`).
    pub valid_at: Option<Timestamp>,
    /// Metadata predicates every result must pass (an AND-list), applied on every query path:
    /// both search channels and the store-path listings.
    pub metadata: Vec<MetadataPredicate>,
    /// Run a secondary probe for expired facts matching the FTS5 query.
    /// Adds one SQL COUNT query per execute. Only effective when `text` is set
    /// (vector-only queries have no FTS5 terms to probe — `expired_matches`
    /// will be `None`).
    pub include_expired_probe: bool,
    /// When `true`, brute-force search archived `.pak` files after the normal
    /// search, when its results leave room under the limit. Archived facts follow
    /// the live ones, in their own order. This is a slow fallback — use only when
    /// recalling archived facts is required.
    ///
    /// An archived fact must pass every filter of the query, valid time included: one that
    /// decayed is found now, one that was superseded only at a time when it was valid.
    ///
    /// Requires the `archive` feature.
    #[cfg(feature = "archive")]
    pub include_archives: bool,
}

impl MemoryQuery {
    /// Create a new empty query. All filters default to `None`/`false`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Effective limit, applying the default when not explicitly set.
    #[must_use]
    pub fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT)
    }

    /// Whether this query involves text/vector search (vs. store-only path).
    #[must_use]
    pub const fn has_search(&self) -> bool {
        self.text.is_some() || self.embedding.is_some()
    }

    /// Whether a temporal period filter is set.
    #[must_use]
    pub const fn has_period(&self) -> bool {
        self.period_start.is_some() || self.period_end.is_some()
    }

    // --- Scope ---

    /// Filter to facts at exactly this scope path.
    #[must_use]
    pub fn scope_exact(mut self, path: impl Into<String>) -> Self {
        self.scope = Some(ScopeQuery::Exact(path.into()));
        self
    }

    /// Filter to facts at this scope path and all descendants.
    #[must_use]
    pub fn scope_subtree(mut self, path: impl Into<String>) -> Self {
        self.scope = Some(ScopeQuery::Subtree(path.into()));
        self
    }

    /// Filter to facts at this scope path and all ancestors up to root.
    #[must_use]
    pub fn scope_ancestors(mut self, path: impl Into<String>) -> Self {
        self.scope = Some(ScopeQuery::Ancestors(path.into()));
        self
    }

    /// Filter to facts at ancestors + subtree (full inherited context).
    #[must_use]
    pub fn scope_inherited(mut self, path: impl Into<String>) -> Self {
        self.scope = Some(ScopeQuery::Inherited(path.into()));
        self
    }

    /// Filter to facts at exactly any of these scope paths (see [`ScopeQuery::ExactSet`]).
    #[must_use]
    pub fn scope_exact_set(mut self, paths: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scope = Some(ScopeQuery::ExactSet(
            paths.into_iter().map(Into::into).collect(),
        ));
        self
    }

    // --- Temporal ---

    /// Point-in-time filter (existing `SearchQuery` semantics).
    /// Mutually exclusive with [`period`](Self::period).
    #[must_use]
    pub const fn valid_at(mut self, at: Timestamp) -> Self {
        self.valid_at = Some(at);
        self
    }

    /// Period overlap filter: facts whose `[t_valid, t_invalid)` overlaps `[start, end)`.
    /// Mutually exclusive with [`valid_at`](Self::valid_at). `start` must be before `end`.
    #[must_use]
    pub const fn period(mut self, start: Timestamp, end: Timestamp) -> Self {
        self.period_start = Some(start);
        self.period_end = Some(end);
        self
    }

    // --- Semantic search ---

    /// Set text query for FTS search.
    #[must_use]
    pub fn text(mut self, query: impl Into<String>) -> Self {
        self.text = Some(query.into());
        self
    }

    /// Set embedding vector for vector similarity search.
    #[must_use]
    pub fn embedding(mut self, emb: Vec<f32>) -> Self {
        self.embedding = Some(emb);
        self
    }

    /// Override the inferred search mode.
    /// Returns `MemoryError::Conflict` at execution time if incompatible with `text`/`embedding`.
    #[must_use]
    pub const fn search_mode(mut self, mode: SearchMode) -> Self {
        self.search_mode = Some(mode);
        self
    }

    // --- Fact filters ---

    /// Filter by fact type.
    #[must_use]
    pub const fn fact_type(mut self, ft: FactType) -> Self {
        self.fact_type = Some(ft);
        self
    }

    /// Require every result to pass `predicate`, beside any added before.
    ///
    /// # Examples
    ///
    /// ```
    /// use me_types::types::MetadataPredicate;
    /// use me_types::types::search::MemoryQuery;
    /// use serde_json::json;
    ///
    /// let query = MemoryQuery::new().text("lock file").metadata(MetadataPredicate::KeyNotEquals(
    ///     "capture".into(),
    ///     json!("compaction_summary"),
    /// ));
    /// assert_eq!(query.metadata.len(), 1);
    /// ```
    #[must_use]
    pub fn metadata(mut self, predicate: MetadataPredicate) -> Self {
        self.metadata.push(predicate);
        self
    }

    /// Filter by minimum materialized importance score (not the base importance hint).
    #[must_use]
    pub const fn min_importance_score(mut self, threshold: f64) -> Self {
        self.min_importance_score = Some(threshold);
        self
    }

    /// Return only pinned (never pruned) facts.
    #[must_use]
    pub const fn pinned_only(mut self) -> Self {
        self.pinned_only = true;
        self
    }

    // --- Diagnostics ---

    /// Enable the expired-facts probe for abstention diagnostics.
    ///
    /// When enabled, `execute_query` runs an additional FTS5 COUNT query
    /// against expired facts matching the search terms. Only effective when
    /// `text` is set — vector-only queries produce `expired_matches: None`.
    #[must_use]
    pub const fn include_expired_probe(mut self) -> Self {
        self.include_expired_probe = true;
        self
    }

    /// Enable brute-force archive search as a fallback after the normal search.
    ///
    /// Decompresses all `.pak` files in the archive directory and searches them
    /// with text substring matching and cosine similarity. Slow — use only when
    /// recall of archived facts is required.
    ///
    /// Requires the `archive` feature.
    #[cfg(feature = "archive")]
    #[must_use]
    pub const fn include_archives(mut self) -> Self {
        self.include_archives = true;
        self
    }

    // --- Pagination ---

    /// Set the maximum number of results. Default: 50.
    #[must_use]
    pub const fn limit(mut self, n: usize) -> Self {
        self.limit = Some(n);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- new() / Default ---

    #[test]
    fn new_produces_all_none_defaults() {
        let q = MemoryQuery::new();
        assert!(q.scope.is_none());
        assert!(q.period_start.is_none());
        assert!(q.period_end.is_none());
        assert!(q.text.is_none());
        assert!(q.embedding.is_none());
        assert!(q.search_mode.is_none());
        assert!(q.fact_type.is_none());
        assert!(q.min_importance_score.is_none());
        assert!(!q.pinned_only);
        assert!(q.limit.is_none());
        assert!(q.valid_at.is_none());
        assert!(!q.include_expired_probe);
    }

    #[test]
    fn new_equals_default() {
        let new = MemoryQuery::new();
        let def = MemoryQuery::default();
        // Both should have identical field values
        assert_eq!(format!("{new:?}"), format!("{def:?}"));
    }

    // --- effective_limit ---

    #[test]
    fn effective_limit_returns_default_when_unset() {
        assert_eq!(MemoryQuery::new().effective_limit(), DEFAULT_LIMIT);
    }

    #[test]
    fn effective_limit_returns_set_value() {
        let q = MemoryQuery::new().limit(10);
        assert_eq!(q.effective_limit(), 10);
    }

    #[test]
    fn effective_limit_respects_zero() {
        let q = MemoryQuery::new().limit(0);
        assert_eq!(q.effective_limit(), 0);
    }

    // --- has_search ---

    #[test]
    fn has_search_false_by_default() {
        assert!(!MemoryQuery::new().has_search());
    }

    #[test]
    fn has_search_true_with_text() {
        assert!(MemoryQuery::new().text("hello").has_search());
    }

    #[test]
    fn has_search_true_with_embedding() {
        assert!(MemoryQuery::new().embedding(vec![1.0]).has_search());
    }

    #[test]
    fn has_search_true_with_both() {
        let q = MemoryQuery::new().text("hello").embedding(vec![1.0]);
        assert!(q.has_search());
    }

    // --- has_period ---

    #[test]
    fn has_period_false_by_default() {
        assert!(!MemoryQuery::new().has_period());
    }

    #[test]
    fn has_period_true_with_period() {
        let now = crate::types::Timestamp::now();
        let start = now - crate::types::Duration::hours(1);
        let q = MemoryQuery::new().period(start, now);
        assert!(q.has_period());
        assert_eq!(q.period_start, Some(start));
        assert_eq!(q.period_end, Some(now));
    }

    // --- Scope builders ---

    #[test]
    fn scope_exact_sets_exact_variant() {
        let q = MemoryQuery::new().scope_exact("user:alice");
        assert_eq!(q.scope, Some(ScopeQuery::Exact("user:alice".into())));
    }

    #[test]
    fn scope_subtree_sets_subtree_variant() {
        let q = MemoryQuery::new().scope_subtree("project:demo");
        assert_eq!(q.scope, Some(ScopeQuery::Subtree("project:demo".into())));
    }

    #[test]
    fn scope_ancestors_sets_ancestors_variant() {
        let q = MemoryQuery::new().scope_ancestors("deep/path");
        assert_eq!(q.scope, Some(ScopeQuery::Ancestors("deep/path".into())));
    }

    #[test]
    fn scope_inherited_sets_inherited_variant() {
        let q = MemoryQuery::new().scope_inherited("ctx");
        assert_eq!(q.scope, Some(ScopeQuery::Inherited("ctx".into())));
    }

    #[test]
    fn scope_exact_set_sets_the_exact_set_variant() {
        let q = MemoryQuery::new().scope_exact_set(["unscoped:laptop", "user:alice"]);
        assert_eq!(
            q.scope,
            Some(ScopeQuery::ExactSet(vec![
                "unscoped:laptop".into(),
                "user:alice".into()
            ]))
        );
    }

    #[test]
    fn scope_last_wins() {
        let q = MemoryQuery::new().scope_exact("a").scope_subtree("b");
        assert_eq!(q.scope, Some(ScopeQuery::Subtree("b".into())));
    }

    // --- Temporal builders ---

    #[test]
    fn valid_at_sets_point_in_time() {
        let now = crate::types::Timestamp::now();
        let q = MemoryQuery::new().valid_at(now);
        assert_eq!(q.valid_at, Some(now));
    }

    // --- Fact filter builders ---

    #[test]
    fn fact_type_sets_filter() {
        let q = MemoryQuery::new().fact_type(FactType::Episodic);
        assert_eq!(q.fact_type, Some(FactType::Episodic));
    }

    #[test]
    fn min_importance_score_sets_threshold() {
        let q = MemoryQuery::new().min_importance_score(0.7);
        assert!((q.min_importance_score.unwrap() - 0.7).abs() < f64::EPSILON);
    }

    #[test]
    fn pinned_only_sets_flag() {
        let q = MemoryQuery::new().pinned_only();
        assert!(q.pinned_only);
    }

    #[test]
    fn include_expired_probe_sets_flag() {
        let q = MemoryQuery::new().include_expired_probe();
        assert!(q.include_expired_probe);
    }

    #[test]
    fn search_mode_sets_override() {
        let q = MemoryQuery::new().search_mode(SearchMode::Hybrid);
        assert_eq!(q.search_mode, Some(SearchMode::Hybrid));
    }

    // --- Builder chaining preserves fields ---

    #[test]
    fn chaining_preserves_all_fields() {
        let now = crate::types::Timestamp::now();
        let q = MemoryQuery::new()
            .scope_exact("s")
            .text("hello")
            .embedding(vec![1.0, 2.0])
            .fact_type(FactType::Procedural)
            .min_importance_score(0.5)
            .pinned_only()
            .limit(10)
            .valid_at(now)
            .include_expired_probe()
            .search_mode(SearchMode::Fts);

        assert_eq!(q.scope, Some(ScopeQuery::Exact("s".into())));
        assert_eq!(q.text.as_deref(), Some("hello"));
        assert_eq!(q.embedding, Some(vec![1.0, 2.0]));
        assert_eq!(q.fact_type, Some(FactType::Procedural));
        assert!((q.min_importance_score.unwrap() - 0.5).abs() < f64::EPSILON);
        assert!(q.pinned_only);
        assert_eq!(q.limit, Some(10));
        assert_eq!(q.valid_at, Some(now));
        assert!(q.include_expired_probe);
        assert_eq!(q.search_mode, Some(SearchMode::Fts));
        assert_eq!(q.effective_limit(), 10);
        assert!(q.has_search());
        assert!(!q.has_period());
    }
}
