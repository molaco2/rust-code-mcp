//! Embedding profile data model and the built-in profile registry.
//!
//! Defines [`EmbeddingProfile`] (the static description of an embedding
//! model: runtime, model id, dim, tokenization, query policy) and the
//! enums that name the local loaders and Qwen3 variants. The runtime
//! [`super::backend::EmbeddingBackend`] wraps a profile and adds
//! per-instance state like `force_cpu` and `max_len` overrides.
//!
//! The built-in profile registry lives here as a `LazyLock<Vec<...>>`
//! plus an alias table for legacy profile names.

use super::backend::EmbeddingRuntime;
use super::identity::{percent_decode, percent_encode};
use super::util::arc;
use std::sync::{Arc, LazyLock};

pub(crate) const QWEN3_CODE_QUERY_PREFIX: &str =
    "Instruct: Given a code search query, retrieve relevant code\nQuery: ";
pub(crate) const BGE_SEARCH_QUERY_PREFIX: &str =
    "Represent this sentence for searching relevant passages: ";

/// Engine-owned embedding configuration model.
///
/// Higher crates may select, persist, and pass profiles around, but the
/// profile schema and built-in profile registry live in `rmc_engine` with the
/// embedding runtimes they describe.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EmbeddingProfile {
    pub name: Arc<str>,
    pub runtime: EmbeddingRuntime,
    pub model_id: Arc<str>,
    pub tokenizer_model_id: Option<Arc<str>>,
    pub dim: usize,
    pub max_len: usize,
    pub query_policy: QueryPolicy,
    pub chunk_target_tokens: usize,
    pub chunk_hard_max_tokens: usize,
    pub local_loader: Option<LocalLoaderSpec>,
    /// Semantic-overlap cutoffs measured for this model. `None` keeps the rule of
    /// [`super::backend::EmbeddingBackend::semantic_overlap_threshold`] and the purpose presets.
    /// Not part of the embedding identity: a change re-embeds nothing.
    pub overlap_thresholds: Option<OverlapThresholds>,
}

/// Semantic-overlap cutoffs of one profile, in thousandths of cosine similarity. Integers keep
/// the profile `Eq` and `Hash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OverlapThresholds {
    /// The model's tuned overlap cutoff: the threshold with no `purpose`, and the cohesion floor
    /// of a `families` cluster.
    pub baseline_milli: u16,
    /// The edge threshold of `purpose: duplicate_pairs`.
    pub duplicate_milli: u16,
    /// The edge threshold of `purpose: families`.
    pub family_milli: u16,
    /// The `strong` cosine cutoff for `similar_to` strength bands (`related` sits `0.05` below).
    pub similar_to_strong_milli: u16,
}

impl OverlapThresholds {
    pub fn baseline(self) -> f32 {
        f32::from(self.baseline_milli) / 1000.0
    }

    pub fn duplicate(self) -> f32 {
        f32::from(self.duplicate_milli) / 1000.0
    }

    pub fn family(self) -> f32 {
        f32::from(self.family_milli) / 1000.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalLoaderSpec {
    Qwen3(Qwen3Variant),
    FastembedCpu(FastembedCpuModel),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FastembedCpuModel {
    BgeSmallEnV15Q,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum QueryPolicy {
    InstructionPrefix(Arc<str>),
    InputType { document: Arc<str>, query: Arc<str> },
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Qwen3Variant {
    Embedding0_6B,
    Embedding4B,
    Embedding8B,
}

static BUILT_IN_PROFILES: LazyLock<Vec<EmbeddingProfile>> = LazyLock::new(|| {
    vec![
        EmbeddingProfile {
            name: arc("local-gpu-small"),
            runtime: EmbeddingRuntime::LocalQwen3CandleCuda,
            model_id: arc("Qwen/Qwen3-Embedding-0.6B"),
            tokenizer_model_id: Some(arc("Qwen/Qwen3-Embedding-0.6B")),
            dim: 1024,
            max_len: 1024,
            query_policy: QueryPolicy::InstructionPrefix(arc(QWEN3_CODE_QUERY_PREFIX)),
            overlap_thresholds: None,
            chunk_target_tokens: 768,
            chunk_hard_max_tokens: 1024,
            local_loader: Some(LocalLoaderSpec::Qwen3(Qwen3Variant::Embedding0_6B)),
        },
        EmbeddingProfile {
            name: arc("local-qwen3-4b"),
            runtime: EmbeddingRuntime::LocalQwen3CandleCuda,
            model_id: arc("Qwen/Qwen3-Embedding-4B"),
            tokenizer_model_id: Some(arc("Qwen/Qwen3-Embedding-4B")),
            dim: 2560,
            max_len: 1024,
            query_policy: QueryPolicy::InstructionPrefix(arc(QWEN3_CODE_QUERY_PREFIX)),
            overlap_thresholds: None,
            chunk_target_tokens: 768,
            chunk_hard_max_tokens: 1024,
            local_loader: Some(LocalLoaderSpec::Qwen3(Qwen3Variant::Embedding4B)),
        },
        EmbeddingProfile {
            name: arc("local-qwen3-8b"),
            runtime: EmbeddingRuntime::LocalQwen3CandleCuda,
            model_id: arc("Qwen/Qwen3-Embedding-8B"),
            tokenizer_model_id: Some(arc("Qwen/Qwen3-Embedding-8B")),
            dim: 4096,
            max_len: 1024,
            query_policy: QueryPolicy::InstructionPrefix(arc(QWEN3_CODE_QUERY_PREFIX)),
            overlap_thresholds: None,
            chunk_target_tokens: 768,
            chunk_hard_max_tokens: 1024,
            local_loader: Some(LocalLoaderSpec::Qwen3(Qwen3Variant::Embedding8B)),
        },
        EmbeddingProfile {
            name: arc("local-cpu-small"),
            runtime: EmbeddingRuntime::LocalFastembedOnnxCpu,
            model_id: arc("Qdrant/bge-small-en-v1.5-onnx-Q"),
            tokenizer_model_id: Some(arc("Qdrant/bge-small-en-v1.5-onnx-Q")),
            dim: 384,
            max_len: 512,
            query_policy: QueryPolicy::InstructionPrefix(arc(BGE_SEARCH_QUERY_PREFIX)),
            overlap_thresholds: None,
            chunk_target_tokens: 384,
            chunk_hard_max_tokens: 512,
            local_loader: Some(LocalLoaderSpec::FastembedCpu(
                FastembedCpuModel::BgeSmallEnV15Q,
            )),
        },
        EmbeddingProfile {
            name: arc("openrouter-qwen3-8b"),
            runtime: EmbeddingRuntime::OpenRouter,
            model_id: arc("qwen/qwen3-embedding-8b"),
            tokenizer_model_id: Some(arc("Qwen/Qwen3-Embedding-8B")),
            dim: 4096,
            max_len: 32_768,
            query_policy: QueryPolicy::InputType {
                document: arc("search_document"),
                query: arc("search_query"),
            },
            overlap_thresholds: None,
            chunk_target_tokens: 768,
            chunk_hard_max_tokens: 1024,
            local_loader: None,
        },
        EmbeddingProfile {
            name: arc("openrouter-text-embedding-3-large"),
            runtime: EmbeddingRuntime::OpenRouter,
            model_id: arc("openai/text-embedding-3-large"),
            tokenizer_model_id: None,
            dim: 3072,
            max_len: 8191,
            query_policy: QueryPolicy::InputType {
                document: arc("search_document"),
                query: arc("search_query"),
            },
            overlap_thresholds: None,
            chunk_target_tokens: 768,
            chunk_hard_max_tokens: 1024,
            local_loader: None,
        },
        EmbeddingProfile {
            name: arc("openrouter-voyage-code-4"),
            runtime: EmbeddingRuntime::OpenRouter,
            model_id: arc("voyageai/voyage-code-4"),
            tokenizer_model_id: Some(arc("voyageai/voyage-code-4")),
            dim: 1024,
            max_len: 32_000,
            query_policy: QueryPolicy::InputType {
                document: arc("document"),
                query: arc("query"),
            },
            // Measured on 2026-10-14 from the stored vectors of `coding-agent-tui-split-4`
            // (2,248 production seeds, 2,525,628 pairs; examples/overlap_calibration.rs in
            // rmc-graph-similarity-retrieval). Voyage scores most code high: p50 0.744, p99
            // 0.878, p99.99 0.958; 16% of all pairs reach 0.80. `similar_to` keeps strong >= 0.93
            // / related >= 0.88 (matching p99 0.878); `duplicate_pairs` uses 0.97; `families` uses
            // 0.955 (strictly above the 0.94 baseline) with complete-linkage clustering to avoid
            // giant single-linkage components.
            overlap_thresholds: Some(OverlapThresholds {
                baseline_milli: 940,
                duplicate_milli: 970,
                family_milli: 955,
                similar_to_strong_milli: 930,
            }),
            chunk_target_tokens: 768,
            chunk_hard_max_tokens: 1024,
            local_loader: None,
        },
    ]
});

const PROFILE_ALIASES: &[(&str, &str)] = &[
    ("qwen3-local-gpu-small", "local-gpu-small"),
    ("bge-small-cpu", "local-cpu-small"),
    ("qwen3-8b-openrouter", "openrouter-qwen3-8b"),
];

impl Qwen3Variant {
    pub fn dim(self) -> usize {
        match self {
            Self::Embedding0_6B => 1024,
            Self::Embedding4B => 2560,
            Self::Embedding8B => 4096,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Embedding0_6B => "Qwen3-Embedding-0.6B",
            Self::Embedding4B => "Qwen3-Embedding-4B",
            Self::Embedding8B => "Qwen3-Embedding-8B",
        }
    }

    pub fn hf_model_id(self) -> &'static str {
        match self {
            Self::Embedding0_6B => "Qwen/Qwen3-Embedding-0.6B",
            Self::Embedding4B => "Qwen/Qwen3-Embedding-4B",
            Self::Embedding8B => "Qwen/Qwen3-Embedding-8B",
        }
    }
}

impl FastembedCpuModel {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::BgeSmallEnV15Q => "BGESmallENV15Q",
        }
    }
}

impl QueryPolicy {
    pub fn format_query(&self, text: &str) -> String {
        match self {
            Self::InstructionPrefix(prefix) => format!("{}{text}", prefix.as_ref()),
            Self::InputType { .. } | Self::None => text.to_string(),
        }
    }

    pub fn input_types(&self) -> Option<(&str, &str)> {
        match self {
            Self::InputType { document, query } => Some((document.as_ref(), query.as_ref())),
            _ => None,
        }
    }

    pub fn encode_tag(&self) -> String {
        match self {
            Self::InstructionPrefix(prefix) => {
                format!("prefix:{}", percent_encode(prefix.as_ref()))
            }
            Self::InputType { document, query } => format!(
                "input-type:{}:{}",
                percent_encode(document.as_ref()),
                percent_encode(query.as_ref())
            ),
            Self::None => "none".to_string(),
        }
    }

    pub fn decode_tag(tag: &str) -> Result<Self, String> {
        if tag == "none" {
            return Ok(Self::None);
        }
        if let Some(encoded) = tag.strip_prefix("prefix:") {
            return Ok(Self::InstructionPrefix(arc(&percent_decode(encoded)?)));
        }
        if let Some(encoded) = tag.strip_prefix("input-type:") {
            let (document, query) = encoded
                .split_once(':')
                .ok_or_else(|| format!("malformed query policy input-type tag `{tag}`"))?;
            return Ok(Self::InputType {
                document: arc(&percent_decode(document)?),
                query: arc(&percent_decode(query)?),
            });
        }

        Err(format!("unknown query policy tag `{tag}`"))
    }
}

impl EmbeddingProfile {
    pub fn name(&self) -> &str {
        self.name.as_ref()
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        let requested = s.to_ascii_lowercase();
        let canonical = PROFILE_ALIASES
            .iter()
            .find_map(|(alias, name)| (*alias == requested.as_str()).then_some(*name))
            .unwrap_or(requested.as_str());

        Self::built_in_profiles()
            .iter()
            .find(|profile| profile.name.as_ref() == canonical)
            .cloned()
            .ok_or_else(|| {
                format!(
                    "unknown embedding profile: {s}; expected one of: {}",
                    Self::accepted_names()
                )
            })
    }

    pub fn accepted_names() -> &'static str {
        "local-gpu-small, local-cpu-small, openrouter-qwen3-8b, openrouter-text-embedding-3-large, openrouter-voyage-code-4, local-qwen3-4b, local-qwen3-8b"
    }

    pub fn default_chunk_target_tokens(&self) -> usize {
        self.chunk_target_tokens
    }

    pub fn default_chunk_hard_max_tokens(&self) -> usize {
        self.chunk_hard_max_tokens
    }

    pub(crate) fn built_in_profiles() -> &'static [Self] {
        BUILT_IN_PROFILES.as_slice()
    }

    pub(super) fn built_in_local_for_identity(
        runtime: EmbeddingRuntime,
        model_id: &str,
    ) -> Option<Self> {
        Self::built_in_profiles()
            .iter()
            .find(|profile| {
                profile.runtime == runtime
                    && profile.model_id.as_ref() == model_id
                    && profile.local_loader.is_some()
            })
            .cloned()
    }

    pub(super) fn built_in_api_for_identity(
        runtime: EmbeddingRuntime,
        model_id: &str,
    ) -> Option<Self> {
        Self::built_in_profiles()
            .iter()
            .find(|profile| {
                profile.runtime == runtime
                    && profile.model_id.as_ref() == model_id
                    && profile.local_loader.is_none()
            })
            .cloned()
    }
}

#[cfg(test)]
#[path = "../tests/profile_tests.rs"]
mod tests;
