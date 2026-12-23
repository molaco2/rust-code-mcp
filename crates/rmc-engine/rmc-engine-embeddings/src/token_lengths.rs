//! Token-length measurement for embedding inputs.
//!
//! Profiles with a declared `tokenizer_model_id` load a HuggingFace
//! `tokenizer.json`. OpenAI text-embedding-3 profiles (via OpenRouter) have no
//! HF tokenizer repo; they use a local cl100k-style byte estimate with no
//! network I/O so batch planning never hits a 401 on a fake repo id.

use hf_hub::api::sync::ApiBuilder;
use tokenizers::Tokenizer;

use crate::{EmbeddingBackend, EmbeddingError};

/// Raw and model-capped token length for one embedding input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingTextLen {
    pub raw_tokens: usize,
    pub capped_tokens: usize,
}

/// How token lengths are measured for a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenCountMode {
    /// HuggingFace tokenizer loaded from `tokenizer_model_id`.
    HuggingFace,
    /// Local ~4-bytes/token estimate (cl100k-style rule of thumb).
    /// No network; used for OpenAI text-embedding-3 via OpenRouter.
    Cl100kStyleEstimate,
}

enum TokenCounterInner {
    HuggingFace(Tokenizer),
    Cl100kStyleEstimate,
}

/// Token counter for embedding batch planning.
pub struct EmbeddingTokenCounter {
    inner: TokenCounterInner,
    max_len: usize,
}

impl EmbeddingTokenCounter {
    /// Build a counter for the active backend without guessing a HF repo.
    ///
    /// - Declared `tokenizer_model_id` → download/load HF tokenizer.
    /// - OpenAI text-embedding-3 OpenRouter profiles → local estimate, no HTTP.
    /// - Any other profile with no tokenizer id → error (caller may fall back).
    pub fn from_backend(backend: &EmbeddingBackend) -> Result<Self, EmbeddingError> {
        if let Some(repo_id) = backend.tokenizer_model_id_opt() {
            return Self::from_hf_repo(repo_id, backend.max_len);
        }

        if uses_cl100k_style_estimate(backend) {
            return Ok(Self {
                inner: TokenCounterInner::Cl100kStyleEstimate,
                max_len: backend.max_len,
            });
        }

        Err(EmbeddingError::model_init(format!(
            "embedding profile `{}` has no tokenizer_model_id; refusing to treat model id `{}` as a HuggingFace tokenizer repo",
            backend.profile.name(),
            backend.model_id()
        )))
    }

    fn from_hf_repo(repo_id: &str, max_len: usize) -> Result<Self, EmbeddingError> {
        let api = ApiBuilder::new()
            .with_progress(false)
            .build()
            .map_err(|e| EmbeddingError::model_init(e.to_string()))?;
        let repo = api.model(repo_id.to_string());
        let tokenizer_path = repo
            .get("tokenizer.json")
            .map_err(|e| EmbeddingError::model_init(e.to_string()))?;
        let tokenizer = Tokenizer::from_file(tokenizer_path)
            .map_err(|e| EmbeddingError::model_init(e.to_string()))?;

        Ok(Self {
            inner: TokenCounterInner::HuggingFace(tokenizer),
            max_len,
        })
    }

    pub fn max_len(&self) -> usize {
        self.max_len
    }

    pub fn mode(&self) -> TokenCountMode {
        match self.inner {
            TokenCounterInner::HuggingFace(_) => TokenCountMode::HuggingFace,
            TokenCounterInner::Cl100kStyleEstimate => TokenCountMode::Cl100kStyleEstimate,
        }
    }

    pub fn is_local_estimate(&self) -> bool {
        matches!(self.mode(), TokenCountMode::Cl100kStyleEstimate)
    }

    /// Count one text.
    pub fn count(&self, text: &str) -> Result<EmbeddingTextLen, EmbeddingError> {
        let raw = match &self.inner {
            TokenCounterInner::HuggingFace(tokenizer) => {
                let encoded = tokenizer
                    .encode(text, true)
                    .map_err(|e| EmbeddingError::embed_failed(e.to_string()))?;
                encoded.get_ids().len()
            }
            TokenCounterInner::Cl100kStyleEstimate => cl100k_style_token_estimate(text),
        };
        Ok(self.len_from_raw(raw))
    }

    /// Count a batch of texts.
    pub fn count_batch<S: AsRef<str>>(
        &self,
        texts: &[S],
    ) -> Result<Vec<EmbeddingTextLen>, EmbeddingError> {
        match &self.inner {
            TokenCounterInner::HuggingFace(tokenizer) => {
                let refs: Vec<&str> = texts.iter().map(|text| text.as_ref()).collect();
                let encodings = tokenizer
                    .encode_batch(refs, true)
                    .map_err(|e| EmbeddingError::embed_failed(e.to_string()))?;
                Ok(encodings
                    .iter()
                    .map(|encoding| self.len_from_raw(encoding.get_ids().len()))
                    .collect())
            }
            TokenCounterInner::Cl100kStyleEstimate => Ok(texts
                .iter()
                .map(|text| self.len_from_raw(cl100k_style_token_estimate(text.as_ref())))
                .collect()),
        }
    }

    fn len_from_raw(&self, raw_tokens: usize) -> EmbeddingTextLen {
        EmbeddingTextLen {
            raw_tokens,
            capped_tokens: raw_tokens.min(self.max_len),
        }
    }
}

/// OpenAI text-embedding-3 models use cl100k_base; we do not ship that vocab.
/// Profiles without a declared HF tokenizer use this local path instead of a
/// failed HuggingFace download of `openai/text-embedding-3-*`.
fn uses_cl100k_style_estimate(backend: &EmbeddingBackend) -> bool {
    matches!(
        backend.profile.name(),
        "openrouter-text-embedding-3-large" | "openrouter-text-embedding-3-small"
    ) || backend.model_id().starts_with("openai/text-embedding-3")
}

/// Approximate cl100k_base length without a BPE table.
///
/// Quality (documented for batching only, not billing):
/// - English / typical source code: ~4 UTF-8 bytes per token (OpenAI rule of thumb).
/// - Often within roughly ±20% of true cl100k for prose and Rust snippets.
/// - Dense punctuation or long identifiers may under- or over-count vs BPE.
/// - Remote path still splits on HTTP 413, so modest error stays safe.
pub(crate) fn cl100k_style_token_estimate(text: &str) -> usize {
    text.len().div_ceil(4).max(1)
}

#[cfg(test)]
#[path = "../tests/token_lengths_tests.rs"]
mod tests;
