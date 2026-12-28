//! Consolidation delegate for [`MemoryEngine`].
//!
//! Extracted into the [`me_consolidate`] crate (Wave 2 #816 / S4, sub-PR 4 — the final
//! S4 sub-PR, closes #940). `MemoryEngine::consolidate` resolves this engine's
//! `MemoryCtx` + in-memory graph, then delegates to `me_consolidate::consolidate`.
//! The delegate stays a one-line forward with no pre-flight of its own; the primitive
//! self-gates — `ctx.ensure_open()?` then `ctx.ensure_writable()?` (#972), so a read-only
//! engine fails fast with `ReadOnly` before phase 1's read, not late at the below-seam
//! `try_write()`. See `me_consolidate::consolidate`'s own doc.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::Result;
use crate::traits::{
    ConsolidationConfig, ConsolidationStats, EmbeddingProvider, SummarizableContent,
    SummaryGenerator,
};
use crate::types::FactId;

use super::MemoryEngine;

impl MemoryEngine {
    /// Run three-pass consolidation: local dedup, cluster fusion, global integration.
    ///
    /// `generator` produces the summary text for each cluster and the global pass;
    /// `embedder` projects that text into the fact vector space (issue #116 — embedding
    /// is no longer duplicated on the `SummaryGenerator` trait).
    ///
    /// # Lock discipline (#409)
    ///
    /// Structured as **read → compute → write** so the engine's single write lock is
    /// NOT held across the consumer `summarize`/`embed` calls (unbounded network IO):
    ///
    /// 1. **Read** (brief lock): snapshot the active set + watermark.
    /// 2. **Compute** (no lock): run dedup/cluster/global, including all consumer IO,
    ///    against the snapshot — producing a `ConsolidationPlan` of pure data.
    /// 3. **Write** (brief lock, one transaction): apply the plan atomically, then
    ///    drop the expired facts' edges from the graph.
    ///
    /// Atomicity is preserved (a consumer failure aborts in the compute phase, before any
    /// write; the apply is all-or-nothing), but other engine writers — and, for an
    /// in-memory pool, readers — are no longer starved for the IO duration. Because the
    /// lock is released across the compute phase, a concurrent writer (`prune`, conflict
    /// resolution) may expire a planned-for fact in the gap; the apply phase tolerates
    /// that. This method is **not** designed to be invoked concurrently *with itself* —
    /// the per-phase lock no longer serializes whole runs, so two overlapping runs are a
    /// benign last-writer-wins on derived summaries, not a supported pattern.
    ///
    /// Redaction (#1024): every summary the generator returns is scrubbed before it is embedded or
    /// stored.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::ReadOnly` if the engine was opened read-only. Propagates
    /// errors from any consolidation pass, the `SummaryGenerator`, or the
    /// `EmbeddingProvider`.
    pub async fn consolidate(
        &self,
        generator: Arc<dyn SummaryGenerator>,
        embedder: Arc<dyn EmbeddingProvider>,
        config: &ConsolidationConfig,
    ) -> Result<ConsolidationStats> {
        let scrubbing = Arc::new(ScrubbingSummaries {
            inner: generator,
            denylist: self.literals(&[]).into_owned(),
            found: AtomicU64::new(0),
        });
        let stats = me_consolidate::consolidate(
            self.mem_ctx(),
            &self.graph,
            Arc::clone(&scrubbing) as Arc<dyn SummaryGenerator>,
            embedder,
            config,
        )
        .await?;
        // The summaries are written only when the apply kept them: a concurrent writer that
        // expired a dedup survivor makes it discard them (#409), and then nothing counts.
        if stats.clusters_created + stats.global_summaries > 0 {
            self.tally(scrubbing.found.load(Ordering::Relaxed), 0).await;
        }
        Ok(stats)
    }

    /// List the near pairs of one visibility class, newest memories first: what
    /// [`consolidate`](Self::consolidate) would call duplicates there, and expire. This expires
    /// nothing (ADR-0022 §5 and §6): a memory copied with one number corrected is as near as a
    /// plain duplicate.
    ///
    /// Only `config.dedup_threshold` is used. Pinned memories, those whose validity ended and
    /// those still waiting for their vector are not compared.
    ///
    /// # Errors
    ///
    /// `MemoryError::Conflict` if `config` fails validation, or a storage error.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::{ConsolidationConfig, MemoryEngine};
    ///
    /// let engine = MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    /// let alice = engine.ensure_scope_path("user:alice").await.unwrap();
    /// let class = engine.visibility_class(p, alice).await.unwrap();
    ///
    /// let near = engine.near_pairs(class, &ConsolidationConfig::default()).await.unwrap();
    /// for pair in &near.pairs {
    ///     println!("{} and {}: {:.2}", pair.older, pair.newer, pair.similarity);
    /// }
    /// assert!(near.complete);
    /// # });
    /// ```
    pub async fn near_pairs(
        &self,
        class: crate::types::VisibilityClass,
        config: &ConsolidationConfig,
    ) -> Result<crate::types::consolidation::NearPairs> {
        me_consolidate::near_pairs(self.mem_ctx(), class, config).await
    }

    /// [`near_pairs`](Self::near_pairs) restricted to the pairs with a member in `members` whose
    /// other memory is a member, or one a cycle already processed: what a pass over some memories
    /// of a class has to look at.
    ///
    /// Each member is compared with those memories alone, and no other two are, so the
    /// comparisons grow with the members, not with the Home squared. An id that `near_pairs`
    /// would not compare is in no pair.
    ///
    /// # Errors
    ///
    /// `MemoryError::Conflict` if `config` fails validation, or a storage error.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::{ConsolidationConfig, MemoryEngine};
    ///
    /// let engine = MemoryEngine::builder(4).build().unwrap();
    /// let p = engine.ensure_scope_path("user:alice/project:p").await.unwrap();
    /// let alice = engine.ensure_scope_path("user:alice").await.unwrap();
    /// let class = engine.visibility_class(p, alice).await.unwrap();
    ///
    /// let read = [1, 2];
    /// let near = engine
    ///     .near_pairs_of(class, &ConsolidationConfig::default(), &read)
    ///     .await
    ///     .unwrap();
    /// for pair in &near.pairs {
    ///     assert!(read.contains(&pair.older) || read.contains(&pair.newer));
    /// }
    /// # });
    /// ```
    pub async fn near_pairs_of(
        &self,
        class: crate::types::VisibilityClass,
        config: &ConsolidationConfig,
        members: &[FactId],
    ) -> Result<crate::types::consolidation::NearPairs> {
        me_consolidate::near_pairs_of(self.mem_ctx(), class, config, members).await
    }
}

/// The caller's generator with its summaries scrubbed before consolidation embeds and stores
/// them (#1024): a generator may be an LLM, and nothing it writes is trusted.
struct ScrubbingSummaries {
    inner: Arc<dyn SummaryGenerator>,
    denylist: Vec<String>,
    found: AtomicU64,
}

impl SummaryGenerator for ScrubbingSummaries {
    fn summarize(&self, items: &[SummarizableContent<'_>]) -> Result<String> {
        let (clean, found) =
            crate::redact::scrub_with(&self.inner.summarize(items)?, &self.denylist)?;
        self.found.fetch_add(found, Ordering::Relaxed);
        Ok(clean)
    }
}
