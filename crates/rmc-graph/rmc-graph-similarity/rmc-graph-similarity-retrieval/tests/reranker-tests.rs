use std::sync::Arc;

use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_codemap::{CodemapOptions, EmbeddingPolicy, EmbeddingReranker};

use super::*;
use crate::knn::tests::{MemoryQueryVectors, cache_body_embeddings_on, hotspot_vector};
use crate::role_fixture::RoleFixture;

fn reranker_for(
    backend: &EmbeddingBackend,
    query_cache: Option<Arc<dyn QueryVectorCache>>,
    pre_resolved_query: Option<PreResolvedQueryVector>,
) -> EngineReranker {
    EngineReranker {
        backend: backend.clone(),
        generator: None,
        missing_policy: MissingPolicy::CachedOnly,
        query_cache,
        pre_resolved_query,
    }
}

#[tokio::test]
async fn engine_reranker_offline_cache_hits_skips_and_invalid_vector_rejections() {
    let backend = EmbeddingBackend::from_profile_name("openrouter-voyage-code-4").unwrap();
    let other = EmbeddingBackend::from_profile_name("openrouter-qwen3-8b").unwrap();
    let fx = RoleFixture::new();
    let id = |qn| fx.snapshot.lookup_by_qualified_name(qn).unwrap().unwrap().0;
    let items = [id("app::prod"), id("shared::shared_fn")];
    let uncached = id("app::real");
    let dim = backend.dim();
    cache_body_embeddings_on(
        &fx.snapshot,
        &backend,
        &[
            (items[0], hotspot_vector(dim, 0)),
            (items[1], hotspot_vector(dim, 1)),
        ],
    );

    let cache = Arc::new(MemoryQueryVectors::default());
    let qvec = hotspot_vector(dim, 1);
    let mut nan_vec = hotspot_vector(dim, 0);
    nan_vec[0] = f32::NAN;
    cache.store(&backend.identity(), "find shared", &qvec);
    cache.store(
        &other.identity(),
        "wrong model",
        &hotspot_vector(other.dim(), 0),
    );
    cache.store(&backend.identity(), "wrong dim", &[1.0, 0.0]);
    cache.store(&backend.identity(), "nan cached", &nan_vec);

    let cached_opts = CodemapOptions {
        embedding_policy: EmbeddingPolicy::UseCachedOnly,
        ..CodemapOptions::default()
    };

    // 1. Offline cache hit and PreResolvedQueryVector hit succeed with generator=None.
    for pre in [
        None,
        Some(PreResolvedQueryVector {
            embedder_identity: backend.identity(),
            prompt: "find shared".to_owned(),
            vector: qvec.clone(),
        }),
    ] {
        let qc = pre
            .is_none()
            .then(|| cache.clone() as Arc<dyn QueryVectorCache>);
        let rr = reranker_for(&backend, qc, pre);
        let out = rr
            .rerank(&fx.snapshot, Some("find shared"), &items, &cached_opts)
            .await
            .unwrap();
        assert_eq!((out.embedded_nodes, out.embeddings_computed), (2, 0));
        let sim = out.similarity.expect("cached query produces similarities");
        assert!(sim[&items[1]] > 0.99 && sim[&items[0]].abs() < 1e-4);
    }

    // 2. `NoRerank` and empty `resolved` skip prompt embedding without a generator.
    let no_gen = reranker_for(&backend, None, None);
    let no_rerank = CodemapOptions {
        embedding_policy: EmbeddingPolicy::NoRerank,
        ..cached_opts
    };
    let out_nr = no_gen
        .rerank(&fx.snapshot, Some("uncached"), &items, &no_rerank)
        .await
        .unwrap();
    let out_empty = no_gen
        .rerank(&fx.snapshot, Some("uncached"), &[uncached], &cached_opts)
        .await
        .unwrap();
    assert!(out_nr.similarity.is_none() && out_empty.similarity.is_none());

    // 3. Miss, wrong-model, wrong-dim, NaN cached, and invalid PreResolvedQueryVector reject.
    let pre = |prompt: &str, vector: Vec<f32>| PreResolvedQueryVector {
        embedder_identity: backend.identity(),
        prompt: prompt.to_owned(),
        vector,
    };
    for (prompt, pre_vec) in [
        ("uncached", None),
        ("wrong model", None),
        ("wrong dim", None),
        ("nan cached", None),
        ("bad pre", Some(pre("bad pre", nan_vec))),
        ("short pre", Some(pre("short pre", vec![1.0, 0.0]))),
    ] {
        let rr = reranker_for(&backend, Some(cache.clone()), pre_vec);
        let err = rr
            .rerank(&fx.snapshot, Some(prompt), &items, &cached_opts)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("embedding generator required"),
            "{prompt}: {err}"
        );
    }
}
