//! Embedding backend runtime wiring.
//!
//! [`EmbeddingBackend`] wraps an [`EmbeddingProfile`] with per-instance
//! runtime state (`max_len` override, `force_cpu`) and exposes the
//! stable identity string used in cache paths and `EMBEDDER_VERSION`.
//!
//! The profile data model itself — `EmbeddingProfile`, `QueryPolicy`,
//! `LocalLoaderSpec`, `FastembedCpuModel`, `Qwen3Variant`, and the
//! built-in profile registry — lives in [`super::profile`].

use super::error::EmbeddingError;
use super::identity::{EmbeddingIdentity, encode_runtime};
use super::profile::{EmbeddingProfile, FastembedCpuModel, LocalLoaderSpec, QueryPolicy, Qwen3Variant};
use super::remote_spec::{self, RemoteEndpointSpec};
use super::util::arc;

/// Cross-crate embedding runtime boundary.
///
/// Indexing, graph, and server crates use this type when they need a concrete
/// embedding runtime choice, cache identity, or dimension contract. Backend
/// construction and identity parsing remain engine-owned so higher crates do
/// not duplicate runtime-specific policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EmbeddingBackend {
    pub profile: EmbeddingProfile,
    pub runtime: EmbeddingRuntime,
    pub max_len: usize,
    /// Off by default. Set only for CI/benchmark runs. Enabling this
    /// emits a warn! on every construction.
    pub force_cpu: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmbeddingRuntime {
    LocalQwen3CandleCuda,
    LocalFastembedOnnxCpu,
    OpenRouter,
    OpenAiCompatible,
}

impl Default for EmbeddingBackend {
    fn default() -> Self {
        let profile = EmbeddingProfile::parse("local-gpu-small")
            .expect("built-in default embedding profile exists");
        Self::from_profile(profile)
    }
}

impl EmbeddingBackend {
    pub fn from_profile(profile: EmbeddingProfile) -> Self {
        Self {
            runtime: profile.runtime,
            max_len: profile.max_len,
            profile,
            force_cpu: false,
        }
    }

    pub fn from_profile_name(name: &str) -> Result<Self, EmbeddingError> {
        let profile = EmbeddingProfile::parse(name).map_err(EmbeddingError::model_init)?;
        Ok(Self::from_profile(profile))
    }

    pub fn from_qwen3_variant(variant: Qwen3Variant) -> Self {
        let profile = EmbeddingProfile::built_in_profiles()
            .iter()
            .find(|profile| profile.local_loader == Some(LocalLoaderSpec::Qwen3(variant)))
            .cloned()
            .expect("built-in Qwen3 embedding profile exists");
        Self::from_profile(profile)
    }

    pub fn dim(&self) -> usize {
        self.profile.dim
    }

    pub fn model_id(&self) -> &str {
        self.profile.model_id.as_ref()
    }

    /// Declared HuggingFace tokenizer repo id, if any.
    ///
    /// OpenRouter OpenAI embedding profiles leave this unset so callers must
    /// not treat [`Self::model_id`] as a HuggingFace repo (that path 401s).
    pub fn tokenizer_model_id_opt(&self) -> Option<&str> {
        self.profile.tokenizer_model_id.as_deref()
    }

    pub fn model_display_name(&self) -> &str {
        match self.profile.local_loader {
            Some(LocalLoaderSpec::Qwen3(variant)) => variant.display_name(),
            Some(LocalLoaderSpec::FastembedCpu(model)) => model.display_name(),
            None => self.model_id(),
        }
    }

    pub fn qwen3_variant(&self) -> Option<Qwen3Variant> {
        match self.profile.local_loader {
            Some(LocalLoaderSpec::Qwen3(variant)) => Some(variant),
            _ => None,
        }
    }

    pub fn require_qwen3_variant(&self) -> Result<Qwen3Variant, EmbeddingError> {
        self.qwen3_variant().ok_or_else(|| {
            EmbeddingError::model_init(format!(
                "embedding profile `{}` does not use the local Qwen3 runtime",
                self.profile.name()
            ))
        })
    }

    pub fn fastembed_cpu_model(&self) -> Option<FastembedCpuModel> {
        match self.profile.local_loader {
            Some(LocalLoaderSpec::FastembedCpu(model)) => Some(model),
            _ => None,
        }
    }

    pub fn require_fastembed_cpu_model(&self) -> Result<FastembedCpuModel, EmbeddingError> {
        self.fastembed_cpu_model().ok_or_else(|| {
            EmbeddingError::model_init(format!(
                "embedding profile `{}` does not use the fastembed ONNX CPU runtime",
                self.profile.name()
            ))
        })
    }

    pub fn format_query(&self, text: &str) -> String {
        self.profile.query_policy.format_query(text)
    }

    /// Default cosine-similarity cutoff for the `semantic_overlaps`
    /// duplicate-detection audit.
    ///
    /// Cosine-similarity score distributions are model-specific, so a fixed
    /// cutoff is only meaningful relative to the model that produced the
    /// vectors. This derives the default from the active model instead of
    /// leaving a bare literal at the call site; callers may always pass an
    /// explicit threshold to override it.
    pub fn semantic_overlap_threshold(&self) -> f32 {
        if let Some(thresholds) = self.profile.overlap_thresholds {
            return thresholds.baseline();
        }
        match self.profile.local_loader {
            // Qwen3 code-embedding family: instruction-tuned, related code
            // clusters tightly at high cosine similarity.
            Some(LocalLoaderSpec::Qwen3(_)) => 0.85,
            // BGE general-purpose sentence embeddings sit on a lower
            // similarity scale than instruction-tuned code embeddings.
            Some(LocalLoaderSpec::FastembedCpu(_)) => 0.80,
            // API models have no local loader; without explicit
            // `overlap_thresholds` they default to the 0.85 scale.
            None => 0.85,
        }
    }

    #[must_use]
    pub fn is_metered(&self) -> bool {
        self.remote_spec().map_or(
            matches!(
                self.runtime,
                EmbeddingRuntime::OpenRouter | EmbeddingRuntime::OpenAiCompatible
            ),
            RemoteEndpointSpec::is_metered,
        )
    }

    #[must_use]
    pub fn remote_spec(&self) -> Option<&RemoteEndpointSpec> {
        self.profile.remote.as_ref()
    }

    /// The measured `duplicate_pairs` edge threshold of this profile, when the
    /// profile has one.
    pub fn duplicate_pairs_threshold(&self) -> Option<f32> {
        self.profile
            .overlap_thresholds
            .map(|thresholds| thresholds.duplicate())
    }

    /// The measured `families` edge threshold of this profile, when the profile has one.
    pub fn family_threshold(&self) -> Option<f32> {
        self.profile
            .overlap_thresholds
            .map(|thresholds| thresholds.family())
    }

    /// Stable string used in cache paths and EMBEDDER_VERSION.
    pub fn identity(&self) -> String {
        let endpoint = (self.runtime == EmbeddingRuntime::OpenAiCompatible)
            .then(|| self.remote_spec().and_then(|s| s.endpoint.as_ref()))
            .flatten()
            .map(|ep| ep.as_str().to_string());
        EmbeddingIdentity {
            runtime: self.runtime,
            endpoint,
            model_id: self.model_id().to_string(),
            dim: self.dim(),
            max_len: self.max_len,
            query: self.profile.query_policy.encode_tag(),
        }
        .encode()
    }

    /// `identity()` as a response shows it, with one percent-encoding layer. Use `identity()` for
    /// every key and comparison.
    pub fn display_identity(&self) -> String {
        Self::display_identity_of(&self.identity())
    }

    /// The reader form of a stored `identity()` string. A legacy identity stays as it is.
    pub fn display_identity_of(identity: &str) -> String {
        EmbeddingIdentity::decode(identity)
            .map(|identity| identity.display())
            .unwrap_or_else(|_| identity.to_string())
    }

    /// Parse an `identity()` string back into an `EmbeddingBackend`.
    ///
    /// Used to reconcile the embedder recorded in a vector store's
    /// `metadata.json` with the embedder a search-time caller wants.
    pub fn from_identity(s: &str) -> Result<Self, EmbeddingError> {
        if !s.starts_with("emb;") {
            return Err(EmbeddingError::invalid_identity(format!(
                "unsupported legacy or malformed embedding identity `{s}`; \
                 expected `emb;v=2;...` (rebuild the index to replace legacy v1 embeddings)"
            )));
        }

        Self::from_v2_identity(s)
    }

    fn from_v2_identity(s: &str) -> Result<Self, EmbeddingError> {
        let identity = EmbeddingIdentity::decode(s).map_err(EmbeddingError::invalid_identity)?;
        let query_policy =
            QueryPolicy::decode_tag(&identity.query).map_err(EmbeddingError::invalid_identity)?;
        if identity.model_id.trim().is_empty()
            || !(1..=16_384).contains(&identity.dim)
            || identity.max_len == 0
        {
            return Err(EmbeddingError::invalid_identity(format!(
                "invalid model/dim/max_len bounds in `{s}`"
            )));
        }

        match identity.runtime {
            EmbeddingRuntime::OpenRouter | EmbeddingRuntime::OpenAiCompatible => {
                let remote = match identity.endpoint.as_deref() {
                    Some(raw) => Some(RemoteEndpointSpec {
                        endpoint: Some(
                            remote_spec::CanonicalEndpoint::parse(raw, true)
                                .map_err(|e| EmbeddingError::invalid_identity(e.to_string()))?,
                        ),
                        auth: remote_spec::RemoteAuth::None,
                        dimensions: remote_spec::DimensionWirePolicy::Send,
                        encoding_format: None,
                        cost: remote_spec::CostPolicy::Metered,
                    }),
                    None => None,
                };
                let rt = encode_runtime(identity.runtime);
                let chunk_hard_max_tokens = 1024.min(identity.max_len);
                let chunk_target_tokens = 768.min(chunk_hard_max_tokens);
                let profile = EmbeddingProfile {
                    name: arc(&format!("{rt}:{}", identity.model_id)),
                    runtime: identity.runtime,
                    model_id: arc(&identity.model_id),
                    tokenizer_model_id: None,
                    dim: identity.dim,
                    max_len: identity.max_len,
                    query_policy,
                    overlap_thresholds: None,
                    chunk_target_tokens,
                    chunk_hard_max_tokens,
                    local_loader: None,
                    remote,
                };
                Ok(Self::from_profile(profile))
            }
            runtime => {
                let mut profile = EmbeddingProfile::built_in_local_for_identity(
                    runtime,
                    &identity.model_id,
                )
                .ok_or_else(|| {
                    EmbeddingError::invalid_identity(format!(
                        "local embedding identity references unknown built-in model `{}` for runtime {:?}; \
                         rebuild the index for this directory to replace the stale or foreign identity",
                        identity.model_id, runtime
                    ))
                })?;
                if identity.dim != profile.dim {
                    return Err(EmbeddingError::invalid_identity(format!(
                        "dim `{}` does not match built-in profile `{}` (expected {}) in `{}`",
                        identity.dim,
                        profile.name(),
                        profile.dim,
                        s
                    )));
                }
                profile.query_policy = query_policy;
                let mut backend = Self::from_profile(profile);
                backend.max_len = identity.max_len;
                Ok(backend)
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/backend_tests.rs"]
mod tests;
