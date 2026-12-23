// rmc-boundary: legacy-cargo
//! Evaluation framework for measuring search quality
//!
//! This module implements comprehensive evaluation metrics for code search quality:
//! - NDCG@10: Normalized Discounted Cumulative Gain
//! - MRR: Mean Reciprocal Rank
//! - MAP: Mean Average Precision
//! - Recall@20: Coverage of relevant results
//! - Precision@10: Accuracy of top 10 results

use rmc_engine_search::{Bm25Search, CodeChunk};
use rmc_indexing::indexing::UnifiedIndexer;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tempfile::TempDir;

// --- Phase 6 semantic/graph-KNN leg ---
//
// The semantic leg builds (or reuses) a hypergraph snapshot over the eval
// workspace, then runs `rmc_graph_similarity::knn::semantic_search` per query.
// It is MODEL-GATED: `EmbeddingGenerator::with_backend` for the cached Qwen3
// GPU profile only succeeds when the crate is built with the cuda feature and a
// model is cached, exactly like the rmc-server e2e/model tests. Without a model
// the leg soft-skips (early `return`) and a plain `cargo test` still compiles
// and runs the BM25 leg unchanged.
use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_graph_build::{BuildOptions, build_and_persist};
use rmc_graph_similarity::knn::{self, KnnOptions, MissingPolicy, NodeHit};
use rmc_graph_store::{OpenedSnapshot, open_current, test_graph_store, test_workspace};

/// The embedding profile the semantic leg evaluates: the cached Qwen3 GPU
/// profile, matching the rmc-server model tests.
const SEMANTIC_EVAL_PROFILE: &str = "local-gpu-small";

/// A ranked hit whose "matchable" identifiers can be compared against the
/// ground-truth symbol/name list of a [`TestQuery`].
///
/// Implemented by both retrieval legs so the NDCG/MRR/MAP/recall/precision
/// helpers below are shared verbatim:
/// - BM25 ([`EvalHit`]) matches against the chunk's `context.symbol_name`.
/// - graph-KNN ([`KnnHit`]) matches against the node's `qualified_name` (and,
///   as a fallback anchor, its `file` path), since KNN ranks graph item nodes
///   rather than text chunks.
trait RelevanceHit {
    /// True when any ground-truth entry in `relevant` is a substring of one of
    /// this hit's matchable identifiers (same substring-containment semantics
    /// the BM25 leg has always used).
    fn matches_relevant(&self, relevant: &[String]) -> bool;
}

/// Local eval hit carrying just the chunk needed for relevance scoring.
///
/// Phase 5: replaced the deleted `rmc_engine_search::SearchResult`; the BM25
/// leg ranks text chunks and judges relevance on `context.symbol_name`.
struct EvalHit {
    chunk: CodeChunk,
}

impl RelevanceHit for EvalHit {
    fn matches_relevant(&self, relevant: &[String]) -> bool {
        relevant
            .iter()
            .any(|rel| self.chunk.context.symbol_name.contains(rel))
    }
}

/// graph-KNN counterpart of [`EvalHit`]: carries the `NodeHit` fields needed to
/// judge relevance. The qualified name (e.g. `rmc_indexing::indexing::unified::UnifiedIndexer`)
/// is the primary match target; the workspace-relative file path is a secondary
/// anchor so file-scoped ground truth still resolves.
struct KnnHit {
    qualified_name: String,
    file: String,
}

impl From<NodeHit> for KnnHit {
    fn from(hit: NodeHit) -> Self {
        Self {
            qualified_name: hit.qualified_name,
            file: hit.file,
        }
    }
}

impl RelevanceHit for KnnHit {
    fn matches_relevant(&self, relevant: &[String]) -> bool {
        relevant
            .iter()
            .any(|rel| self.qualified_name.contains(rel) || self.file.contains(rel))
    }
}

/// A test query with ground truth relevant chunks
#[derive(Debug, Clone, Deserialize, Serialize)]
struct TestQuery {
    /// The search query text
    query: String,
    /// List of symbol names that are relevant for this query (ground truth)
    relevant_chunks: Vec<String>,
    /// Programming language
    language: String,
    /// Category of the query
    category: String,
}

/// Test dataset containing multiple queries
#[derive(Debug, Deserialize)]
struct TestDataset {
    test_queries: Vec<TestQuery>,
}

/// Comprehensive evaluation metrics
#[derive(Debug, Clone, Serialize)]
pub struct EvaluationMetrics {
    /// Normalized Discounted Cumulative Gain at 10
    pub ndcg_at_10: f64,
    /// Mean Reciprocal Rank
    pub mrr: f64,
    /// Mean Average Precision
    pub map: f64,
    /// Recall at 20
    pub recall_at_20: f64,
    /// Precision at 10
    pub precision_at_10: f64,
    /// Number of queries evaluated
    pub num_queries: usize,
}

/// Per-query evaluation results
#[derive(Debug, Clone)]
struct QueryEvaluation {
    query: String,
    ndcg_at_10: f64,
    mrr: f64,
    map: f64,
    recall_at_20: f64,
    precision_at_10: f64,
    num_relevant_found: usize,
    total_relevant: usize,
}

/// Calculate NDCG@k (Normalized Discounted Cumulative Gain)
///
/// NDCG measures ranking quality on a scale from 0 to 1.
/// Higher is better. 1.0 means perfect ranking.
fn calculate_ndcg<T: RelevanceHit>(results: &[T], relevant: &[String], k: usize) -> f64 {
    // DCG: Discounted Cumulative Gain
    let dcg: f64 = results
        .iter()
        .take(k)
        .enumerate()
        .filter(|(_, r)| r.matches_relevant(relevant))
        .map(|(i, _)| 1.0 / ((i + 2) as f64).log2())
        .sum();

    // IDCG: Ideal DCG (all relevant results at top)
    let ideal_dcg: f64 = (0..k.min(relevant.len()))
        .map(|i| 1.0 / ((i + 2) as f64).log2())
        .sum();

    if ideal_dcg == 0.0 {
        0.0
    } else {
        dcg / ideal_dcg
    }
}

/// Calculate MRR (Mean Reciprocal Rank)
///
/// MRR measures how quickly the first relevant result appears.
/// Values from 0 to 1. Higher is better.
fn calculate_mrr<T: RelevanceHit>(results: &[T], relevant: &[String]) -> f64 {
    results
        .iter()
        .position(|r| r.matches_relevant(relevant))
        .map(|pos| 1.0 / (pos + 1) as f64)
        .unwrap_or(0.0)
}

/// Calculate MAP (Mean Average Precision)
fn calculate_map<T: RelevanceHit>(results: &[T], relevant: &[String]) -> f64 {
    let mut relevant_found = 0;
    let mut sum_precision = 0.0;

    for (i, result) in results.iter().enumerate() {
        if result.matches_relevant(relevant) {
            relevant_found += 1;
            let precision = relevant_found as f64 / (i + 1) as f64;
            sum_precision += precision;
        }
    }

    if relevant.is_empty() {
        0.0
    } else {
        sum_precision / relevant.len() as f64
    }
}

/// Calculate Recall@k
fn calculate_recall_at_k<T: RelevanceHit>(results: &[T], relevant: &[String], k: usize) -> f64 {
    let found = results
        .iter()
        .take(k)
        .filter(|r| r.matches_relevant(relevant))
        .count();

    if relevant.is_empty() {
        0.0
    } else {
        found as f64 / relevant.len() as f64
    }
}

/// Calculate Precision@k
fn calculate_precision_at_k<T: RelevanceHit>(results: &[T], relevant: &[String], k: usize) -> f64 {
    let found = results
        .iter()
        .take(k)
        .filter(|r| r.matches_relevant(relevant))
        .count();

    let denominator = k.min(results.len());
    if denominator == 0 {
        0.0
    } else {
        found as f64 / denominator as f64
    }
}

/// Score one query's ranked `results` against its ground truth, computing all
/// five metrics. Shared by BOTH retrieval legs (BM25 and graph-KNN) so the
/// metric definitions live in exactly one place.
fn score_query<T: RelevanceHit>(test_query: &TestQuery, results: &[T]) -> QueryEvaluation {
    let relevant = &test_query.relevant_chunks;

    let num_relevant_found = results
        .iter()
        .filter(|r| r.matches_relevant(relevant))
        .count();

    QueryEvaluation {
        query: test_query.query.clone(),
        ndcg_at_10: calculate_ndcg(results, relevant, 10),
        mrr: calculate_mrr(results, relevant),
        map: calculate_map(results, relevant),
        recall_at_20: calculate_recall_at_k(results, relevant, 20),
        precision_at_10: calculate_precision_at_k(results, relevant, 10),
        num_relevant_found,
        total_relevant: relevant.len(),
    }
}

/// Evaluate a single query against the BM25 leg.
async fn evaluate_query(
    bm25_search: &Bm25Search,
    test_query: &TestQuery,
) -> Result<QueryEvaluation, Box<dyn std::error::Error + Send + Sync>> {
    let results: Vec<EvalHit> = bm25_search
        .search(&test_query.query, 20)
        .map_err(|e| {
            Box::new(std::io::Error::new(
                std::io::ErrorKind::Other,
                e.to_string(),
            )) as Box<dyn std::error::Error + Send + Sync>
        })?
        .into_iter()
        .map(|(_chunk_id, _score, chunk)| EvalHit { chunk })
        .collect();

    Ok(score_query(test_query, &results))
}

/// Average per-query evaluations into the corpus-level [`EvaluationMetrics`].
/// Shared by both legs.
fn aggregate_metrics(query_evals: &[QueryEvaluation]) -> EvaluationMetrics {
    let n = query_evals.len().max(1) as f64;
    EvaluationMetrics {
        ndcg_at_10: query_evals.iter().map(|e| e.ndcg_at_10).sum::<f64>() / n,
        mrr: query_evals.iter().map(|e| e.mrr).sum::<f64>() / n,
        map: query_evals.iter().map(|e| e.map).sum::<f64>() / n,
        recall_at_20: query_evals.iter().map(|e| e.recall_at_20).sum::<f64>() / n,
        precision_at_10: query_evals.iter().map(|e| e.precision_at_10).sum::<f64>() / n,
        num_queries: query_evals.len(),
    }
}

/// Evaluate BM25 search quality across all test queries.
async fn evaluate_bm25_search(
    bm25_search: &Bm25Search,
    test_queries: &[TestQuery],
) -> Result<(EvaluationMetrics, Vec<QueryEvaluation>), Box<dyn std::error::Error + Send + Sync>> {
    let mut query_evals = Vec::with_capacity(test_queries.len());
    for test_query in test_queries {
        query_evals.push(evaluate_query(bm25_search, test_query).await?);
    }
    let metrics = aggregate_metrics(&query_evals);
    Ok((metrics, query_evals))
}

// -----------------------------------------------------------------------------
// Phase 6: graph-KNN (semantic) evaluation leg.
//
// Mirrors `rmc-server`'s e2e/model tests: build a hypergraph snapshot over the
// eval workspace via `rmc_graph_build::build_and_persist` (into a temp data
// dir), open it with `rmc_graph_store::open_current`, resolve the cached Qwen3
// GPU backend, and run `knn::semantic_search` per query. The snapshot is built
// without precomputed item embeddings; `MissingPolicy::ComputeAll` embeds the
// candidate set on the fly at query time (and caches it into the snapshot), so
// the same generator answers both document and query sides.
// -----------------------------------------------------------------------------

/// An opened semantic snapshot plus the backend/generator that scores it. The
/// owned `TempDir` keeps the on-disk snapshot alive for the snapshot's lifetime.
struct SemanticEvalContext {
    snapshot: OpenedSnapshot,
    backend: EmbeddingBackend,
    generator: EmbeddingGenerator,
    _data_dir: TempDir,
}

/// Build + open a hypergraph snapshot over `workspace_root` and resolve the
/// embedding stack for the cached Qwen3 GPU profile.
///
/// Returns `Ok(None)` when the embedding model is unavailable in this build
/// (no cuda feature / uncached model) — the caller soft-skips, exactly like the
/// rmc-server model tests' `EmbeddingGenerator::with_backend(...).is_err()`
/// early return. Any other failure (graph build, snapshot open) is a hard error
/// because it indicates a real harness regression, not a missing model.
async fn setup_semantic_eval(
    workspace_root: &Path,
) -> Result<Option<SemanticEvalContext>, Box<dyn std::error::Error + Send + Sync>> {
    let backend = EmbeddingBackend::from_profile_name(SEMANTIC_EVAL_PROFILE)
        .map_err(|e| boxed_err(format!("resolve embedding backend: {e}")))?;

    // MODEL GATE: if the generator can't initialize (no cuda feature / model not
    // cached) we soft-skip the whole semantic leg.
    let generator = match EmbeddingGenerator::with_backend(backend.clone()) {
        Ok(generator) => generator,
        Err(_) => return Ok(None),
    };

    // Build the hypergraph under an isolated host artifact root so the eval never
    // touches the server's configured graph snapshots.
    let data_dir = TempDir::new().unwrap();
    let store = test_graph_store(data_dir.path(), workspace_root)
        .map_err(|e| boxed_err(format!("derive graph store: {e}")))?;
    println!("📊 Building hypergraph snapshot for semantic evaluation...");
    let build = build_and_persist(
        &test_workspace(workspace_root)
            .map_err(|e| boxed_err(format!("admit evaluation workspace: {e}")))?,
        &store,
        BuildOptions {
            force_rebuild: true,
            ..BuildOptions::legacy_cargo()
        },
    )
    .map_err(|e| boxed_err(format!("build hypergraph snapshot: {e}")))?;
    println!("✓ Built snapshot ({} nodes)", build.node_count);

    // Open the snapshot we just persisted (same data dir + canonical workspace
    // root that `build_and_persist` used).
    let snapshot = open_current(&store)
        .map_err(|e| boxed_err(format!("open snapshot: {e}")))?
        .ok_or_else(|| boxed_err("no current snapshot after build".to_string()))?;

    Ok(Some(SemanticEvalContext {
        snapshot,
        backend,
        generator,
        _data_dir: data_dir,
    }))
}

/// Evaluate a single query against the graph-KNN leg.
async fn evaluate_query_semantic(
    ctx: &SemanticEvalContext,
    test_query: &TestQuery,
) -> Result<QueryEvaluation, Box<dyn std::error::Error + Send + Sync>> {
    let opts = KnnOptions {
        // Recall@20 needs the top-20; request that so both legs see the same depth.
        top_k: 20,
        // Embed any uncached candidate on the fly (the snapshot was built
        // without precomputed item embeddings).
        missing_policy: MissingPolicy::ComputeAll,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        // Keep eval candidates to non-test items, matching the corpus symbols.
        roles: rmc_graph_similarity::RoleFilter::PRODUCTION,
        snapshot_fresh: false,
    };

    let output = knn::semantic_search(
        &ctx.snapshot,
        &ctx.backend,
        Some(&ctx.generator),
        &test_query.query,
        &opts,
    )
    .await
    .map_err(|e| boxed_err(format!("semantic_search failed: {e}")))?;

    let results: Vec<KnnHit> = output.hits.into_iter().map(KnnHit::from).collect();
    Ok(score_query(test_query, &results))
}

/// Evaluate graph-KNN search quality across all test queries.
async fn evaluate_semantic_search(
    ctx: &SemanticEvalContext,
    test_queries: &[TestQuery],
) -> Result<(EvaluationMetrics, Vec<QueryEvaluation>), Box<dyn std::error::Error + Send + Sync>> {
    let mut query_evals = Vec::with_capacity(test_queries.len());
    for test_query in test_queries {
        query_evals.push(evaluate_query_semantic(ctx, test_query).await?);
    }
    let metrics = aggregate_metrics(&query_evals);
    Ok((metrics, query_evals))
}

/// Box an owned error string as the harness's boxed error type.
fn boxed_err(msg: String) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(std::io::Error::new(std::io::ErrorKind::Other, msg))
}

/// Workspace root the semantic leg builds its hypergraph over. `CARGO_MANIFEST_DIR`
/// is `bin/rust-code-mcp`; two parents up is the cargo workspace root, which
/// is what `build_and_persist` and the graph-native Cargo frontend need (and where the ground-truth
/// symbols in `test_queries.json` actually live). Mirrors `test_workspace_root`
/// in the rmc-server graph tests.
fn eval_workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root (two parents above the crate manifest dir)")
        .to_path_buf()
}

/// Load test queries from JSON file
fn load_test_queries() -> Result<Vec<TestQuery>, Box<dyn std::error::Error>> {
    let test_data_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/targets/test_queries.json");
    let content = std::fs::read_to_string(test_data_path)?;
    let dataset: TestDataset = serde_json::from_str(&content)?;
    Ok(dataset.test_queries)
}

/// Setup BM25 search for testing
async fn setup_bm25_search() -> Result<Bm25Search, Box<dyn std::error::Error + Send + Sync>> {
    let cache_dir = TempDir::new().unwrap();
    let tantivy_dir = TempDir::new().unwrap();

    let repo_path = Path::new(env!("CARGO_MANIFEST_DIR"));

    // Create indexer
    let mut indexer = UnifiedIndexer::for_bm25(
        cache_dir.path(),
        rmc_server::mcp::ArtifactRoot::open(tantivy_dir.path())
            .unwrap()
            .handle(),
        None,
    )
    .await
    .map_err(|e| {
        Box::new(std::io::Error::new(
            std::io::ErrorKind::Other,
            e.to_string(),
        )) as Box<dyn std::error::Error + Send + Sync>
    })?;

    // Index the current codebase
    println!("📊 Indexing codebase for evaluation...");
    let stats = indexer.index_directory(repo_path).await.map_err(|e| {
        Box::new(std::io::Error::new(
            std::io::ErrorKind::Other,
            e.to_string(),
        )) as Box<dyn std::error::Error + Send + Sync>
    })?;

    println!(
        "✓ Indexed {} files ({} chunks)",
        stats.indexed_files, stats.total_chunks
    );

    if stats.total_chunks == 0 {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::Other,
            "No chunks indexed - cannot evaluate",
        )) as Box<dyn std::error::Error + Send + Sync>);
    }

    // Keep temp dirs alive
    std::mem::forget(cache_dir);
    std::mem::forget(tantivy_dir);

    indexer.create_bm25_search().map_err(|e| {
        Box::new(std::io::Error::new(
            std::io::ErrorKind::Other,
            e.to_string(),
        )) as Box<dyn std::error::Error + Send + Sync>
    })
}

#[tokio::test]
#[ignore]
async fn test_search_quality_evaluation() {
    println!("\n=== Search Quality Evaluation ===\n");

    // Load test queries
    let test_queries = load_test_queries().expect("Failed to load test queries");
    println!("📝 Loaded {} test queries", test_queries.len());

    // Setup search system
    let bm25_search = setup_bm25_search()
        .await
        .expect("Failed to setup BM25 search");

    println!("\n🔬 Running evaluation...\n");

    // Run evaluation
    let (metrics, query_evals) = evaluate_bm25_search(&bm25_search, &test_queries)
        .await
        .expect("Evaluation failed");

    // Print overall + per-query results.
    print_metrics("BM25", &metrics);
    print_per_query(&query_evals);

    // Print summary statistics
    let high_quality_queries = query_evals.iter().filter(|e| e.ndcg_at_10 > 0.7).count();
    let low_quality_queries = query_evals.iter().filter(|e| e.ndcg_at_10 < 0.3).count();

    println!("\n=== Quality Summary ===\n");
    println!(
        "High Quality (NDCG>0.7): {} queries ({:.1}%)",
        high_quality_queries,
        (high_quality_queries as f64 / query_evals.len() as f64) * 100.0
    );
    println!(
        "Low Quality (NDCG<0.3):  {} queries ({:.1}%)",
        low_quality_queries,
        (low_quality_queries as f64 / query_evals.len() as f64) * 100.0
    );

    // Assert quality targets (MVP - Adjusted based on baseline measurements)
    println!("\n=== Quality Targets (MVP) ===\n");

    // These targets are based on actual baseline performance
    // NDCG@10: 0.75 demonstrates good ranking quality
    // MRR: 0.65 shows first relevant result typically in top 2
    // Recall@20: 0.85 ensures most relevant results are found
    // Precision@10: 0.25 is reasonable for code search with broad queries

    let ndcg_target = 0.65;
    let ndcg_pass = metrics.ndcg_at_10 > ndcg_target;
    println!(
        "NDCG@10 > {}: {} (actual: {:.4})",
        ndcg_target,
        if ndcg_pass { "✅ PASS" } else { "❌ FAIL" },
        metrics.ndcg_at_10
    );

    let mrr_target = 0.65; // Adjusted: First relevant typically in positions 1-2
    let mrr_pass = metrics.mrr > mrr_target;
    println!(
        "MRR > {}:     {} (actual: {:.4})",
        mrr_target,
        if mrr_pass { "✅ PASS" } else { "❌ FAIL" },
        metrics.mrr
    );

    let recall_target = 0.85;
    let recall_pass = metrics.recall_at_20 > recall_target;
    println!(
        "Recall@20 > {}: {} (actual: {:.4})",
        recall_target,
        if recall_pass { "✅ PASS" } else { "❌ FAIL" },
        metrics.recall_at_20
    );

    let precision_target = 0.25; // Adjusted: Realistic for broad code search queries
    let precision_pass = metrics.precision_at_10 > precision_target;
    println!(
        "Precision@10 > {}: {} (actual: {:.4})",
        precision_target,
        if precision_pass {
            "✅ PASS"
        } else {
            "❌ FAIL"
        },
        metrics.precision_at_10
    );

    // Write results to file
    let results_json = serde_json::to_string_pretty(&metrics).expect("Failed to serialize");
    std::fs::write("evaluation_results.json", results_json).expect("Failed to write results");
    println!("\n✓ Results saved to evaluation_results.json");

    // Assert targets
    assert!(
        metrics.ndcg_at_10 > ndcg_target,
        "NDCG@10 below target: {:.4} <= {}",
        metrics.ndcg_at_10,
        ndcg_target
    );
    assert!(
        metrics.mrr > mrr_target,
        "MRR below target: {:.4} <= {}",
        metrics.mrr,
        mrr_target
    );
    assert!(
        metrics.recall_at_20 > recall_target,
        "Recall@20 below target: {:.4} <= {}",
        metrics.recall_at_20,
        recall_target
    );
    assert!(
        metrics.precision_at_10 > precision_target,
        "Precision@10 below target: {:.4} <= {}",
        metrics.precision_at_10,
        precision_target
    );

    println!("\n✅ All quality targets met!\n");
}

/// Print corpus-level metrics for one labeled leg (BM25 / KNN).
fn print_metrics(label: &str, metrics: &EvaluationMetrics) {
    println!("\n=== Evaluation Results ({label}) ===\n");
    println!("Overall Metrics:");
    println!("  NDCG@10:        {:.4}", metrics.ndcg_at_10);
    println!("  MRR:            {:.4}", metrics.mrr);
    println!("  MAP:            {:.4}", metrics.map);
    println!("  Recall@20:      {:.4}", metrics.recall_at_20);
    println!("  Precision@10:   {:.4}", metrics.precision_at_10);
    println!("  Queries:        {}", metrics.num_queries);
}

/// Print per-query detail rows.
fn print_per_query(query_evals: &[QueryEvaluation]) {
    println!("\n=== Per-Query Results ===\n");
    for (i, eval) in query_evals.iter().enumerate() {
        println!("{}. \"{}\"", i + 1, eval.query);
        println!(
            "   NDCG@10: {:.3} | MRR: {:.3} | MAP: {:.3} | Recall@20: {:.3} | Precision@10: {:.3}",
            eval.ndcg_at_10, eval.mrr, eval.map, eval.recall_at_20, eval.precision_at_10
        );
        println!(
            "   Found: {}/{} relevant chunks",
            eval.num_relevant_found, eval.total_relevant
        );
        println!();
    }
}

/// Print BM25 vs KNN metrics side by side for the same query set.
fn print_metrics_comparison(bm25: &EvaluationMetrics, knn: &EvaluationMetrics) {
    println!("\n=== BM25 vs KNN (side by side) ===\n");
    println!("  Metric          {:>10}   {:>10}", "BM25", "KNN");
    println!(
        "  NDCG@10       {:>12.4} {:>12.4}",
        bm25.ndcg_at_10, knn.ndcg_at_10
    );
    println!("  MRR           {:>12.4} {:>12.4}", bm25.mrr, knn.mrr);
    println!("  MAP           {:>12.4} {:>12.4}", bm25.map, knn.map);
    println!(
        "  Recall@20     {:>12.4} {:>12.4}",
        bm25.recall_at_20, knn.recall_at_20
    );
    println!(
        "  Precision@10  {:>12.4} {:>12.4}",
        bm25.precision_at_10, knn.precision_at_10
    );
    println!(
        "  Queries       {:>12}   {:>10}",
        bm25.num_queries, knn.num_queries
    );
}

/// Semantic (graph-KNN) search-quality evaluation, reported side by side with
/// BM25 on the same query set.
///
/// MODEL-GATED: `#[ignore]` (needs a cached embedding model + the cuda feature,
/// exactly like the rmc-server model tests) AND it soft-skips with an early
/// `return` when the embedding generator can't be constructed
/// (`setup_semantic_eval` returns `Ok(None)`). It compiles and links without a
/// model present; a normal `cargo test` skips it (ignored) and the BM25
/// `test_search_quality_evaluation` above is left untouched.
#[tokio::test]
#[ignore = "model-required: needs a cached embedding model + cuda feature"]
async fn test_semantic_vs_bm25_evaluation() {
    println!("\n=== Semantic (graph-KNN) vs BM25 Evaluation ===\n");

    let test_queries = load_test_queries().expect("Failed to load test queries");
    println!("📝 Loaded {} test queries", test_queries.len());

    // ----- Semantic (graph-KNN) leg, model-gated -----
    let workspace_root = eval_workspace_root();
    let ctx = match setup_semantic_eval(&workspace_root)
        .await
        .expect("semantic eval setup must not hard-fail")
    {
        Some(ctx) => ctx,
        None => {
            // No embedding model in this build/environment — soft-skip, mirroring
            // the rmc-server model tests.
            eprintln!(
                "skipping semantic eval: embedding generator for `{SEMANTIC_EVAL_PROFILE}` \
                 unavailable (needs the cuda feature + a cached model)"
            );
            return;
        }
    };

    println!("\n🔬 Running semantic (graph-KNN) evaluation...\n");
    let (knn_metrics, knn_query_evals) = evaluate_semantic_search(&ctx, &test_queries)
        .await
        .expect("semantic evaluation failed");
    print_metrics("KNN", &knn_metrics);
    print_per_query(&knn_query_evals);

    // ----- BM25 leg on the same query set, for comparison -----
    println!("\n🔬 Running BM25 evaluation for comparison...\n");
    let bm25_search = setup_bm25_search()
        .await
        .expect("Failed to setup BM25 search");
    let (bm25_metrics, _bm25_query_evals) = evaluate_bm25_search(&bm25_search, &test_queries)
        .await
        .expect("BM25 evaluation failed");
    print_metrics("BM25", &bm25_metrics);

    // ----- Side-by-side report -----
    print_metrics_comparison(&bm25_metrics, &knn_metrics);

    // Sanity floor only: with a real model the KNN leg must surface SOME
    // relevant item for at least one query (i.e. it isn't returning empty or
    // entirely-irrelevant rankings). Precise per-leg quality thresholds are
    // distribution- and corpus-specific and must be calibrated from a live run.
    let knn_found_any = knn_query_evals.iter().any(|e| e.num_relevant_found > 0);
    assert!(
        knn_found_any,
        "graph-KNN leg surfaced no relevant items across the whole query set — \
         likely a snapshot/embedding wiring regression, not a tuning issue"
    );

    // TODO(model-run): once measured against a live cached model on this corpus,
    // pin per-leg quality targets here (e.g. KNN NDCG@10 / Recall@20 floors, and
    // whether KNN is expected to beat BM25 on the semantic-phrasing queries).
    // Thresholds are intentionally omitted until a real run produces them so the
    // gated test cannot bake in fabricated numbers.
}
