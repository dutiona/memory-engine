//! A verbatim copy of the MCP recall tool's query terms (`crates/memory-engine-mcp/src/tools/recall.rs`).
//!
//! The eval binary belongs to the facade crate, which cannot depend on the MCP server crate, and `recall` is
//! crate-private there. The parity test `tools::tests::eval_copy_of_fts_terms_matches_recall` in the MCP crate
//! includes this file and fails when the copy drifts from recall's.

/// The distinct words of a text, lowercased: each maximal run of alphanumerics, repeats dropped.
/// Full-text search splits on the same unit, so a memory's word count is the number of terms it adds
/// to a query.
pub fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    let mut seen = std::collections::HashSet::new();
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .filter(move |w| seen.insert(w.clone()))
}

/// The query's words for FTS5: each word quoted and OR-ed (bm25 ranks them). A raw question is
/// FTS5 syntax, and a syntax error reads as no result. This puts FTS5's phrase syntax above the
/// storage port; the server is SQLite-only.
pub fn fts_terms(query: &str) -> Option<String> {
    let terms: Vec<String> = words(query).map(|w| format!("\"{w}\"")).collect();
    (!terms.is_empty()).then(|| terms.join(" OR "))
}
