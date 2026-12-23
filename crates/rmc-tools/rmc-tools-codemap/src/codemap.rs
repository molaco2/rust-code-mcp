//! Codemap endpoint family.
//!
//! Bridge between the `#[tool]` method in `rmc-server` and the
//! algorithm core in `rmc-graph-codemap`. Validates params, runs the
//! readiness gate, and resolves seeds either via qualified-name lookup
//! (explicit seeds) or, for a prompt, by fusing BM25 chunk hits (snapped to
//! graph items via `resolve_search_hits_to_node_scores`) with graph KNN hits
//! from `semantic_search` into a `(NodeId, score)` seed list. It then calls
//! `build_codemap_with_reranker` and serializes the result per `format`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_engine_search::QueryReading;
use rmc_graph_codemap::EmbeddingPolicy;
use rmc_graph_model::NodeId;
use rmc_graph_similarity::{
    EngineReranker, MemoizedQueryVectorCache, MissingPolicy, PreResolvedQueryVector,
    QueryVectorCache, load_cached_query_vector,
};
use rmc_graph_store::OpenedSnapshot;
use rmc_indexing::indexing::open_bm25_search;
use rmc_runtime::project_paths::ProjectPaths;
use rmc_runtime::readiness::{
    ReadinessEvidence, SessionSource, SnapshotRead, VerifiedSnapshotProbe,
};
use rmc_runtime::{
    EnsureGraphReady, RuntimeState, SearchRuntimeCache, SetupReason, SetupRequired,
    ensure_bm25_fresh,
};
use rmcp::{ErrorData as McpError, model::CallToolResult};

use crate::params::CodemapFormat;
use crate::response::*;

/// Bridge between the `#[tool]` method in `rmc-server` and the
/// algorithm core in `rmc-graph-codemap`.
///
/// Validates params, runs the readiness gate, resolves seeds either via
/// qualified-name lookup (explicit) or by fusing BM25 + graph-KNN hits into a
/// `(NodeId, score)` list (prompt), calls `build_codemap_with_reranker`, and
/// serializes the result per `format`.
///
/// Default caps: `max_nodes=30` (cap 500), `depth=3` (cap 5),
/// `max_incoming_per_node=8`, `embedding_policy="no_rerank"`,
/// `format="json"`, `include_snippets=false`, `include_tests=false`.
/// `top_k_seeds` defaults to 20, and prompt-derived seeds are bounded against
/// `max_nodes` inside `build_codemap_with_reranker` (reserving BFS headroom
/// when `depth > 0`).
#[allow(clippy::too_many_arguments)]
pub async fn handle_build_codemap(
    directory: &str,
    task_prompt: Option<&str>,
    embedding_profile: Option<&str>,
    seed_qualified_names: Option<&[String]>,
    max_nodes: Option<usize>,
    depth: Option<u8>,
    max_incoming_per_node: Option<usize>,
    embedding_policy: Option<&str>,
    format: Option<CodemapFormat>,
    include_snippets: Option<bool>,
    include_tests: Option<bool>,
    allow_full_embed: Option<bool>,
    runtime: &RuntimeState,
    workspace_locks: &rmc_runtime::WorkspaceLockRegistry,
    search_cache: Option<&SearchRuntimeCache>,
) -> Result<CallToolResult, McpError> {
    use rmc_graph_codemap::CodemapOptions;

    // ---------- validate ----------
    let trimmed_prompt = task_prompt.map(str::trim).filter(|s| !s.is_empty());
    let has_seeds = seed_qualified_names.is_some_and(|s| !s.is_empty());
    if trimmed_prompt.is_none() && !has_seeds {
        return Err(McpError::invalid_params(
            "either `task_prompt` or non-empty `seed_qualified_names` must be provided",
            None,
        ));
    }

    let policy = match embedding_policy.map(str::trim).unwrap_or("no_rerank") {
        "no_rerank" => EmbeddingPolicy::NoRerank,
        "cached_only" => EmbeddingPolicy::UseCachedOnly,
        "compute_missing" => EmbeddingPolicy::ComputeMissing,
        other => {
            return Err(McpError::invalid_params(
                format!(
                    "unknown embedding_policy `{other}`; expected `no_rerank` | `cached_only` | `compute_missing`"
                ),
                None,
            ));
        }
    };

    // `format` is a schema enum (TM-08): an unknown spelling is rejected while
    // the request is deserialized, so nothing is left to validate here.
    let format_choice = format.unwrap_or_default();

    let max_nodes = max_nodes
        .unwrap_or(rmc_graph_codemap::DEFAULT_CODEMAP_MAX_NODES)
        .clamp(1, 500);
    let depth = depth.unwrap_or(3).min(5);
    let max_incoming_per_node = max_incoming_per_node.unwrap_or(8);
    let include_snippets = include_snippets.unwrap_or(false);
    let include_tests = include_tests.unwrap_or(false);

    let dir_path = Path::new(directory);
    // On-point slice 1 (proposal 7.7.1): one `workspace_not_found` error for a path that cannot be
    // opened, as in `discover` and `observe`.
    let workspace = runtime
        .admit_workspace(dir_path)
        .map_err(|error| workspace_not_found(directory, &error))?;
    let ensured = runtime
        .ensure_graph_ready_with_locks(workspace_locks, &workspace, dir_path, false, None)
        .await
        .map_err(internal_error("ensure_graph_ready"))?;
    let opts = CodemapOptions {
        max_nodes,
        depth,
        top_k_seeds: 20,
        max_incoming_per_node,
        embedding_policy: policy,
        include_snippets,
        include_tests,
    };

    let request = CodemapRead {
        directory: directory.to_owned(),
        task_prompt: trimmed_prompt.map(str::to_owned),
        embedding_profile: embedding_profile.map(str::to_owned),
        seed_qualified_names: seed_qualified_names.map(<[String]>::to_vec),
        policy,
        opts,
        format_choice,
        allow_full_embed,
        graph_setup: None,
        graph_build_error: None,
        verified: None,
    };
    let services = CodemapServices {
        workspace: &workspace,
        runtime,
        workspace_locks,
        search_cache,
    };
    let result = match ensured {
        EnsureGraphReady::Busy { message, .. } => {
            workspace_busy_refusal_result(directory, message)?
        }
        EnsureGraphReady::RecoveryRequired { message, .. } => {
            workspace_recovery_required_result(directory, &message)?
        }
        EnsureGraphReady::TimedOut {
            timeout_secs,
            message,
            ..
        } => ReadinessRefusal::auto_prepare_timed_out(directory, timeout_secs, message)
            .into_tool_result()?,
        EnsureGraphReady::Ready {
            guard, verified, ..
        } => {
            request
                .with_verified(verified)
                .execute(guard, false, services)
                .await?
        }
        EnsureGraphReady::BuildFailed { guard, error } => {
            request
                .with_build_error(format!("{error:#}"))
                .execute(guard, false, services)
                .await?
        }
        EnsureGraphReady::PendingOrInterrupted { guard } => {
            request.execute(guard, true, services).await?
        }
        EnsureGraphReady::SetupRequired { guard, setup } => {
            request
                .with_setup(setup)
                .execute(guard, false, services)
                .await?
        }
    };
    Ok(crate::wire::finalize_codemap_result(result))
}

/// Borrowed workspace/runtime services used to execute one admitted codemap
/// request under its read lock.
struct CodemapServices<'a> {
    workspace: &'a rmc_workspace_fs::WorkspaceFs,
    runtime: &'a RuntimeState,
    workspace_locks: &'a rmc_runtime::WorkspaceLockRegistry,
    search_cache: Option<&'a SearchRuntimeCache>,
}

/// One codemap request past validation, run under its read guard.
struct CodemapRead {
    directory: String,
    task_prompt: Option<String>,
    embedding_profile: Option<String>,
    seed_qualified_names: Option<Vec<String>>,
    policy: EmbeddingPolicy,
    opts: rmc_graph_codemap::CodemapOptions,
    format_choice: CodemapFormat,
    allow_full_embed: Option<bool>,
    graph_setup: Option<SetupRequired>,
    graph_build_error: Option<String>,
    verified: Option<VerifiedSnapshotProbe>,
}

impl CodemapRead {
    fn with_verified(mut self, verified: Option<VerifiedSnapshotProbe>) -> Self {
        self.verified = verified;
        self
    }

    fn with_setup(mut self, setup: SetupRequired) -> Self {
        self.graph_setup = Some(setup);
        self
    }

    fn with_build_error(mut self, error: String) -> Self {
        self.graph_build_error = Some(error);
        self
    }

    async fn execute(
        mut self,
        mut workspace_lock: rmc_runtime::WorkspaceLockGuard,
        is_pending: bool,
        services: CodemapServices<'_>,
    ) -> Result<CallToolResult, McpError> {
        let has_seeds = self
            .seed_qualified_names
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        if self.task_prompt.is_some() && !has_seeds && !is_pending {
            let bm25_paths = ProjectPaths::from_workspace_bm25(services.workspace);
            let cache = services
                .search_cache
                .unwrap_or_else(|| services.runtime.search_cache());
            let bm25_outcome = ensure_bm25_fresh(
                workspace_lock,
                services.workspace_locks,
                services.runtime.artifact_root(),
                &bm25_paths.tantivy_rel,
                services.runtime.build_input_policy(),
                cache,
            )
            .await
            .map_err(internal_error("ensure_bm25_fresh"))?;
            if bm25_outcome.lock_reacquired() {
                self.verified = None;
            }
            workspace_lock = bm25_outcome.into_guard();
        }

        // P10 R5/R6: readiness, seeds, the build (its embedding rerank driven
        // here) and the format run on a blocking thread owning the read guard.
        let (runtime, search_cache) = (services.runtime.clone(), services.search_cache.cloned());
        workspace_lock
            .run_read(move |guard| async move {
                self.run(&guard, &runtime, search_cache.as_ref()).await
            })
            .await
            .map_err(|error| read_error("build_codemap read", error))?
    }
    async fn run(
        mut self,
        guard: &rmc_runtime::WorkspaceLockGuard,
        runtime: &RuntimeState,
        search_cache: Option<&SearchRuntimeCache>,
    ) -> Result<CallToolResult, McpError> {
        let dir_path = Path::new(&self.directory);
        let backend = match self.policy {
            EmbeddingPolicy::NoRerank => None,
            EmbeddingPolicy::UseCachedOnly | EmbeddingPolicy::ComputeMissing => Some(
                rmc_runtime::project_paths::resolve_embedding_backend_for_mcp(
                    self.embedding_profile.as_deref(),
                    dir_path,
                )
                .map_err(|msg| McpError::invalid_params(msg, None))?,
            ),
        };
        let paths = ProjectPaths::from_workspace_bm25(guard.workspace_root());
        let evidence = ReadinessEvidence::observe_with_probe(
            runtime,
            guard,
            SessionSource::Observe,
            Some(&paths),
            self.verified.take(),
        )
        .map_err(internal_error("workspace_graph_store"))?;
        let read = SnapshotRead::new(guard, evidence).map_err(internal_error("snapshot_read"))?;
        let freshness = read.session().freshness;
        let readiness = match backend.as_ref() {
            Some(backend) => read.assess(backend),
            None => read.assess_without_embeddings(),
        };
        self.respond(
            &readiness,
            guard.workspace_root(),
            backend.as_ref(),
            &paths,
            runtime,
            search_cache,
        )
        .await
        .map(|result| crate::graph::with_session_freshness(freshness, result))
    }

    async fn respond(
        self,
        readiness: &rmc_runtime::readiness::Readiness<'_>,
        root: &rmc_workspace_fs::WorkspaceFs,
        backend: Option<&EmbeddingBackend>,
        paths: &rmc_runtime::project_paths::ProjectPaths,
        runtime: &RuntimeState,
        search_cache: Option<&SearchRuntimeCache>,
    ) -> Result<CallToolResult, McpError> {
        use rmc_graph_codemap::{CodemapOptions, build_codemap_with_reranker};
        let Self {
            directory,
            task_prompt,
            embedding_profile,
            seed_qualified_names,
            policy,
            opts,
            format_choice,
            allow_full_embed,
            graph_setup,
            graph_build_error,
            verified: _,
        } = self;
        let (directory, dir_path) = (directory.as_str(), Path::new(&directory));
        let (trimmed_prompt, seed_qualified_names) =
            (task_prompt.as_deref(), seed_qualified_names.as_deref());
        let mut pre_diagnostics: Vec<String> = readiness.diagnostics.clone();
        if policy == EmbeddingPolicy::NoRerank
            && let Some(profile) = embedding_profile
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            pre_diagnostics.push(format!(
                "embedding_profile `{profile}` ignored because embedding_policy is \
                 `no_rerank` (pass embedding_policy=\"cached_only\" or \
                 \"compute_missing\" to use embeddings)"
            ));
        }
        let has_explicit_seeds = seed_qualified_names.is_some_and(|s| !s.is_empty());
        // Missing snapshot: nothing to build from, either path.
        let Some(snap) = readiness.snapshot else {
            if let Some(setup) = graph_setup.as_ref() {
                return ReadinessRefusal::requires_unit_inputs(directory, setup).into_tool_result();
            }
            let reason = match (readiness.unavailable_reason(), graph_build_error.as_deref()) {
                (Some(unavailable), Some(build_error)) => {
                    Some(format!("{unavailable}; auto-prepare failed: {build_error}"))
                }
                (Some(unavailable), None) => Some(unavailable.to_owned()),
                (None, Some(build_error)) => Some(format!(
                    "no hypergraph snapshot for this workspace; auto-prepare failed: {build_error}"
                )),
                (None, None) => None,
            };
            return ReadinessRefusal::requires_hypergraph_with_reason(directory, reason.as_deref())
                .into_tool_result();
        };
        let fresh = readiness.is_fresh();
        // Prompt-derived seeds need a fresh snapshot (BM25 snapping + KNN both rely on
        // spans that match current source). Explicit seeds may still build on a stale
        // snapshot, with a diagnostic and no embedding rerank.
        if !fresh && !has_explicit_seeds {
            if let Some(setup) = graph_setup.as_ref()
                && !matches!(setup.reason, SetupReason::MissingInputs)
            {
                return ReadinessRefusal::requires_unit_inputs(directory, setup).into_tool_result();
            }
            if let Some(refusal) = readiness_refusal(readiness, directory) {
                return refusal.into_tool_result();
            }
        }

        let skip_cached_only_empty = fresh
            && policy == EmbeddingPolicy::UseCachedOnly
            && readiness.embedded_items_for_profile == 0;
        if skip_cached_only_empty {
            let profile_name = backend
                .map(|b| b.profile.name())
                .unwrap_or(rmc_runtime::defaults::AUTOMATIC_EMBEDDING_PROFILE);
            let fallback = if has_explicit_seeds {
                "skipping embedding rerank and using graph scoring only"
            } else {
                "skipping KNN and rerank; using BM25-only seeding"
            };
            pre_diagnostics.push(format!(
                "no cached embeddings for profile `{profile_name}` (`cached_only`); \
                 {fallback} (run workspace(action=\"prepare\", embed_items=true, \
                 embedding_profile=\"{profile_name}\") to populate)"
            ));
        }

        // ---------- build ----------
        // Force `NoRerank` on a stale snapshot or empty `cached_only` cache so
        // `build_codemap` omits the "no reranker provided" diagnostic when
        // embedding is intentionally skipped.
        let effective_policy = if !fresh || skip_cached_only_empty {
            EmbeddingPolicy::NoRerank
        } else {
            policy
        };
        let opts = CodemapOptions {
            embedding_policy: effective_policy,
            ..opts
        };

        let query_cache: Option<Arc<dyn QueryVectorCache>> =
            (effective_policy != EmbeddingPolicy::NoRerank).then(|| {
                Arc::new(MemoizedQueryVectorCache::new(
                    rmc_runtime::ArtifactQueryVectors::new(runtime.artifact_root().clone()),
                )) as Arc<dyn QueryVectorCache>
            });

        let codemap = if let Some(names) = seed_qualified_names.filter(|names| !names.is_empty()) {
            // ----- explicit-seeds branch (rerank when fresh & enabled) -----
            let reranker = resolve_codemap_reranker_with_cache(
                effective_policy,
                RerankerContext {
                    backend,
                    root,
                    dir_path,
                    readiness,
                    search_cache,
                    prompt: trimmed_prompt,
                    query_cache,
                    allow_full_embed,
                },
                None,
            )?;
            build_codemap_with_reranker(
                snap,
                trimmed_prompt,
                Some(names),
                None,
                &opts,
                &pre_diagnostics,
                reranker.as_ref().map(as_dyn),
            )
            .await
            .map_err(internal_error("build_codemap"))?
        } else {
            // ----- prompt-only branch (fresh guaranteed by readiness gate) -----
            let prompt = trimmed_prompt.ok_or_else(|| {
                McpError::invalid_params(
                    "build_codemap requires `task_prompt` or `seed_qualified_names`",
                    None,
                )
            })?;
            let k = opts.top_k_seeds.saturating_mul(3);
            let roles =
                rmc_graph_roles::RoleMap::for_snapshot(snap).map_err(internal_error("role_map"))?;
            let role_filter = opts.role_filter();

            // Leg 1: BM25 chunk hits -> SeedHit -> role-filtered canonical
            // NodeId scores via adaptive window so filtered-out test hits
            // never starve `top_k_seeds` (best effort on missing/err index).
            let bm25 = collect_bm25_seed_scores(
                runtime,
                paths,
                snap,
                prompt,
                opts.top_k_seeds,
                role_filter,
            )?;
            if let Some(error) = &bm25.query_error {
                pre_diagnostics.push(format!("BM25 seeds unavailable: {error}"));
            }
            if let Some(QueryReading::PlainTerms(terms)) = &bm25.reading {
                pre_diagnostics.push(format!(
                    "BM25 read the prompt as the plain terms `{terms}` (the query parser rejected its syntax)"
                ));
            }
            if bm25.over_fetch.stopped_at_max {
                let suffix = if bm25.excluded_count > 0 {
                    format!(
                        ", {} test item(s) excluded by include_tests=false",
                        bm25.excluded_count
                    )
                } else {
                    String::new()
                };
                pre_diagnostics.push(format!(
                    "BM25 seed scan reached {}-hit window cap ({} eligible item(s){suffix})",
                    bm25.over_fetch.window,
                    bm25.scores.len(),
                ));
            }

            // Leg 2: semantic KNN hits (only when policy uses embeddings).
            let knn = if let Some(requested_knn) =
                codemap_knn_missing_policy(effective_policy, allow_full_embed)
            {
                let backend = backend.ok_or_else(|| {
                    McpError::internal_error(
                        "build_codemap embedding policy required a resolved backend",
                        None,
                    )
                })?;
                run_codemap_knn_leg(
                    KnnLegContext {
                        snap,
                        readiness,
                        root,
                        dir_path,
                        backend,
                        search_cache,
                        query_cache: query_cache.as_deref(),
                        top_k: k,
                        requested_missing_policy: requested_knn,
                        role_filter,
                    },
                    prompt,
                )
                .await?
            } else {
                KnnSeedResolution::default()
            };
            if let Some(d) = knn.diagnostic {
                pre_diagnostics.push(d);
            }

            // Merge the two legs into a unified canonical NodeId seed-score map:
            // deduplicate compilation copies per leg, min-max normalize each leg
            // to [0,1] by its own max, then sum (agreement boosts a node).
            let node_seeds = merge_seed_scores(
                bm25.scores,
                knn.hits.iter().map(|h| (h.node_id, h.score)),
                |id| roles.representative(id),
            );
            if node_seeds.is_empty()
                && !opts.include_tests
                && (bm25.excluded_count > 0 || knn.excluded_count > 0)
            {
                pre_diagnostics.push(format!(
                    "no non-test seeds matched (excluded by include_tests=false: {} BM25, \
                     {} KNN test/test-support item(s)); pass include_tests=true to include tests",
                    bm25.excluded_count, knn.excluded_count,
                ));
            }

            let reranker = resolve_codemap_reranker_with_cache(
                effective_policy,
                RerankerContext {
                    backend,
                    root,
                    dir_path,
                    readiness,
                    search_cache,
                    prompt: Some(prompt),
                    query_cache,
                    allow_full_embed,
                },
                knn.generator,
            )?;
            build_codemap_with_reranker(
                snap,
                Some(prompt),
                None,
                Some(&node_seeds),
                &opts,
                &pre_diagnostics,
                reranker.as_ref().map(as_dyn),
            )
            .await
            .map_err(internal_error("build_codemap"))?
        };

        // ---------- format ----------
        crate::wire::format_codemap_result(format_choice, &codemap)
    }
}

/// Outcome of adaptive BM25 seed retrieval and role-filtered graph snapping.
#[derive(Debug, Default)]
struct Bm25SeedResolution {
    scores: HashMap<NodeId, f32>,
    over_fetch: rmc_graph_roles::OverFetch,
    excluded_count: usize,
    /// Why BM25 gave no seeds or fewer than it could: the index did not open, the prompt has no
    /// included term, or a read failed (the seeds read before it are kept).
    query_error: Option<String>,
    /// How BM25 read the prompt; `None` when it was not read.
    reading: Option<QueryReading>,
}

/// Collect role-filtered BM25 seed scores using an adaptive window so
/// filtered-out `#[cfg(test)]` hits never starve `top_k_seeds`.
fn collect_bm25_seed_scores(
    runtime: &RuntimeState,
    paths: &ProjectPaths,
    snap: &OpenedSnapshot,
    prompt: &str,
    top_k_seeds: usize,
    role_filter: rmc_graph_roles::RoleFilter,
) -> Result<Bm25SeedResolution, McpError> {
    let unread = |query_error: String| Bm25SeedResolution {
        query_error: Some(query_error),
        ..Bm25SeedResolution::default()
    };
    let bm25 = match runtime
        .open_tantivy_root(&paths.tantivy_rel)
        .and_then(|root| open_bm25_search(root).map_err(Into::into))
    {
        Ok(bm25) => bm25,
        Err(error) => {
            return Ok(unread(format!(
                "the BM25 index could not be opened: {error:#}"
            )));
        }
    };
    let reading = match bm25.query_reading(prompt) {
        Ok(reading) => reading,
        Err(refusal) => return Ok(unread(refusal.to_string())),
    };
    let fetch = |window: usize| {
        bm25.search(prompt, window).map(|rows| {
            rows.into_iter()
                .map(|(_, score, chunk)| rmc_graph_codemap::SeedHit {
                    file_path: chunk.context.file_path,
                    line_start: chunk.context.line_start as u32,
                    line_end: chunk.context.line_end as u32,
                    score,
                })
                .collect()
        })
    };
    let resolution = resolve_bm25_seed_scores_adaptive(snap, top_k_seeds, role_filter, fetch)?;
    Ok(Bm25SeedResolution {
        reading: Some(reading),
        ..resolution
    })
}

/// Resolve `fetch(window)` BM25 hits through `adaptive_window` under
/// `role_filter`, growing past filtered-out test hits up to `BM25_WINDOW_MAX`.
/// A failed read keeps the seeds of the windows read before it and reports the failure.
fn resolve_bm25_seed_scores_adaptive<E: std::fmt::Display>(
    snap: &OpenedSnapshot,
    top_k_seeds: usize,
    role_filter: rmc_graph_roles::RoleFilter,
    fetch: impl FnMut(usize) -> Result<Vec<rmc_graph_codemap::SeedHit>, E>,
) -> Result<Bm25SeedResolution, McpError> {
    let mut last_resolved: Option<rmc_graph_codemap::ResolvedSearchSeeds> = None;
    let mut resolve_error: Option<McpError> = None;
    let (hits, over_fetch, failure) = rmc_graph_roles::adaptive_window(
        top_k_seeds,
        rmc_graph_roles::BM25_WINDOW_MAX,
        fetch,
        |hits| match rmc_graph_codemap::resolve_search_hits_to_node_scores(snap, hits, role_filter)
        {
            Ok(resolved) => {
                let count = resolved.scores.len();
                last_resolved = Some(resolved);
                count
            }
            Err(err) => {
                resolve_error = Some(internal_error("resolve_search_hits_to_node_scores")(err));
                top_k_seeds
            }
        },
    );
    if let Some(err) = resolve_error {
        return Err(err);
    }
    let resolved = if !over_fetch.exhausted
        && let Some(resolved) = last_resolved
    {
        resolved
    } else {
        rmc_graph_codemap::resolve_search_hits_to_node_scores(snap, &hits, role_filter)
            .map_err(internal_error("resolve_search_hits_to_node_scores"))?
    };
    Ok(Bm25SeedResolution {
        scores: resolved.scores,
        over_fetch,
        excluded_count: resolved.excluded_count,
        query_error: failure.map(|error| format!("a BM25 read failed: {error}")),
        reading: None,
    })
}

/// Outcome of Leg 2 semantic KNN prompt seeding.
#[derive(Default)]
struct KnnSeedResolution {
    hits: Vec<rmc_graph_similarity::NodeHit>,
    excluded_count: usize,
    diagnostic: Option<String>,
    generator: Option<EmbeddingGenerator>,
}

/// Borrowed execution context for Leg 2 semantic KNN prompt seeding.
struct KnnLegContext<'a> {
    snap: &'a OpenedSnapshot,
    readiness: &'a rmc_runtime::readiness::Readiness<'a>,
    root: &'a rmc_workspace_fs::WorkspaceFs,
    dir_path: &'a Path,
    backend: &'a EmbeddingBackend,
    search_cache: Option<&'a SearchRuntimeCache>,
    query_cache: Option<&'a dyn QueryVectorCache>,
    top_k: usize,
    requested_missing_policy: MissingPolicy,
    role_filter: rmc_graph_roles::RoleFilter,
}

/// Borrowed runtime context for constructing a codemap [`EngineReranker`].
struct RerankerContext<'a> {
    backend: Option<&'a EmbeddingBackend>,
    root: &'a rmc_workspace_fs::WorkspaceFs,
    dir_path: &'a Path,
    readiness: &'a rmc_runtime::readiness::Readiness<'a>,
    search_cache: Option<&'a SearchRuntimeCache>,
    prompt: Option<&'a str>,
    query_cache: Option<Arc<dyn QueryVectorCache>>,
    allow_full_embed: Option<bool>,
}

/// Resolve the Leg 2 KNN and reranker [`MissingPolicy`] for a codemap
/// [`EmbeddingPolicy`].
///
/// - [`EmbeddingPolicy::NoRerank`] disables KNN and reranking (`None`).
/// - [`EmbeddingPolicy::UseCachedOnly`] always enforces
///   [`MissingPolicy::CachedOnly`], taking precedence over `allow_full_embed`
///   so cached-only requests never compute embeddings.
/// - [`EmbeddingPolicy::ComputeMissing`] delegates to
///   [`rmc_runtime::readiness::requested_missing_policy`].
fn codemap_knn_missing_policy(
    policy: EmbeddingPolicy,
    allow_full_embed: Option<bool>,
) -> Option<MissingPolicy> {
    match policy {
        EmbeddingPolicy::NoRerank => None,
        EmbeddingPolicy::UseCachedOnly => Some(MissingPolicy::CachedOnly),
        EmbeddingPolicy::ComputeMissing => Some(rmc_runtime::readiness::requested_missing_policy(
            allow_full_embed,
        )),
    }
}

/// Execute Leg 2 semantic KNN prompt seeding on a fresh snapshot.
async fn run_codemap_knn_leg(
    ctx: KnnLegContext<'_>,
    prompt: &str,
) -> Result<KnnSeedResolution, McpError> {
    let knn_missing_policy = ctx
        .readiness
        .knn_policy(ctx.requested_missing_policy)
        .ok_or_else(|| {
            McpError::internal_error(
                "build_codemap readiness was fresh but produced no KNN missing policy",
                None,
            )
        })?;
    let cached_query = ctx
        .query_cache
        .and_then(|cache| load_cached_query_vector(ctx.backend, prompt, cache));
    let needs_generator = !matches!(knn_missing_policy, MissingPolicy::CachedOnly)
        || (ctx.top_k > 0 && cached_query.is_none());
    let generator = if needs_generator {
        Some(embedding_generator_for_backend(
            ctx.search_cache,
            ctx.root,
            ctx.dir_path,
            ctx.backend,
        )?)
    } else {
        None
    };
    let knn_opts = rmc_graph_similarity::KnnOptions {
        top_k: ctx.top_k,
        missing_policy: knn_missing_policy,
        exclude: Vec::new(),
        crate_filter: None,
        kind_filter: None,
        roles: ctx.role_filter,
        snapshot_fresh: ctx.readiness.is_fresh(),
    };
    // Share prompt query vectors with `discover` and downstream `EngineReranker` (knn-eval step 0).
    let knn_output = rmc_graph_similarity::semantic_search_cached(
        ctx.snap,
        ctx.backend,
        generator.as_ref(),
        prompt,
        &knn_opts,
        ctx.query_cache,
    )
    .await
    .map_err(|e| McpError::internal_error(format!("semantic_search: {e}"), None))?;
    let excluded_count =
        knn_output.stats.excluded_by_role.test + knn_output.stats.excluded_by_role.test_support;
    let diagnostic = rmc_runtime::readiness::cost_gate_diagnostic(&knn_output.stats);
    Ok(KnnSeedResolution {
        hits: knn_output.hits,
        excluded_count,
        diagnostic,
        generator,
    })
}

fn resolve_codemap_reranker_with_cache(
    policy: EmbeddingPolicy,
    ctx: RerankerContext<'_>,
    cached_generator: Option<EmbeddingGenerator>,
) -> Result<Option<EngineReranker>, McpError> {
    // Only fresh snapshots may embed/rerank.
    if !ctx.readiness.is_fresh() {
        return Ok(None);
    }
    if policy == EmbeddingPolicy::UseCachedOnly && ctx.readiness.embedded_items_for_profile == 0 {
        return Ok(None);
    }
    let Some(missing_policy) = codemap_knn_missing_policy(policy, ctx.allow_full_embed) else {
        return Ok(None);
    };
    let backend = ctx.backend.cloned().ok_or_else(|| {
        McpError::internal_error(
            "build_codemap reranker required a resolved embedding backend",
            None,
        )
    })?;
    let active_prompt = ctx.prompt.filter(|prompt| !prompt.is_empty());
    let pre_resolved_query = active_prompt.and_then(|prompt| {
        ctx.query_cache.as_deref().and_then(|cache| {
            load_cached_query_vector(&backend, prompt, cache).map(|vector| PreResolvedQueryVector {
                embedder_identity: backend.identity(),
                prompt: prompt.to_owned(),
                vector,
            })
        })
    });
    // `UseCachedOnly` without an uncached prompt only reads cached item and query
    // vectors and never calls `generator_for`, so avoid loading or caching an
    // unused generator.
    let has_uncached_prompt = active_prompt.is_some() && pre_resolved_query.is_none();
    let needs_generator = has_uncached_prompt || policy == EmbeddingPolicy::ComputeMissing;
    let generator = if !needs_generator {
        None
    } else {
        match cached_generator {
            Some(generator) => Some(generator),
            None => Some(embedding_generator_for_backend(
                ctx.search_cache,
                ctx.root,
                ctx.dir_path,
                &backend,
            )?),
        }
    };
    Ok(Some(EngineReranker {
        backend,
        generator,
        missing_policy,
        query_cache: ctx.query_cache,
        pre_resolved_query,
    }))
}

/// Coerce a concrete `&EngineReranker` to the trait object `build_codemap`
/// expects. A free fn (not a closure) so lifetime elision ties the input and
/// output references together.
fn as_dyn(r: &EngineReranker) -> &dyn rmc_graph_codemap::EmbeddingReranker {
    r
}

fn embedding_generator_for_backend(
    search_cache: Option<&SearchRuntimeCache>,
    root: &rmc_workspace_fs::WorkspaceFs,
    workspace: &Path,
    backend: &EmbeddingBackend,
) -> Result<EmbeddingGenerator, McpError> {
    let generator = match search_cache {
        Some(cache) => cache.get_or_create_generator_root(root, workspace, backend),
        None => EmbeddingGenerator::with_backend(backend.clone()).map_err(|e| e.to_string()),
    }
    .map_err(|e| {
        McpError::invalid_params(
            format!("Failed to initialize embedding generator: {e}"),
            None,
        )
    })?;
    Ok(generator)
}

/// Canonicalize one seed leg via `canonicalize` (retaining the max score per
/// representative so duplicate compilation copies never double-count) and
/// min-max normalize to `[0, 1]`.
fn normalize_seed_leg(
    scores: impl IntoIterator<Item = (NodeId, f32)>,
    canonicalize: &impl Fn(NodeId) -> NodeId,
) -> HashMap<NodeId, f32> {
    let mut deduped: HashMap<NodeId, f32> = HashMap::new();
    for (id, score) in scores {
        let rep = canonicalize(id);
        deduped
            .entry(rep)
            .and_modify(|existing| *existing = existing.max(score))
            .or_insert(score);
    }
    let max = deduped.values().copied().fold(0.0_f32, f32::max);
    let mut out: HashMap<NodeId, f32> = HashMap::new();
    if max > 0.0 {
        for (k, v) in deduped {
            out.insert(k, (v / max).clamp(0.0, 1.0));
        }
    }
    out
}

/// Canonicalize each leg via `canonicalize` (retaining the max score per
/// representative so duplicate compilation copies never double-count), min-max
/// normalize each leg to `[0, 1]` by its own max score, then sum per canonical
/// node (a node found by both legs is boosted). Returns a deterministic
/// `NodeId`-sorted `(NodeId, score)` vec.
fn merge_seed_scores(
    bm25: impl IntoIterator<Item = (NodeId, f32)>,
    knn: impl IntoIterator<Item = (NodeId, f32)>,
    canonicalize: impl Fn(NodeId) -> NodeId,
) -> Vec<(NodeId, f32)> {
    let b = normalize_seed_leg(bm25, &canonicalize);
    let k = normalize_seed_leg(knn, &canonicalize);
    let mut merged: HashMap<NodeId, f32> = HashMap::new();
    for (n, s) in b.into_iter().chain(k.into_iter()) {
        *merged.entry(n).or_insert(0.0) += s;
    }
    let mut out: Vec<(NodeId, f32)> = merged.into_iter().collect();
    out.sort_by_key(|(id, _)| *id);
    out
}

#[cfg(test)]
#[path = "../tests/codemap_tests.rs"]
mod tests;
