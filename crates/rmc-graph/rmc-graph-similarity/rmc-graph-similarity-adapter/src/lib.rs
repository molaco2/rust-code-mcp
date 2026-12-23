//! Semantic-similarity layer over a published graph snapshot.
//!
//! Owns the graph side's only `rmc-engine` dependency: the snapshot-local
//! embedding cache ([`cache`]), cosine scoring ([`math`]), the
//! workspace-wide semantic-overlap query ([`semantic`]), and the
//! engine-backed codemap rerank hook ([`reranker`]). Similarity output DTOs
//! (`SimilarityPair`/`SimilarityCluster`/`SemanticOverlapsOutput`, ...)
//! stay in `rmc_graph_query::model` — the single DTO home — and are
//! imported, not duplicated.

pub use rmc_graph_similarity_embeddings::{cache, input, math, summary, verified_cache};
pub use rmc_graph_similarity_retrieval::{knn, model, reranker, semantic};

pub use cache::{
    EmbeddingCacheWrite, PendingEmbedding, PreparedEmbeddings, ResolvedEmbedding,
    ResolvedEmbeddingBatch, embed_prepared_embeddings, ensure_embeddings_for,
    prepare_embeddings_for, stored_embeddings_for, write_embedding_cache,
};
pub use input::{
    CALLABLE_SUMMARY_UNIT_ORDINAL, EmbeddingInput, EmbeddingRenderContext, embedding_inputs,
    input_hash,
};
pub use knn::{
    KnnError, KnnOptions, KnnOutput, KnnScopeCounts, KnnStats, MemoizedQueryVectorCache,
    MissingPolicy, NodeHit, QueryVectorCache, QueryVectorSource, knn_scope_counts,
    knn_scope_role_counts, load_cached_query_vector, semantic_search, semantic_search_cached,
    similar_to_node, validate_query_vector,
};
pub use math::cosine;
pub use model::{GraphSimilarityError, Purpose, SemanticOverlapOptions};
pub use reranker::{EngineReranker, PreResolvedQueryVector};
pub use rmc_graph_roles::{
    BM25_WINDOW_MAX, CodeRole, ExcludedByRole, OverFetch, RoleFilter, RoleMap, adaptive_window,
    role_of_lines,
};
pub use semantic::{
    DEFAULT_MAX_SCORED_PAIRS, OversizedClusterDropStats, SemanticOverlapsRun, StoredOverlapRun,
    count_semantic_overlap_seeds, run_semantic_overlaps, run_semantic_overlaps_cached_only,
    run_semantic_overlaps_stored, semantic_overlap_seeds,
};
pub use summary::{
    SnapshotEmbedderSummary, StoredEmbedderSummary, count_profile_rows_for_backend,
    summarize_snapshot_embeddings,
};
