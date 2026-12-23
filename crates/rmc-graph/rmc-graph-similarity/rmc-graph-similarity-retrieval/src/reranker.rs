//! Engine-backed embedding rerank hook for codemap builds.
//!
//! `rmc-graph-codemap` is engine-free: its `build_codemap_with_reranker`
//! takes an optional [`EmbeddingReranker`] for the SCORE phase. This module
//! provides the production implementation, backed by `rmc-engine`'s snapshot-local
//! embedding cache ([`crate::cache`]).

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_graph_codemap::{CodemapOptions, EmbeddingPolicy, EmbeddingReranker, RerankOutcome};
use rmc_graph_model::NodeId;
use rmc_graph_store::OpenedSnapshot;

use crate::cache::{embed_prepared_embeddings, prepare_embeddings_for, write_embedding_cache};
use crate::knn::{
    MissingPolicy, QueryVectorCache, load_cached_query_vector, validate_and_cache_query_vector,
    validate_query_vector,
};
use crate::math::cosine;

/// A query vector already resolved for a specific `(embedder_identity, prompt)` pair.
///
/// Allows callers such as `build_codemap`'s KNN seed leg to hand the resolved prompt vector
/// straight to [`EngineReranker`] without a duplicate cache read or provider call.
#[derive(Debug, Clone)]
pub struct PreResolvedQueryVector {
    pub embedder_identity: String,
    pub prompt: String,
    pub vector: Vec<f32>,
}

impl PreResolvedQueryVector {
    /// Return the vector when it matches `backend` (identity and dimension), `prompt`,
    /// and contains strictly finite values.
    pub fn matches(&self, backend: &EmbeddingBackend, prompt: &str) -> Option<&[f32]> {
        if self.embedder_identity == backend.identity()
            && self.prompt == prompt
            && validate_query_vector(backend, &self.vector).is_ok()
        {
            Some(&self.vector)
        } else {
            None
        }
    }
}

/// [`EmbeddingReranker`] backed by `rmc-engine` embeddings and the
/// snapshot-local cache. Carries the logic that previously lived inline in
/// `build_codemap`'s SCORE phase.
pub struct EngineReranker {
    pub backend: EmbeddingBackend,
    pub generator: Option<EmbeddingGenerator>,
    pub missing_policy: MissingPolicy,
    pub query_cache: Option<Arc<dyn QueryVectorCache>>,
    pub pre_resolved_query: Option<PreResolvedQueryVector>,
}

impl EngineReranker {
    fn generator_for(&self, operation: &str) -> anyhow::Result<&EmbeddingGenerator> {
        let generator = self
            .generator
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("embedding generator required for {operation}"))?;
        let backend_identity = self.backend.identity();
        let generator_identity = generator.backend().identity();
        if backend_identity != generator_identity {
            anyhow::bail!(
                "embedding generator mismatch for {operation}: cache backend `{backend_identity}`, generator `{generator_identity}`"
            );
        }
        Ok(generator)
    }

    async fn resolve_prompt_embedding(&self, prompt: &str) -> anyhow::Result<Cow<'_, [f32]>> {
        if let Some(vector) = self
            .pre_resolved_query
            .as_ref()
            .and_then(|cached| cached.matches(&self.backend, prompt))
        {
            return Ok(Cow::Borrowed(vector));
        }
        if let Some(cache) = self.query_cache.as_deref()
            && let Some(vector) = load_cached_query_vector(&self.backend, prompt, cache)
        {
            return Ok(Cow::Owned(vector));
        }
        let generator = self.generator_for("prompt query embedding")?;
        // Query-side: the prompt is a retrieval query scored against
        // cached document vectors — apply the instruction prefix.
        let vector = generator
            .embed_queries(vec![prompt.to_owned()])
            .await
            .map_err(|e| anyhow::anyhow!("embed_queries: {e}"))?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("embed_queries returned no vector"))?;
        let vector = validate_and_cache_query_vector(
            &self.backend,
            prompt,
            vector,
            self.query_cache.as_deref(),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Cow::Owned(vector))
    }
}

impl Default for EngineReranker {
    fn default() -> Self {
        Self {
            backend: EmbeddingBackend::default(),
            generator: None,
            missing_policy: MissingPolicy::ComputeAll,
            query_cache: None,
            pre_resolved_query: None,
        }
    }
}

impl EmbeddingReranker for EngineReranker {
    fn rerank<'a>(
        &'a self,
        snap: &'a OpenedSnapshot,
        prompt: Option<&'a str>,
        ordered: &'a [NodeId],
        opts: &'a CodemapOptions,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<RerankOutcome>> + Send + 'a>> {
        Box::pin(async move {
            // ----- cached-vector read + pending missing (sync; txn dropped before awaits) -----
            let prepared = prepare_embeddings_for(snap, ordered, &self.backend)
                .map_err(|e| anyhow::anyhow!("embedding cache prep: {e}"))?;
            let mut diagnostics: Vec<String> = Vec::new();

            // ----- resolve + optionally compute missing embeddings (async, no txn) -----
            let (resolved, embeddings_computed) = match opts.embedding_policy {
                EmbeddingPolicy::NoRerank => (prepared.resolved, 0),
                EmbeddingPolicy::UseCachedOnly => (prepared.resolved, 0),
                EmbeddingPolicy::ComputeMissing => match self.missing_policy {
                    MissingPolicy::CachedOnly => (prepared.resolved, 0),
                    MissingPolicy::ComputeAll => {
                        if prepared.pending.is_empty() {
                            (prepared.resolved, 0)
                        } else {
                            let generator = self.generator_for("missing embedding computation")?;
                            let batch = embed_prepared_embeddings(prepared, generator)
                                .await
                                .map_err(|e| anyhow::anyhow!("embedding prep failed: {e}"))?;
                            let embeddings_computed = batch.writes.len();
                            write_embedding_cache(snap, &batch.embedder_version, &batch.writes)
                                .map_err(|e| anyhow::anyhow!("embedding cache write: {e}"))?;
                            (batch.embeddings, embeddings_computed)
                        }
                    }
                    MissingPolicy::Auto { max_missing } => {
                        if prepared.missing_count > max_missing {
                            diagnostics.push(format!(
                                "skip embedding recompute because missing_count={} exceeds max_missing={max_missing}",
                                prepared.missing_count
                            ));
                            (prepared.resolved, 0)
                        } else if prepared.pending.is_empty() {
                            (prepared.resolved, 0)
                        } else {
                            let generator = self.generator_for("missing embedding computation")?;
                            let batch = embed_prepared_embeddings(prepared, generator)
                                .await
                                .map_err(|e| anyhow::anyhow!("embedding prep failed: {e}"))?;
                            let embeddings_computed = batch.writes.len();
                            write_embedding_cache(snap, &batch.embedder_version, &batch.writes)
                                .map_err(|e| anyhow::anyhow!("embedding cache write: {e}"))?;
                            (batch.embeddings, embeddings_computed)
                        }
                    }
                },
            };

            // ----- prompt embedding (async, no txn) -----
            let prompt_emb: Option<Cow<'_, [f32]>> = match prompt.filter(|p| !p.is_empty()) {
                None => None,
                Some(_)
                    if opts.embedding_policy == EmbeddingPolicy::NoRerank
                        || resolved.is_empty() =>
                {
                    None
                }
                Some(prompt) => Some(self.resolve_prompt_embedding(prompt).await?),
            };

            let embedded_nodes = resolved.len();
            let similarity = prompt_emb.map(|pe| {
                resolved
                    .iter()
                    .filter_map(|(nid, units)| {
                        units.first().map(|unit| (*nid, cosine(&pe, &unit.vector)))
                    })
                    .collect::<HashMap<NodeId, f32>>()
            });

            Ok(RerankOutcome {
                similarity,
                embedded_nodes,
                embeddings_computed,
                diagnostics,
            })
        })
    }
}

#[cfg(test)]
#[path = "../tests/reranker-tests.rs"]
mod tests;
