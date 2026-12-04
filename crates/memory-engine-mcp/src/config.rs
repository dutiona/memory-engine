use std::path::PathBuf;

use memory_engine::ServedArtifact;
use memory_engine::error::{ConflictError, MemoryError, Result as EngineResult};
use serde::Deserialize;

/// Top-level MCP server configuration.
///
/// Loaded from TOML file, with CLI args and env vars as overrides.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Engine database configuration.
    pub engine: EngineSection,

    /// Embedding provider configuration (optional — needed for `remember` and vector recall).
    pub embedding: Option<EmbeddingSection>,
}

/// Engine / database configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineSection {
    /// Path to the memory-engine `SQLite` database.
    pub db_path: PathBuf,

    /// Embedding dimension. If omitted, probed from existing database.
    pub embed_dim: Option<usize>,

    /// An existing directory where a schema migration first writes `<db>.v<N>.bak`.
    /// Unset means a migration runs without a backup.
    pub backup_dir: Option<PathBuf>,
}

/// Embedding provider configuration. Its `Debug` redacts `api_key`.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingSection {
    /// OpenAI-compatible embedding endpoint URL (e.g. `http://localhost:11434/v1/embeddings`).
    /// One URL, never split: a comma in it stays in it. Never beside
    /// [`endpoints`](Self::endpoints); with neither, the embedder needs the URL from a flag or
    /// the environment.
    #[serde(default)]
    pub endpoint: Option<String>,

    /// An ordered list of embedding endpoint URLs, tried first to last (see the `# Failover`
    /// section of
    /// [`HttpEmbeddingProvider`](memory_engine_embed::HttpEmbeddingProvider)). Every URL shares
    /// this section's model, key, provider, dimensions and the rest: parity between them is
    /// the operator's declaration. Never beside [`endpoint`](Self::endpoint).
    #[serde(default)]
    pub endpoints: Option<Vec<String>>,

    /// Model name to request (e.g. `nomic-embed-text`).
    pub model: String,

    /// API key (optional — for authenticated endpoints). Never beside `--embed-api-key-file`.
    pub api_key: Option<String>,

    /// Operator-declared serving backend (e.g. `llama.cpp`, `ollama`, `tei`, `openai`). Cannot
    /// be sniffed from the endpoint (Ollama and TEI both speak `/v1/embeddings`); it feeds
    /// the [`EmbeddingFingerprint`](memory_engine::EmbeddingFingerprint) identity, so it
    /// must reflect the real backend. Free-form (like `model`); unrecognized values warn
    /// at startup but are accepted. Defaults to
    /// [`HttpEmbeddingProvider::DEFAULT_PROVIDER`](memory_engine_embed::HttpEmbeddingProvider::DEFAULT_PROVIDER)
    /// for back-compat.
    #[serde(default = "default_provider")]
    pub provider: String,

    /// Expected embedding dimensions. This is the **native** dimension the model emits
    /// and the provider validates raw responses against. With Matryoshka truncation
    /// ([`mrl_dim`](Self::mrl_dim)), the engine stores the *truncated* `mrl_dim` while
    /// this stays the native (pre-truncation) length.
    pub dimensions: usize,

    /// Query-only instruction prefix, applied by the query path (`embed_query`); the
    /// document path (`add_fact`/`embed`) is never prefixed. Absent = ME's pinned instruction
    /// (ADR 0015 §6); `""` = no prefix, for a symmetric model.
    #[serde(default)]
    pub query_instruction: Option<String>,

    /// Optional Matryoshka (MRL) truncation target. When set, each returned vector is
    /// sliced to `mrl_dim` and L2-renormalized. Must equal the engine `embed_dim` (the
    /// engine stores post-truncation vectors) and be `<= dimensions`. `None` = no
    /// truncation (store the native vector).
    #[serde(default)]
    pub mrl_dim: Option<usize>,

    /// HTTP timeout in seconds. Default: 30.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,

    /// Served artifact (ADR 0015 §1): SHA-256 of the model file the provider serves, as 64
    /// lowercase hex digits. The four served keys are all set or all absent.
    #[serde(default)]
    pub artifact_sha256: Option<String>,

    /// Served artifact: the pooling the server applies, e.g. `last`.
    #[serde(default)]
    pub pooling: Option<String>,

    /// Served artifact: the normalization of each output vector, e.g. `l2`.
    #[serde(default)]
    pub normalization: Option<String>,

    /// Served artifact: the maximum input length, in tokens, the server embeds.
    #[serde(default)]
    pub max_input_tokens: Option<usize>,
}

/// The embedder settings that flags and environment variables override, field by field,
/// over `[embedding]`.
///
/// Deliberately no `Debug`: it holds the embedding API key in clear text.
#[derive(clap::Args, Clone, Default)]
pub struct EmbeddingOverrides {
    /// Embedding endpoint URL (OpenAI-compatible): one URL, never split. Never beside
    /// `--embed-urls`.
    #[arg(long = "embed-url", env = "MEMORY_MCP_EMBED_URL")]
    pub url: Option<String>,

    /// Ordered embedding endpoint URLs, comma-separated (spaces around a comma are ignored; a
    /// comma inside a URL is written `%2C`), tried first to last. Never beside `--embed-url`;
    /// it replaces the `[embedding]` URL, whichever spelling that uses, whole.
    #[arg(
        long = "embed-urls",
        env = "MEMORY_MCP_EMBED_URLS",
        value_delimiter = ','
    )]
    pub urls: Vec<String>,

    /// Embedding model name.
    #[arg(long = "embed-model", env = "MEMORY_MCP_EMBED_MODEL")]
    pub model: Option<String>,

    /// Embedding API key (optional, for authenticated endpoints).
    #[arg(
        long = "embed-api-key",
        env = "MEMORY_MCP_EMBED_API_KEY",
        hide_env_values = true
    )]
    pub api_key: Option<String>,

    /// A file holding the embedding API key, with one trailing newline allowed (#1101);
    /// the one key source when set, beside neither `--embed-api-key` nor `api_key`.
    #[arg(long = "embed-api-key-file", env = "MEMORY_MCP_EMBED_API_KEY_FILE")]
    pub api_key_file: Option<PathBuf>,

    /// Embedding serving backend (e.g. `llama.cpp`, `ollama`, `tei`, `openai`) —
    /// operator-declared, feeds the fingerprint. Free-form; unrecognized values warn.
    #[arg(long = "embed-provider", env = "MEMORY_MCP_EMBED_PROVIDER")]
    pub provider: Option<String>,

    /// Query instruction prefix; `''` for a symmetric model (default: ME's pinned one).
    #[arg(
        long = "embed-query-instruction",
        env = "MEMORY_MCP_EMBED_QUERY_INSTRUCTION"
    )]
    pub query_instruction: Option<String>,

    /// Served artifact: SHA-256 of the served model file (64 lowercase hex digits).
    #[arg(
        long = "embed-artifact-sha256",
        env = "MEMORY_MCP_EMBED_ARTIFACT_SHA256"
    )]
    pub artifact_sha256: Option<String>,

    /// Served artifact: pooling, e.g. `last`.
    #[arg(long = "embed-pooling", env = "MEMORY_MCP_EMBED_POOLING")]
    pub pooling: Option<String>,

    /// Served artifact: normalization, e.g. `l2`.
    #[arg(long = "embed-normalization", env = "MEMORY_MCP_EMBED_NORMALIZATION")]
    pub normalization: Option<String>,

    /// Served artifact: maximum input length in tokens.
    #[arg(
        long = "embed-max-input-tokens",
        env = "MEMORY_MCP_EMBED_MAX_INPUT_TOKENS"
    )]
    pub max_input_tokens: Option<usize>,
}

/// The embedder configuration after the CLI-over-TOML merge and its checks, ready to build
/// a provider from.
///
/// Deliberately no `Debug`: it holds the embedding API key in clear text.
#[derive(Clone)]
pub struct ResolvedEmbedding {
    /// Endpoint URL: the first of the list when a list was declared.
    pub endpoint: String,
    /// The URLs tried after `endpoint`, in order: `None` for the single-URL spelling, `Some`
    /// (empty for a one-entry list) for the list spelling, which is validated even at one entry.
    pub fallbacks: Option<Vec<String>>,
    /// Model name, stamped into the fingerprint.
    pub model: String,
    /// API key, if any.
    pub api_key: Option<String>,
    /// Serving backend, stamped into the fingerprint (default `ollama`).
    pub provider: String,
    /// The native dimension the model emits.
    pub native_dim: usize,
    /// The query instruction override; `None` keeps the provider's pinned default.
    pub query_instruction: Option<String>,
    /// The Matryoshka truncation target, equal to the engine dimension when set.
    pub mrl_dim: Option<usize>,
    /// HTTP timeout in seconds.
    pub timeout_secs: u64,
    /// The declared served artifact (ADR 0015 §1), validated.
    pub served: Option<ServedArtifact>,
}

/// Merge the embedder settings — each field from its override, else from `[embedding]` —
/// and check them against the engine dimension, before any store is opened.
///
/// Returns `Ok(None)` when no embedder setting is configured at all. Without an
/// `[embedding]` section the native dimension is `engine_dim`.
///
/// # Errors
///
/// [`MemoryError::Conflict`] (`PolicyParameter`) when the URL is set twice (`--embed-url` beside
/// `--embed-urls`, or `endpoint` beside `endpoints`), when the key is set twice (the key file
/// beside the key, from a flag, the environment or `api_key`), when the key file cannot be
/// read ([`read_api_key_file`](memory_engine_embed::read_api_key_file)), when any embedder
/// setting is given without both a URL and a model, when the served artifact is partial or
/// invalid ([`ServedArtifact::from_parts`]), when `mrl_dim` differs from `engine_dim`, or
/// when, without MRL, the native dimension differs from `engine_dim`.
///
/// # Examples
///
/// ```
/// use memory_engine_mcp::config::{EmbeddingOverrides, resolve_embedding};
///
/// let overrides = EmbeddingOverrides {
///     url: Some("http://127.0.0.1:8080/v1/embeddings".into()),
///     model: Some("Qwen/Qwen3-Embedding-0.6B".into()),
///     provider: Some("llama.cpp".into()),
///     ..EmbeddingOverrides::default()
/// };
/// let resolved = resolve_embedding(&overrides, None, 1024).unwrap().unwrap();
/// assert_eq!(resolved.fallbacks, None); // the single-URL spelling
/// assert_eq!(resolved.native_dim, 1024);
/// assert!(resolved.served.is_none());
/// ```
pub fn resolve_embedding(
    overrides: &EmbeddingOverrides,
    section: Option<&EmbeddingSection>,
    engine_dim: usize,
) -> EngineResult<Option<ResolvedEmbedding>> {
    let invalid = |msg: String| MemoryError::Conflict(ConflictError::PolicyParameter(msg));
    let pick = |cli: &Option<String>, toml: Option<String>| cli.clone().or(toml);
    let (url, fallbacks) = match url_setting(overrides, section)? {
        Some((first, rest)) => (Some(first), rest),
        None => (None, None),
    };
    let model = pick(&overrides.model, section.map(|b| b.model.clone()));
    let api_key = match &overrides.api_key_file {
        Some(file) => {
            let other = if overrides.api_key.is_some() {
                Some("--embed-api-key / MEMORY_MCP_EMBED_API_KEY")
            } else if section.is_some_and(|b| b.api_key.is_some()) {
                Some("api_key in [embedding]")
            } else {
                None
            };
            if let Some(other) = other {
                return Err(invalid(format!(
                    "the embedder key is set twice: --embed-api-key-file / \
                     MEMORY_MCP_EMBED_API_KEY_FILE and {other}; set one"
                )));
            }
            Some(memory_engine_embed::read_api_key_file(file)?)
        }
        None => pick(&overrides.api_key, section.and_then(|b| b.api_key.clone())),
    };
    let provider = pick(&overrides.provider, section.map(|b| b.provider.clone()));
    let query_instruction = pick(
        &overrides.query_instruction,
        section.and_then(|b| b.query_instruction.clone()),
    );
    let served = ServedArtifact::from_parts(
        pick(
            &overrides.artifact_sha256,
            section.and_then(|b| b.artifact_sha256.clone()),
        ),
        pick(&overrides.pooling, section.and_then(|b| b.pooling.clone())),
        pick(
            &overrides.normalization,
            section.and_then(|b| b.normalization.clone()),
        ),
        overrides
            .max_input_tokens
            .or_else(|| section.and_then(|b| b.max_input_tokens)),
    )?;

    let (endpoint, model) = match (url, model) {
        (Some(endpoint), Some(model)) => (endpoint, model),
        (None, None)
            if api_key.is_none()
                && provider.is_none()
                && query_instruction.is_none()
                && served.is_none() =>
        {
            return Ok(None);
        }
        // Anything else would start with no embedder, and so no identity check, while the
        // operator believes one is configured.
        _ => {
            return Err(invalid(
                "the embedder needs both a url (--embed-url / MEMORY_MCP_EMBED_URL, or \
                 --embed-urls / MEMORY_MCP_EMBED_URLS) and a model (--embed-model / MEMORY_MCP_EMBED_MODEL); other embedder settings were \
                 given without them"
                    .into(),
            ));
        }
    };

    // `native_dim` is what the provider validates raw responses against: the configured
    // `dimensions`, or the engine dim on the flag/env-only path with no `[embedding]`.
    let native_dim = section.map_or(engine_dim, |b| b.dimensions);
    let mrl_dim = section.and_then(|b| b.mrl_dim);
    match mrl_dim {
        // The engine stores post-truncation vectors, so the MRL target must equal it.
        Some(target) if target != engine_dim => {
            return Err(invalid(format!(
                "embedding.mrl_dim ({target}) must equal the engine embed_dim ({engine_dim}): \
                 the engine stores post-truncation vectors"
            )));
        }
        None if native_dim != engine_dim => {
            return Err(invalid(format!(
                "embedding.dimensions ({native_dim}) must equal the engine embed_dim \
                 ({engine_dim}) when MRL is disabled (native and stored dimensions are \
                 identical without truncation)"
            )));
        }
        _ => {}
    }

    Ok(Some(ResolvedEmbedding {
        endpoint,
        fallbacks,
        model,
        api_key,
        provider: provider.unwrap_or_else(default_provider),
        native_dim,
        query_instruction,
        mrl_dim,
        timeout_secs: section.map_or_else(default_timeout, |b| b.timeout_secs),
        served,
    }))
}

/// The embedder URL setting: an override, in either spelling, replaces the `[embedding]` one
/// whole. The first URL, and the rest when it is a list (`None` for the single-URL spelling,
/// which is never split). An empty list is no URL.
///
/// # Errors
///
/// The two spellings given at once, in the overrides or in `[embedding]`.
fn url_setting(
    overrides: &EmbeddingOverrides,
    section: Option<&EmbeddingSection>,
) -> EngineResult<Option<(String, Option<Vec<String>>)>> {
    let invalid = |msg: &str| MemoryError::Conflict(ConflictError::PolicyParameter(msg.into()));
    if overrides.url.is_some() && !overrides.urls.is_empty() {
        return Err(invalid(
            "the embedder URL is set twice: --embed-url / MEMORY_MCP_EMBED_URL and \
             --embed-urls / MEMORY_MCP_EMBED_URLS; set one",
        ));
    }
    if section.is_some_and(|b| b.endpoint.is_some() && b.endpoints.is_some()) {
        return Err(invalid(
            "endpoint and endpoints are both set in [embedding]; keep one",
        ));
    }
    let single = |url: &String| Some((url.clone(), None));
    // `empty_is_none`: an override's lone empty value is no URL (`--embed-urls ''`, an empty
    // variable); the same entry in TOML is a bad one, refused by position later.
    let list = |urls: &[String], empty_is_none: bool| {
        let urls: Vec<String> = urls.iter().map(|u| u.trim().to_owned()).collect();
        match urls.as_slice() {
            [] => None,
            [only] if only.is_empty() && empty_is_none => None,
            [first, rest @ ..] => Some((first.clone(), Some(rest.to_vec()))),
        }
    };
    if let Some(url) = &overrides.url {
        return Ok(single(url));
    }
    if !overrides.urls.is_empty() {
        return Ok(list(&overrides.urls, true));
    }
    Ok(
        section.and_then(|section| match (&section.endpoint, &section.endpoints) {
            (Some(url), _) => single(url),
            (None, Some(urls)) => list(urls, false),
            (None, None) => None,
        }),
    )
}

/// Shown in place of a present API key, so `Debug` says whether one is set but never shows it.
const REDACTED: &str = "<redacted>";

impl std::fmt::Debug for EmbeddingSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingSection")
            .field("endpoint", &self.endpoint)
            .field("endpoints", &self.endpoints)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| REDACTED))
            .field("provider", &self.provider)
            .field("dimensions", &self.dimensions)
            .field("query_instruction", &self.query_instruction)
            .field("mrl_dim", &self.mrl_dim)
            .field("timeout_secs", &self.timeout_secs)
            .field("artifact_sha256", &self.artifact_sha256)
            .field("pooling", &self.pooling)
            .field("normalization", &self.normalization)
            .field("max_input_tokens", &self.max_input_tokens)
            .finish()
    }
}

fn default_provider() -> String {
    memory_engine_embed::HttpEmbeddingProvider::DEFAULT_PROVIDER.to_owned()
}

const fn default_timeout() -> u64 {
    30
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_full_config() {
        let toml_str = r#"
[engine]
db_path = "/tmp/test.db"
embed_dim = 384
backup_dir = "/tmp/backups"

[embedding]
endpoint = "http://localhost:11434/v1/embeddings"
model = "nomic-embed-text"
dimensions = 384
"#;
        let config: McpConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.engine.embed_dim, Some(384));
        assert_eq!(
            config.engine.backup_dir,
            Some(PathBuf::from("/tmp/backups"))
        );
        assert!(config.embedding.is_some());
        let emb = config.embedding.unwrap();
        assert_eq!(emb.model, "nomic-embed-text");
        assert_eq!(emb.timeout_secs, 30); // default
    }

    #[test]
    fn deserialize_minimal_config() {
        let toml_str = r#"
[engine]
db_path = "/tmp/test.db"
"#;
        let config: McpConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.engine.embed_dim, None);
        assert!(config.embedding.is_none());
    }

    #[test]
    fn a_summary_section_is_refused() {
        // ADR-0020 §8: the derived jobs are off in the server, so it has no summary
        // generator to configure; a leftover section fails loudly instead of being ignored.
        let toml_str = r#"
[engine]
db_path = "/tmp/test.db"

[summary]
endpoint = "http://localhost:11434/v1/chat/completions"
model = "llama3"
"#;
        let err = toml::from_str::<McpConfig>(toml_str)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field"), "{err}");
    }
}
