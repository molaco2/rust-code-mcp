//! Embedding generation using fastembed's Candle backend (Qwen3).
//!
//! `EmbeddingGenerator` wraps a `Qwen3Embedder`. The synchronous
//! ONNX path is gone: every public method is `async` and runs the
//! underlying blocking Candle call on the tokio blocking pool.
//!
//! The public surface splits document- and query-side embedding so
//! Qwen3's instruction tuning is applied correctly:
//! - `embed_documents` — raw text, no instruction prefix. Used by the
//!   indexer / cache / batcher.
//! - `embed_queries` — instruction prefix applied. Used by search.

// Type definitions (profiles, backend descriptors, identity codec,
// errors) live in the `rmc-embedding-types` crate. Re-export them so
// existing `crate::...` paths keep working.
pub use rmc_engine_embedding_types::*;

pub mod batching;

mod batch;
mod client;
mod config;
mod document_call_limit;
pub use document_call_limit::DocumentCallLimit;
mod fastembed_cpu;
mod metrics;
mod openrouter;
mod request;
mod response;
mod retry;
pub use openrouter::{
    OpenRouterEncodingFormat, OpenRouterProviderPreferences, OpenRouterProviderSort,
    OpenRouterRuntimeConfig, openrouter_runtime_config,
};
#[cfg(feature = "cuda")]
mod qwen3;

mod provider_usage;
pub use provider_usage::{EmbeddingProviderUsage, EmbeddingRun};

mod token_lengths;
pub use token_lengths::{EmbeddingTextLen, EmbeddingTokenCounter, TokenCountMode};

pub const CUDA_CAPABLE_FEATURES_COMPILED: bool = cfg!(feature = "cuda");

use rmc_engine_chunker::{ChunkId, CodeChunk};
use std::num::NonZeroUsize;
use std::sync::Arc;

/// Documents per call for in-process models (Qwen3, fastembed). One call embeds
/// its whole input on one blocking worker, so this bound keeps memory bounded
/// when the workspace has thousands of items.
const LOCAL_DOCUMENTS_PER_CALL: NonZeroUsize = NonZeroUsize::new(64).unwrap();

/// A chunk paired with its generated embedding.
#[derive(Debug, Clone)]
pub struct ChunkWithEmbedding {
    pub chunk_id: ChunkId,
    pub embedding: Embedding,
}

/// Embedding generator backed by Qwen3 over fastembed's Candle path.
#[derive(Clone)]
pub struct EmbeddingGenerator {
    inner: EmbeddingGeneratorInner,
    backend: EmbeddingBackend,
}

#[derive(Clone)]
enum EmbeddingGeneratorInner {
    #[cfg(feature = "cuda")]
    Qwen3(Arc<qwen3::Qwen3Embedder>),
    FastembedCpu(Arc<fastembed_cpu::FastembedCpuEmbedder>),
    OpenRouter(Arc<openrouter::OpenRouterEmbedder>),
}

impl EmbeddingGenerator {
    /// Construct with the default backend (Qwen3-Embedding-0.6B,
    /// max_len=1024, GPU).
    pub fn new() -> Result<Self, EmbeddingError> {
        Self::with_backend(EmbeddingBackend::default())
    }

    /// Construct with an explicit backend configuration.
    pub fn with_backend(backend: EmbeddingBackend) -> Result<Self, EmbeddingError> {
        let inner = match backend.runtime {
            EmbeddingRuntime::LocalQwen3CandleCuda => {
                #[cfg(feature = "cuda")]
                {
                    EmbeddingGeneratorInner::Qwen3(Arc::new(qwen3::Qwen3Embedder::new(&backend)?))
                }
                #[cfg(not(feature = "cuda"))]
                {
                    return Err(EmbeddingError::gpu_required(
                        "rmc-embeddings was built without the `cuda` feature",
                    ));
                }
            }
            EmbeddingRuntime::OpenRouter | EmbeddingRuntime::OpenAiCompatible => {
                EmbeddingGeneratorInner::OpenRouter(Arc::new(openrouter::OpenRouterEmbedder::new(
                    &backend,
                )?))
            }
            EmbeddingRuntime::LocalFastembedOnnxCpu => EmbeddingGeneratorInner::FastembedCpu(
                Arc::new(fastembed_cpu::FastembedCpuEmbedder::new(&backend)?),
            ),
        };
        Ok(Self { inner, backend })
    }

    /// Output vector dimension for the active backend.
    pub fn dimensions(&self) -> usize {
        match &self.inner {
            #[cfg(feature = "cuda")]
            EmbeddingGeneratorInner::Qwen3(inner) => inner.dim(),
            EmbeddingGeneratorInner::FastembedCpu(inner) => inner.dim(),
            EmbeddingGeneratorInner::OpenRouter(inner) => inner.dim(),
        }
    }

    /// Borrow the active backend configuration.
    pub fn backend(&self) -> &EmbeddingBackend {
        &self.backend
    }

    /// How many documents one [`Self::embed_documents_with_usage`] call may
    /// carry. In-process models keep a memory bound; the OpenRouter client
    /// bounds its own in-flight requests, so it takes every document at once.
    #[must_use]
    pub fn document_call_limit(&self) -> DocumentCallLimit {
        match &self.inner {
            #[cfg(feature = "cuda")]
            EmbeddingGeneratorInner::Qwen3(_) => {
                DocumentCallLimit::PerCall(LOCAL_DOCUMENTS_PER_CALL)
            }
            EmbeddingGeneratorInner::FastembedCpu(_) => {
                DocumentCallLimit::PerCall(LOCAL_DOCUMENTS_PER_CALL)
            }
            EmbeddingGeneratorInner::OpenRouter(_) => DocumentCallLimit::ClientBounded,
        }
    }

    /// Document-side embedding (raw text, no instruction prefix).
    /// Used by indexer / cache / batcher.
    pub async fn embed_documents(
        &self,
        texts: Vec<String>,
    ) -> Result<Vec<Embedding>, EmbeddingError> {
        Ok(self.embed_documents_with_usage(texts).await?.embeddings)
    }

    /// Document-side embedding that also reports what the provider charged
    /// for, when the backend is provider-backed. Local backends spend no
    /// provider money and report `provider_usage: None`.
    pub async fn embed_documents_with_usage(
        &self,
        texts: Vec<String>,
    ) -> Result<EmbeddingRun, EmbeddingError> {
        match &self.inner {
            #[cfg(feature = "cuda")]
            EmbeddingGeneratorInner::Qwen3(inner) => {
                let inner = inner.clone();
                let embeddings = tokio::task::spawn_blocking(move || {
                    let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
                    inner.embed_documents(&refs)
                })
                .await
                .map_err(|e| EmbeddingError::task_join(e.to_string()))??;
                Ok(EmbeddingRun::local(embeddings))
            }
            EmbeddingGeneratorInner::FastembedCpu(inner) => {
                let inner = inner.clone();
                let embeddings = tokio::task::spawn_blocking(move || {
                    let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
                    inner.embed_documents(&refs)
                })
                .await
                .map_err(|e| EmbeddingError::task_join(e.to_string()))??;
                Ok(EmbeddingRun::local(embeddings))
            }
            EmbeddingGeneratorInner::OpenRouter(inner) => inner.embed_documents(texts).await,
        }
    }

    /// Query-side embedding (Qwen3 instruction prefix applied).
    /// Used by search.
    pub async fn embed_queries(
        &self,
        texts: Vec<String>,
    ) -> Result<Vec<Embedding>, EmbeddingError> {
        match &self.inner {
            #[cfg(feature = "cuda")]
            EmbeddingGeneratorInner::Qwen3(inner) => {
                let inner = inner.clone();
                tokio::task::spawn_blocking(move || {
                    let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
                    inner.embed_queries(&refs)
                })
                .await
                .map_err(|e| EmbeddingError::task_join(e.to_string()))?
            }
            EmbeddingGeneratorInner::FastembedCpu(inner) => {
                let inner = inner.clone();
                tokio::task::spawn_blocking(move || {
                    let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
                    inner.embed_queries(&refs)
                })
                .await
                .map_err(|e| EmbeddingError::task_join(e.to_string()))?
            }
            EmbeddingGeneratorInner::OpenRouter(inner) => {
                Ok(inner.embed_queries(texts).await?.embeddings)
            }
        }
    }

    /// Embed a slice of code chunks for the index.
    ///
    /// Wraps `embed_documents` over each chunk's
    /// `format_for_embedding()` output.
    pub async fn embed_chunks(
        &self,
        chunks: &[CodeChunk],
    ) -> Result<Vec<ChunkWithEmbedding>, EmbeddingError> {
        let formatted: Vec<String> = chunks.iter().map(|c| c.format_for_embedding()).collect();
        let embeddings = self.embed_documents(formatted).await?;
        let results: Vec<ChunkWithEmbedding> = chunks
            .iter()
            .zip(embeddings.into_iter())
            .map(|(chunk, embedding)| ChunkWithEmbedding {
                chunk_id: chunk.id,
                embedding,
            })
            .collect();
        Ok(results)
    }
}

/// Embedding pipeline with batch processing and progress reporting.
pub(crate) struct EmbeddingPipeline {
    generator: EmbeddingGenerator,
    batch_size: usize,
}

impl EmbeddingPipeline {
    /// Create a new embedding pipeline.
    pub fn new(generator: EmbeddingGenerator) -> Self {
        Self {
            generator,
            // Starting point for Qwen3-0.6B; calibrate during smoke test.
            batch_size: 32,
        }
    }

    /// Create with a custom batch size.
    pub fn with_batch_size(generator: EmbeddingGenerator, batch_size: usize) -> Self {
        Self {
            generator,
            batch_size,
        }
    }

    /// Process chunks with a progress callback.
    ///
    /// The callback receives `(current, total)` after each batch.
    pub async fn process_chunks<F>(
        &self,
        chunks: Vec<CodeChunk>,
        mut progress: F,
    ) -> Result<Vec<ChunkWithEmbedding>, EmbeddingError>
    where
        F: FnMut(usize, usize),
    {
        let total = chunks.len();
        let mut results = Vec::new();

        for (batch_idx, batch) in chunks.chunks(self.batch_size).enumerate() {
            let batch_results = self.generator.embed_chunks(batch).await?;
            results.extend(batch_results);

            let processed = (batch_idx + 1) * self.batch_size;
            progress(processed.min(total), total);
        }

        Ok(results)
    }

    /// Output vector dimension for the active backend.
    pub fn dimensions(&self) -> usize {
        self.generator.dimensions()
    }
}
