use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{ConflictError, MemoryError, Result};
use crate::types::facts::{FactId, FactType};
use crate::types::provenance::PromotionProvenance;

/// Semantic alias for lineage record identifiers.
pub type LineageId = i64;

/// A high-value observation captured by the intelligence layer.
///
/// Used as input to `crate::traits::InsightStream::record`.
/// The consumer creates `Insight` values during conversations to capture
/// reasoning, decisions, and connections that only the model can make.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Insight {
    /// The insight text to store as a fact.
    pub content: String,
    /// Categorization (typically `Semantic` for insights).
    pub fact_type: FactType,
    /// Optional importance hint in [0.0, 1.0]. Defaults to 0.7 if `None`.
    pub importance: Option<f64>,
    /// Arbitrary JSON metadata (e.g., `{"source": "pre_compaction_flush"}`).
    pub metadata: Option<serde_json::Value>,
    /// Scope path (e.g., `"project/memory-engine"`). `None` → root scope.
    pub scope: Option<String>,
}

// `CycleReport` (delta-based, R7) now lives in `crate::types::cycle_report` and is
// re-exported from the crate root. The old counts-based struct was removed in #49.

/// Per-`FactType` compression configuration for `DreamCycle`.
///
/// Controls what fraction of facts to retain per type and the percentile
/// threshold for promotion candidates.
#[derive(Debug, Clone)]
pub struct DreamCycleConfig {
    /// Fraction of facts to retain per `FactType` (0.0 = compress all, 1.0 = keep all).
    ///
    /// Defaults: Episodic=0.2, Semantic=0.8, Procedural=0.8
    pub compression_ratios: HashMap<FactType, f64>,
    /// Importance percentile threshold for promotion candidates.
    /// Facts above this percentile (within their type) are candidates.
    ///
    /// Default: 0.75 (P75).
    pub promotion_percentile: f64,
}

impl Default for DreamCycleConfig {
    fn default() -> Self {
        let mut ratios = HashMap::new();
        ratios.insert(FactType::Episodic, 0.2);
        ratios.insert(FactType::Semantic, 0.8);
        ratios.insert(FactType::Procedural, 0.8);
        Self {
            compression_ratios: ratios,
            promotion_percentile: 0.75,
        }
    }
}

impl DreamCycleConfig {
    /// Validate configuration parameters.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Conflict` if any ratio or percentile is out of [0, 1].
    pub fn validate(&self) -> crate::error::Result<()> {
        use crate::error::{ConflictError, MemoryError};

        for (ft, &ratio) in &self.compression_ratios {
            if !ratio.is_finite() || !(0.0..=1.0).contains(&ratio) {
                return Err(MemoryError::Conflict(ConflictError::PolicyParameter(
                    format!("compression ratio for {ft:?} must be in [0.0, 1.0], got {ratio}"),
                )));
            }
        }
        if !self.promotion_percentile.is_finite()
            || !(0.0..=1.0).contains(&self.promotion_percentile)
        {
            return Err(MemoryError::Conflict(ConflictError::PolicyParameter(
                format!(
                    "promotion_percentile must be in [0.0, 1.0], got {}",
                    self.promotion_percentile
                ),
            )));
        }
        Ok(())
    }
}

/// Request to promote a fact to wisdom with provenance tracking.
///
/// Carries a precomputed embedding so the engine does not need an
/// `crate::traits::EmbeddingProvider` at promotion time — the `DreamCycle`
/// consumer owns its embedder and computes the embedding before calling
/// `DreamCtx::promote`.
#[derive(Debug, Clone)]
pub struct PromoteRequest {
    /// The promoted fact text.
    pub content: String,
    /// Fact type for the promoted wisdom (typically `Semantic`).
    pub fact_type: FactType,
    /// Precomputed embedding vector.
    pub embedding: Vec<f32>,
    /// The identity of the embedder that computed [`Self::embedding`] (ADR-0015 §3). The
    /// promotion is refused with
    /// [`MemoryError::EmbeddingModelMismatch`](crate::error::MemoryError::EmbeddingModelMismatch)
    /// unless it equals the store's identity.
    pub embedding_fingerprint: EmbeddingFingerprint,
    /// Importance score for the promoted fact, in `[0, 1]`: the promotion is refused with
    /// `Conflict(PolicyParameter)` otherwise.
    pub importance: f64,
    /// Metadata JSON (will have `promotion_provenance` key injected).
    pub metadata: serde_json::Value,
    /// Scope path. `None` → root scope.
    pub scope: Option<String>,
    /// Source fact IDs for the lineage sidecar table.
    pub source_fact_ids: Vec<FactId>,
    /// Provenance envelope (serialized into metadata automatically).
    pub provenance: PromotionProvenance,
}

/// Result of a successful promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionResult {
    /// Database ID of the newly created promoted fact.
    pub fact_id: FactId,
    /// Database ID of the lineage record in the sidecar table.
    pub lineage_id: LineageId,
}

/// Outcome of an atomic background-reconstruction promote (#623 D6).
///
/// Returned by `SchemaManager::promote_space`
/// after the new (`populating`) space's vectors have been copy-swapped into the
/// active serving store (`facts.embedding`) and the registry status flipped — all
/// in one transaction. Internal-only this wave; the operator surface that renders
/// it is #689.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteOutcome {
    /// Facts that took the new space's vector in the copy-swap.
    pub promoted: usize,
    /// Facts left without a vector by the promote, by id (#1081): a fact that had none
    /// (waiting or failed in the deferred-embedding queue, #1021) and that the new space's
    /// provider rejected, or one stored without a vector after the backfill's last pass.
    /// Each keeps its queue row, so the drain embeds it, or `status` shows it failed.
    pub without_vector: Vec<i64>,
    /// The previously-active space, now `deprecated` and retained in `fact_vectors`
    /// for an instant rollback (the inverse copy-swap, #689).
    pub deprecated_space: String,
    /// The now-active embedding identity. Carries the new `dim`, so the different-dim
    /// follow-up (#742) reads it to drive the engine effective-dim transition with no
    /// API change.
    pub new_fingerprint: EmbeddingFingerprint,
    /// Stragglers embedded by the engine's pre-tx catch-up pass (facts ingested after
    /// their backfill cursor passed). `0` from the storage port's perspective — the
    /// engine orchestration sets this; reserved for the live-write race work (#625).
    pub stragglers_caught: usize,
    /// The active vectors all changed, so a live in-process vector index (HNSW) must
    /// rebuild. Always `true` for a promote — even same-dim, the vectors are new. The
    /// engine acts on this by calling
    /// `SearchIndex::rebuild_vector_index`
    /// on the **same-dim** path (#624); a **different-dim** promote rebuilds on the
    /// required reopen (#742). This flag is the operator-facing signal (#689) that the
    /// active vectors changed — **not** an assertion that the index is currently stale.
    pub rebuild_index: bool,
}

/// Identity of the embedding model that produced a stored vector.
///
/// The canonical **identity tuple** shared across the Memory and Knowledge layers
/// (see ADR 0015, `docs/design/adr/0015-cross-layer-embedding-identity-policy.md`).
///
/// An embedding is only meaningful within the vector space of the exact model that
/// produced it. Vector *dimension* alone is insufficient identity — two different
/// models can share a dimension and silently corrupt retrieval. This tuple is the
/// full identity; mismatch detection (issue #614) compares two fingerprints with
/// [`PartialEq`]/[`Eq`].
///
/// # Cross-layer parity contract
///
/// The field **names** (`model`, `provider`, `dim`, `matryoshka_base_dim`,
/// `element_type`, and the served artifact's `artifact_sha256`, `pooling`,
/// `normalization`, `max_input_tokens`) are **normative** and shared verbatim with the
/// `knowledge-base` repository's `embed_spaces` registry. Do not rename without updating
/// ADR 0015 in both repos. `model` and `artifact_sha256` are operator-declared, never
/// probed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EmbeddingFingerprint {
    /// Model identity slug, e.g. `"Qwen/Qwen3-Embedding-0.6B"`. Operator-declared.
    pub model: String,
    /// Serving backend, e.g. `"tei"`, `"ollama"`, `"openai"`.
    pub provider: String,
    /// Stored vector dimension (post-truncation). Literal field name `dim` per ADR 0015.
    pub dim: usize,
    /// Native model dimension before Matryoshka (MRL) truncation; `None` if untruncated.
    pub matryoshka_base_dim: Option<usize>,
    /// Vector element storage type: `"float32"` today (reserved: `"int8"`).
    pub element_type: String,
    /// The served artifact (ADR 0015 §1), or `None` for a store recorded without one. An
    /// absent artifact equals only another absent one. Omitted from JSON when absent, so
    /// unserved identities keep their five-key form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served: Option<ServedArtifact>,
}

impl EmbeddingFingerprint {
    /// The default vector element type (`"float32"`).
    pub const ELEMENT_F32: &'static str = "float32";

    /// Construct a fingerprint for an untruncated `float32` embedding space.
    ///
    /// Sets `matryoshka_base_dim` to `None` and `element_type` to
    /// [`ELEMENT_F32`](Self::ELEMENT_F32).
    #[must_use]
    pub fn new(model: impl Into<String>, provider: impl Into<String>, dim: usize) -> Self {
        Self {
            model: model.into(),
            provider: provider.into(),
            dim,
            matryoshka_base_dim: None,
            element_type: Self::ELEMENT_F32.to_string(),
            served: None,
        }
    }

    /// Attach a served artifact (ADR 0015 §1) to this identity.
    ///
    /// # Examples
    ///
    /// ```
    /// use me_types::types::{EmbeddingFingerprint, ServedArtifact};
    ///
    /// let served = ServedArtifact::from_parts(
    ///     Some("06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439".into()),
    ///     Some("last".into()),
    ///     Some("l2".into()),
    ///     Some(2048),
    /// )
    /// .unwrap()
    /// .unwrap();
    /// let fp = EmbeddingFingerprint::new("Qwen/Qwen3-Embedding-0.6B", "llama.cpp", 1024)
    ///     .with_served(served);
    /// assert!(fp.served.is_some());
    /// ```
    #[must_use]
    pub fn with_served(mut self, served: ServedArtifact) -> Self {
        self.served = Some(served);
        self
    }

    /// Reject a `candidate` that differs from this recorded identity (ADR 0015 §3, #614).
    ///
    /// Equality is field by field over the whole tuple, the served artifact included; an
    /// absent artifact equals only another absent one. `self` is the store's recorded identity.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::EmbeddingModelMismatch`] when any field differs.
    ///
    /// # Examples
    ///
    /// ```
    /// use me_types::types::EmbeddingFingerprint;
    ///
    /// let stored = EmbeddingFingerprint::new("m", "p", 8);
    /// assert!(stored.ensure_matches(&stored.clone()).is_ok());
    /// assert!(stored.ensure_matches(&EmbeddingFingerprint::new("m", "p", 4)).is_err());
    /// ```
    pub fn ensure_matches(&self, candidate: &Self) -> Result<()> {
        if self == candidate {
            return Ok(());
        }
        Err(MemoryError::EmbeddingModelMismatch {
            expected: Box::new(self.clone()),
            actual: Box::new(candidate.clone()),
        })
    }

    /// The whole identity as one stable name (#1339): the SHA-256 of its JSON, in lowercase hex.
    /// Two fingerprints share it exactly when [`ensure_matches`](Self::ensure_matches) accepts
    /// them, so a row stamped with it says which model made its vector, whatever the space is
    /// called.
    ///
    /// ```
    /// use me_types::types::EmbeddingFingerprint;
    ///
    /// let a = EmbeddingFingerprint::new("m", "p", 8);
    /// assert_eq!(a.digest(), a.clone().digest());
    /// assert_ne!(a.digest(), EmbeddingFingerprint::new("m", "p", 4).digest());
    /// assert_eq!(a.digest().len(), 64);
    /// ```
    #[must_use]
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        use std::fmt::Write as _;
        // Serializing a struct of strings, integers and options cannot fail.
        let json = serde_json::to_vec(self).unwrap_or_default();
        Sha256::digest(&json)
            .iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }

    /// Construct a fingerprint for a Matryoshka-truncated `float32` embedding space,
    /// recording the native `base_dim` the model emits before truncation to `dim`.
    #[must_use]
    pub fn with_matryoshka(
        model: impl Into<String>,
        provider: impl Into<String>,
        dim: usize,
        base_dim: usize,
    ) -> Self {
        Self {
            matryoshka_base_dim: Some(base_dim),
            ..Self::new(model, provider, dim)
        }
    }
}

/// What a store records of its embedding, read at any schema version (#1049, #1065).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedEmbedding {
    /// The recorded identity (schema v12 and later); its `dim` is the store's dimension.
    Identity(EmbeddingFingerprint),
    /// A dimension and no identity: a store whose facts all wait for their first vector
    /// (#1021), or a store from before schema v12.
    Dimension(usize),
    /// Nothing recorded: a store that never stored a fact, or a file with no `config` table.
    Nothing,
}

impl RecordedEmbedding {
    /// The recorded dimension: the identity's, or the bare one.
    ///
    /// # Examples
    ///
    /// ```
    /// use me_types::types::{EmbeddingFingerprint, RecordedEmbedding};
    ///
    /// let fp = EmbeddingFingerprint::new("m", "p", 8);
    /// assert_eq!(RecordedEmbedding::Identity(fp).dim(), Some(8));
    /// assert_eq!(RecordedEmbedding::Dimension(4).dim(), Some(4));
    /// assert_eq!(RecordedEmbedding::Nothing.dim(), None);
    /// ```
    #[must_use]
    pub const fn dim(&self) -> Option<usize> {
        match self {
            Self::Identity(fp) => Some(fp.dim),
            Self::Dimension(dim) => Some(*dim),
            Self::Nothing => None,
        }
    }

    /// The recorded identity, if any.
    ///
    /// # Examples
    ///
    /// ```
    /// use me_types::types::RecordedEmbedding;
    ///
    /// assert!(RecordedEmbedding::Dimension(4).identity().is_none());
    /// ```
    #[must_use]
    pub const fn identity(&self) -> Option<&EmbeddingFingerprint> {
        match self {
            Self::Identity(fp) => Some(fp),
            Self::Dimension(_) | Self::Nothing => None,
        }
    }
}

/// The **served artifact** of an embedding identity (ADR 0015 §1).
///
/// It is what the serving backend does to a model beyond its slug. The same slug served
/// from another file (quantization), with another pooling or normalization, or with another
/// input limit gives other vectors.
///
/// All four fields or none: a sub-struct makes a half-declared artifact unrepresentable.
/// Build one from operator configuration through [`from_parts`](Self::from_parts), the
/// single validating boundary; decoders of a stored identity construct it directly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServedArtifact {
    /// SHA-256 of the single model file the provider serves (for llama.cpp, the GGUF), as
    /// 64 lowercase hex digits. Operator-declared; never hashed at runtime.
    pub artifact_sha256: String,
    /// Pooling the server applies, e.g. `"last"`.
    pub pooling: String,
    /// Normalization of each output vector, e.g. `"l2"`.
    pub normalization: String,
    /// Maximum input length, in tokens, the server embeds.
    pub max_input_tokens: usize,
}

impl ServedArtifact {
    /// Validate an operator's declaration: all four parts or none.
    ///
    /// Returns `Ok(None)` when every part is absent and `Ok(Some(_))` when every part is
    /// present and valid: `artifact_sha256` is exactly 64 lowercase hex digits (copies are
    /// compared byte for byte across repositories, so case matters), `pooling` and
    /// `normalization` are non-empty, and `max_input_tokens` is at least 1.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Conflict`] with [`ConflictError::PolicyParameter`] naming the missing
    /// fields of a partial declaration, or the invalid value.
    ///
    /// # Examples
    ///
    /// ```
    /// use me_types::types::ServedArtifact;
    ///
    /// assert!(ServedArtifact::from_parts(None, None, None, None).unwrap().is_none());
    /// assert!(ServedArtifact::from_parts(None, Some("last".into()), None, None).is_err());
    /// ```
    pub fn from_parts(
        artifact_sha256: Option<String>,
        pooling: Option<String>,
        normalization: Option<String>,
        max_input_tokens: Option<usize>,
    ) -> Result<Option<Self>> {
        let invalid = |msg: String| MemoryError::Conflict(ConflictError::PolicyParameter(msg));
        match (artifact_sha256, pooling, normalization, max_input_tokens) {
            (None, None, None, None) => Ok(None),
            (Some(artifact_sha256), Some(pooling), Some(normalization), Some(max_input_tokens)) => {
                if artifact_sha256.len() != 64
                    || !artifact_sha256
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(invalid(format!(
                        "served artifact: artifact_sha256 must be 64 lowercase hex digits, got {artifact_sha256:?}"
                    )));
                }
                if pooling.is_empty() || normalization.is_empty() {
                    return Err(invalid(
                        "served artifact: pooling and normalization must be non-empty".into(),
                    ));
                }
                if max_input_tokens == 0 {
                    return Err(invalid(
                        "served artifact: max_input_tokens must be at least 1".into(),
                    ));
                }
                Ok(Some(Self {
                    artifact_sha256,
                    pooling,
                    normalization,
                    max_input_tokens,
                }))
            }
            (sha, pooling, normalization, tokens) => {
                let missing: Vec<&str> = [
                    ("artifact_sha256", sha.is_none()),
                    ("pooling", pooling.is_none()),
                    ("normalization", normalization.is_none()),
                    ("max_input_tokens", tokens.is_none()),
                ]
                .into_iter()
                .filter_map(|(name, absent)| absent.then_some(name))
                .collect();
                Err(invalid(format!(
                    "served artifact is all four fields or none; missing: {}",
                    missing.join(", ")
                )))
            }
        }
    }
}

/// Lifecycle status of an embedding space in the registry (#622).
///
/// Mirrors the Knowledge layer's `embed_spaces.status` enum. Exactly one space is
/// [`Active`](SpaceStatus::Active) at any time — a structural invariant the owning
/// backend enforces (e.g. `SQLite`'s `idx_embedding_spaces_one_active` partial unique
/// index; PG's `idx_embedding_spaces_one_active` mirrors it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpaceStatus {
    /// The live space. Reads and writes target it. Exactly one exists.
    Active,
    /// A shadow space being backfilled (#623). Not yet readable; never returned by the
    /// single-active facade.
    Populating,
    /// A retired space kept for rollback/audit (#689). Not read.
    Deprecated,
}

impl SpaceStatus {
    /// On-disk TEXT spelling. MUST match the owning backend's `CHECK(status IN …)` list.
    #[must_use]
    pub const fn as_sql(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Populating => "populating",
            Self::Deprecated => "deprecated",
        }
    }

    /// Parse the on-disk TEXT spelling. A value outside the `CHECK` list is corrupt DB
    /// state — a hard error, never a silent default.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Migration(MigrationError::Incompatible)` for any unrecognized
    /// status string.
    pub fn from_sql(s: &str) -> crate::error::Result<Self> {
        use crate::error::MigrationError;

        match s {
            "active" => Ok(Self::Active),
            "populating" => Ok(Self::Populating),
            "deprecated" => Ok(Self::Deprecated),
            other => Err(MigrationError::Incompatible(format!(
                "corrupt embedding_spaces.status: {other:?}"
            ))
            .into()),
        }
    }
}

/// One row of the embedding-space registry (#622).
///
/// Wraps the canonical [`EmbeddingFingerprint`] identity tuple (by composition, so the
/// #614 full-tuple `Eq` contract and the normative serde key-set are preserved) with the
/// layer-internal lifecycle fields. The Memory layer records exactly one `Active` row
/// named [`DEFAULT_NAME`](EmbeddingSpace::DEFAULT_NAME).
///
/// Relocated from `me-backend-sqlite` (Wave 2 #816 / S2, sub-PR 3): a pure DTO with no
/// backend coupling (plain `derive`s only), needed by both `me-backend-sqlite` (the
/// `&Connection` row accessors in `store::embedding_spaces`) and `me-backend-postgres`
/// (its `SchemaManager` fingerprint methods), so it belongs at the L0 layer both depend
/// on rather than in either backend leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingSpace {
    /// Unique space identifier (PK). The degenerate single space is `DEFAULT_NAME`.
    pub name: String,
    /// The canonical identity tuple — the cross-layer-parity fields (ADR 0015).
    pub fingerprint: EmbeddingFingerprint,
    /// Lifecycle status.
    pub status: SpaceStatus,
}

impl EmbeddingSpace {
    /// Name of the degenerate single space created by the v12→v13 migration and by the
    /// first embedding write on a fresh DB.
    pub const DEFAULT_NAME: &'static str = "default";

    /// The degenerate single `active` space carrying `fingerprint`.
    ///
    /// Behind `test-util` (not bare `cfg(test)`): every call site is a downstream
    /// crate's own test module (e.g. `me-backend-sqlite`'s store/inspect tests), and a
    /// cross-crate `#[cfg(test)]` does not reach across the crate boundary — only a
    /// Cargo feature does.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn default_active(fingerprint: EmbeddingFingerprint) -> Self {
        Self {
            name: Self::DEFAULT_NAME.to_string(),
            fingerprint,
            status: SpaceStatus::Active,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Phase 5a type tests ---

    #[test]
    fn dream_cycle_config_default_has_expected_ratios() {
        let cfg = DreamCycleConfig::default();
        assert!(
            (cfg.compression_ratios[&FactType::Episodic] - 0.2).abs() < f64::EPSILON,
            "Episodic should be 0.2"
        );
        assert!(
            (cfg.compression_ratios[&FactType::Semantic] - 0.8).abs() < f64::EPSILON,
            "Semantic should be 0.8"
        );
        assert!(
            (cfg.compression_ratios[&FactType::Procedural] - 0.8).abs() < f64::EPSILON,
            "Procedural should be 0.8"
        );
        assert!(
            (cfg.promotion_percentile - 0.75).abs() < f64::EPSILON,
            "promotion_percentile should be 0.75"
        );
    }

    #[test]
    fn dream_cycle_config_validate_ok() {
        DreamCycleConfig::default().validate().unwrap();
    }

    #[test]
    fn dream_cycle_config_validate_rejects_ratio_above_one() {
        let mut cfg = DreamCycleConfig::default();
        cfg.compression_ratios.insert(FactType::Episodic, 1.5);
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("Episodic"), "error: {err}");
    }

    #[test]
    fn dream_cycle_config_validate_rejects_negative_ratio() {
        let mut cfg = DreamCycleConfig::default();
        cfg.compression_ratios.insert(FactType::Semantic, -0.1);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn dream_cycle_config_validate_rejects_nan_ratio() {
        let mut cfg = DreamCycleConfig::default();
        cfg.compression_ratios
            .insert(FactType::Procedural, f64::NAN);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn dream_cycle_config_validate_rejects_bad_percentile() {
        let cfg = DreamCycleConfig {
            promotion_percentile: 1.5,
            ..DreamCycleConfig::default()
        };
        assert!(cfg.validate().is_err());

        let cfg = DreamCycleConfig {
            promotion_percentile: -0.1,
            ..DreamCycleConfig::default()
        };
        assert!(cfg.validate().is_err());

        let cfg = DreamCycleConfig {
            promotion_percentile: f64::NAN,
            ..DreamCycleConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn dream_cycle_config_validate_accepts_boundaries() {
        let cfg = DreamCycleConfig {
            promotion_percentile: 0.0,
            ..DreamCycleConfig::default()
        };
        cfg.validate().unwrap();

        let cfg = DreamCycleConfig {
            promotion_percentile: 1.0,
            ..DreamCycleConfig::default()
        };
        cfg.validate().unwrap();
    }

    #[test]
    fn insight_serde_round_trip() {
        let insight = Insight {
            content: "User prefers terse responses".into(),
            fact_type: FactType::Semantic,
            importance: Some(0.8),
            metadata: Some(serde_json::json!({"source": "model_observation"})),
            scope: Some("project/demo".into()),
        };
        let json = serde_json::to_string(&insight).unwrap();
        let back: Insight = serde_json::from_str(&json).unwrap();
        assert_eq!(insight, back);
    }

    #[test]
    fn insight_serde_with_none_fields() {
        let insight = Insight {
            content: "test".into(),
            fact_type: FactType::Episodic,
            importance: None,
            metadata: None,
            scope: None,
        };
        let json = serde_json::to_string(&insight).unwrap();
        let back: Insight = serde_json::from_str(&json).unwrap();
        assert_eq!(insight, back);
    }

    // `CycleReport` serde round-trip moved to `engine::cycle::report` tests (#49).

    // --- EmbeddingFingerprint (#612) ---

    #[test]
    fn fingerprint_new_sets_float32_untruncated_defaults() {
        let fp = EmbeddingFingerprint::new("m", "p", 768);
        assert_eq!(fp.model, "m");
        assert_eq!(fp.provider, "p");
        assert_eq!(fp.dim, 768);
        assert_eq!(fp.matryoshka_base_dim, None);
        assert_eq!(fp.element_type, EmbeddingFingerprint::ELEMENT_F32);
        assert_eq!(fp.element_type, "float32");
    }

    #[test]
    fn fingerprint_with_matryoshka_records_base_dim() {
        let fp = EmbeddingFingerprint::with_matryoshka("qwen", "tei", 512, 1024);
        assert_eq!(fp.dim, 512);
        assert_eq!(fp.matryoshka_base_dim, Some(1024));
        assert_eq!(fp.element_type, "float32");
    }

    #[test]
    fn fingerprint_eq_requires_every_field() {
        // Equality is the #614 mismatch contract: any differing field => incompatible.
        let base = EmbeddingFingerprint::new("m", "p", 768);
        assert_eq!(base, EmbeddingFingerprint::new("m", "p", 768));
        assert_ne!(base, EmbeddingFingerprint::new("other", "p", 768));
        assert_ne!(base, EmbeddingFingerprint::new("m", "other", 768));
        assert_ne!(base, EmbeddingFingerprint::new("m", "p", 384));
        assert_ne!(
            base,
            EmbeddingFingerprint::with_matryoshka("m", "p", 768, 1024)
        );
        let mut int8 = EmbeddingFingerprint::new("m", "p", 768);
        int8.element_type = "int8".to_string();
        assert_ne!(base, int8);
    }

    #[test]
    fn fingerprint_hash_consistent_with_eq() {
        let mut set = std::collections::HashSet::new();
        set.insert(EmbeddingFingerprint::new("m", "p", 768));
        assert!(set.contains(&EmbeddingFingerprint::new("m", "p", 768)));
        assert!(!set.contains(&EmbeddingFingerprint::new("m", "p", 384)));
    }

    #[test]
    fn fingerprint_serde_pins_adr0015_key_set() {
        // The JSON key set is the normative ME<->KB parity contract (ADR 0015):
        // a field rename MUST break this test.
        let fp = EmbeddingFingerprint::with_matryoshka("qwen", "tei", 512, 1024);
        let v = serde_json::to_value(&fp).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "dim",
                "element_type",
                "matryoshka_base_dim",
                "model",
                "provider"
            ]
        );
        let back: EmbeddingFingerprint = serde_json::from_value(v).unwrap();
        assert_eq!(fp, back);
    }

    const SHA: &str = "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439";

    fn served() -> ServedArtifact {
        ServedArtifact {
            artifact_sha256: SHA.into(),
            pooling: "last".into(),
            normalization: "l2".into(),
            max_input_tokens: 2048,
        }
    }

    #[test]
    fn served_artifact_is_compared_field_by_field() {
        let plain = EmbeddingFingerprint::new("m", "p", 768);
        let pinned = plain.clone().with_served(served());
        assert_ne!(plain, pinned, "absent never equals declared");
        assert_eq!(pinned, plain.clone().with_served(served()));
        let mutations: [fn(&mut ServedArtifact); 4] = [
            |s| s.artifact_sha256 = "0".repeat(64),
            |s| s.pooling = "mean".into(),
            |s| s.normalization = "none".into(),
            |s| s.max_input_tokens = 8192,
        ];
        for mutate in mutations {
            let mut other = served();
            mutate(&mut other);
            assert_ne!(pinned, plain.clone().with_served(other));
        }
    }

    #[test]
    fn unserved_fingerprint_keeps_the_five_key_json_and_reads_legacy_json() {
        let plain = EmbeddingFingerprint::new("m", "p", 8);
        let v = serde_json::to_value(&plain).unwrap();
        assert_eq!(
            v.as_object().unwrap().len(),
            5,
            "no `served` key when absent: {v}"
        );
        let legacy = r#"{"model":"m","provider":"p","dim":8,"matryoshka_base_dim":null,"element_type":"float32"}"#;
        let back: EmbeddingFingerprint = serde_json::from_str(legacy).unwrap();
        assert_eq!(back, plain);
        assert!(back.served.is_none());
    }

    #[test]
    fn served_fingerprint_nests_its_artifact_under_served() {
        let pinned = EmbeddingFingerprint::new("m", "p", 8).with_served(served());
        let v = serde_json::to_value(&pinned).unwrap();
        let mut keys: Vec<&str> = v["served"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "artifact_sha256",
                "max_input_tokens",
                "normalization",
                "pooling"
            ]
        );
        let back: EmbeddingFingerprint = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(back, pinned);
        let mut unknown = v;
        unknown["served"]["extra"] = serde_json::json!(1);
        assert!(serde_json::from_value::<EmbeddingFingerprint>(unknown).is_err());
    }

    #[test]
    fn space_snapshot_round_trips_a_served_fingerprint_through_flatten() {
        let snapshot = crate::types::inspect::EmbeddingSpaceSnapshot {
            name: "default".into(),
            status: "active".into(),
            fingerprint: EmbeddingFingerprint::new("m", "p", 8).with_served(served()),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let back: crate::types::inspect::EmbeddingSpaceSnapshot =
            serde_json::from_str(&json).unwrap();
        assert_eq!(back.fingerprint, snapshot.fingerprint);
    }

    #[test]
    fn from_parts_requires_all_four_or_none() {
        assert_eq!(
            ServedArtifact::from_parts(None, None, None, None).unwrap(),
            None
        );
        let all = ServedArtifact::from_parts(
            Some(SHA.into()),
            Some("last".into()),
            Some("l2".into()),
            Some(2048),
        )
        .unwrap();
        assert_eq!(all, Some(served()));
        let err = ServedArtifact::from_parts(Some(SHA.into()), None, None, None)
            .unwrap_err()
            .to_string();
        for field in ["pooling", "normalization", "max_input_tokens"] {
            assert!(err.contains(field), "{err}");
        }
        assert!(matches!(
            ServedArtifact::from_parts(Some(SHA.into()), None, None, None),
            Err(crate::error::MemoryError::Conflict(
                crate::error::ConflictError::PolicyParameter(_)
            ))
        ));
    }

    #[test]
    fn from_parts_validates_its_values() {
        let build = |sha: &str, tokens: usize| {
            ServedArtifact::from_parts(
                Some(sha.into()),
                Some("last".into()),
                Some("l2".into()),
                Some(tokens),
            )
        };
        assert!(build(&SHA.to_uppercase(), 2048).is_err(), "uppercase hex");
        assert!(build(&SHA[..63], 2048).is_err(), "63 digits");
        assert!(build(&format!("{}g", &SHA[..63]), 2048).is_err(), "non-hex");
        assert!(build(SHA, 0).is_err(), "zero tokens");
        let empty = ServedArtifact::from_parts(
            Some(SHA.into()),
            Some(String::new()),
            Some("l2".into()),
            Some(2048),
        );
        assert!(empty.is_err(), "empty pooling");
    }

    #[test]
    fn ensure_matches_is_field_by_field() {
        let stored = EmbeddingFingerprint::new("m", "p", 8);
        stored
            .ensure_matches(&stored.clone())
            .expect("equal identities match");
        let served = ServedArtifact::from_parts(
            Some("a".repeat(64)),
            Some("last".into()),
            Some("l2".into()),
            Some(2048),
        )
        .unwrap()
        .unwrap();
        let mut element = stored.clone();
        element.element_type = "int8".into();
        for candidate in [
            EmbeddingFingerprint::new("other", "p", 8),
            EmbeddingFingerprint::new("m", "other", 8),
            EmbeddingFingerprint::new("m", "p", 4),
            EmbeddingFingerprint::with_matryoshka("m", "p", 8, 16),
            element,
            stored.clone().with_served(served),
        ] {
            match stored.ensure_matches(&candidate) {
                Err(MemoryError::EmbeddingModelMismatch { expected, actual }) => {
                    assert_eq!(*expected, stored);
                    assert_eq!(*actual, candidate);
                }
                other => panic!("{candidate:?} must mismatch, got {other:?}"),
            }
        }
    }
}
