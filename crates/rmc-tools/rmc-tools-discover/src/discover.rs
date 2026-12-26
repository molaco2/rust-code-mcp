//! `discover` endpoint: read-only target discovery over the graph-only 67-5 substrate.

use crate::params::{
    ByContentKind, ByContentParams, DiscoverParams, DiscoverRequest, StructuralAggregateRole,
    StructuralParams, StructuralRole, StructuralSummaryParams, WorkspaceOverviewParams,
};
use crate::response::{
    ReadinessRefusal, json_result_with_lines, v2_internal_error, v2_read_error,
    v2_workspace_busy_refusal_result, v2_workspace_recovery_required_result,
};
use rmc_runtime::defaults::automatic_embedding_backend;
#[cfg(test)]
use rmc_runtime::project_paths::resolve_embedding_backend_for_mcp;
use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_with_registry};
use rmc_runtime::readiness::{
    ReadinessEvidence, SessionEvidence, SessionSource, SnapshotRead, VerifiedSnapshotProbe,
};
use rmc_runtime::{
    EnsureGraphReady, ReadFreshness, SearchRuntimeCache, SetupRequired, WorkspaceLockRegistry,
    ensure_bm25_fresh,
};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use std::path::PathBuf;
use std::time::Instant;

use rmc_tools_discover_navigation::discover::navigation;
use rmc_tools_discover_structure::discover::{structural, workspace_summary};
#[path = "discover_content_dispatch.rs"]
mod content_search;
#[path = "discover_limits.rs"]
pub mod limits;
pub use limits::{
    DISCOVER_DENSE_DEFAULT_LIMIT, DISCOVER_HIGH_DENSITY_DEFAULT_LIMIT, default_discover_limit,
    DISCOVER_VECTOR_MAX_LIMIT, discover_max_limit, discover_page, discover_page_clamped,
};
use rmc_tools_discover_model::discover::{model, response};
use rmc_tools_discover_model::structural_role_name;
use rmc_tools_discover_similarity::discover::similarity;

use content_search::by_content;
pub(crate) use model::DiscoverDiagnostic;
use navigation::{by_attribute, by_signature, list_contents, lookup};
use response::{
    deduplicate_readiness_setup_actions, discover_readiness, empty_response, finalize_response,
    response_needs_readiness, suppress_default_embedding_nudge,
};
use similarity::{cluster, similar_to};
use structural::structural;
use workspace_summary::{structural_summary, workspace_overview};

/// Dispatch the canonical `discover` verb using an explicit fresh session context.
pub async fn discover(
    params: DiscoverParams,
    runtime: &rmc_runtime::RuntimeState,
    workspace_locks: &WorkspaceLockRegistry,
    search_cache: Option<&SearchRuntimeCache>,
) -> Result<CallToolResult, McpError> {
    discover_session(
        params,
        None,
        runtime,
        workspace_locks,
        search_cache,
        SessionSource::Given(SessionEvidence::fresh()),
    )
    .await
}

/// Dispatch the canonical `discover` verb with a caller-supplied [`ReadFreshness`] override.
pub async fn discover_with_freshness(
    params: DiscoverParams,
    runtime: &rmc_runtime::RuntimeState,
    workspace_locks: &WorkspaceLockRegistry,
    search_cache: Option<&SearchRuntimeCache>,
    freshness: ReadFreshness,
) -> Result<CallToolResult, McpError> {
    let session = SessionSource::Given(SessionEvidence::given(freshness));
    discover_session(
        params,
        None,
        runtime,
        workspace_locks,
        search_cache,
        session,
    )
    .await
}

/// The router's discover (P10 R6): observes pending/interrupted freshness under the request's
/// read guard, with zero Edit RAM or external-edit read-hooks.
pub async fn discover_observed(
    params: DiscoverParams,
    runtime: &rmc_runtime::RuntimeState,
    workspace_locks: &WorkspaceLockRegistry,
    search_cache: Option<&SearchRuntimeCache>,
) -> Result<CallToolResult, McpError> {
    discover_observed_with_request(params, None, runtime, workspace_locks, search_cache).await
}

/// [`discover_observed`] carrying the raw request JSON so `cursor_stale` errors attach a
/// validated runnable replay `fix` directly without router post-shaping.
pub async fn discover_observed_with_request(
    params: DiscoverParams,
    raw_request: Option<&serde_json::Value>,
    runtime: &rmc_runtime::RuntimeState,
    workspace_locks: &WorkspaceLockRegistry,
    search_cache: Option<&SearchRuntimeCache>,
) -> Result<CallToolResult, McpError> {
    discover_session(
        params,
        raw_request,
        runtime,
        workspace_locks,
        search_cache,
        SessionSource::Observe,
    )
    .await
}

async fn discover_session(
    DiscoverParams {
        workspace: directory,
        request,
        allow_stale_snapshot,
        include_coverage,
        mut pagination,
    }: DiscoverParams,
    raw_request: Option<&serde_json::Value>,
    runtime: &rmc_runtime::RuntimeState,
    workspace_locks: &WorkspaceLockRegistry,
    search_cache: Option<&SearchRuntimeCache>,
    session: SessionSource,
) -> Result<CallToolResult, McpError> {
    validate_discover_request(&request)?;
    // On-point slice 6a (proposal 12, one paging shape): a list position bound to the request
    // (its text without the paging) and, below, to the snapshot.
    let request_key = rmc_tools_common::list_cursor::request_key(&format!(
        "{request:?}|summary={:?}|include_coverage={include_coverage:?}",
        pagination.summary
    ));
    let build_cursor_fix =
        || raw_request.and_then(rmc_tools_common::list_cursor::discover_error_fix_from_request);
    let cursor_graph = match pagination.cursor.take() {
        Some(text) => {
            let cursor =
                rmc_tools_common::list_cursor::decode_with_lazy_fix(&text, build_cursor_fix)?;
            if cursor.request != request_key {
                return Err(rmc_tools_common::list_cursor::other_request_error());
            }
            // An offset or limit equal to the cursor's own is accepted; a different one is refused.
            rmc_tools_common::list_cursor::check_paging(
                &cursor,
                pagination.offset,
                pagination.limit,
            )?;
            pagination.offset = Some(cursor.offset);
            pagination.limit = Some(cursor.limit);
            Some(cursor.graph)
        }
        None => None,
    };
    // Only carry the raw request into the read closure when continuing a cursor, so ordinary
    // cursor-free requests neither clone the raw JSON nor run replay-fix validation.
    let cursor_raw_request = cursor_graph
        .is_some()
        .then(|| raw_request.cloned())
        .flatten();

    let started = Instant::now();
    let dir_path = PathBuf::from(&directory);
    // On-point slice 1 (proposal 7.7.1): a path that cannot be opened is a request error, before
    // any freshness gate.
    let workspace = runtime
        .admit_workspace(&dir_path)
        .map_err(|error| crate::response::workspace_not_found(&directory, &error))?;
    let allow_stale = allow_stale_snapshot.unwrap_or(false);
    let session_override = match &session {
        SessionSource::Given(evidence) => Some(evidence.freshness),
        SessionSource::Observe => None,
    };
    let wants_bm25 = matches!(
        &request,
        DiscoverRequest::ByContent(ByContentParams {
            kind: ByContentKind::Text | ByContentKind::Hybrid,
            ..
        })
    );
    let is_exact_literal = matches!(
        &request,
        DiscoverRequest::ByContent(ByContentParams {
            kind: ByContentKind::ExactLiteral,
            ..
        })
    );
    let is_text_only = matches!(
        &request,
        DiscoverRequest::ByContent(ByContentParams {
            kind: ByContentKind::Text,
            ..
        })
    );
    let is_hybrid = matches!(
        &request,
        DiscoverRequest::ByContent(ByContentParams {
            kind: ByContentKind::Hybrid,
            ..
        })
    );
    let needs_graph = !is_exact_literal && !is_text_only;
    // On-point slice 2 (proposal 8.5): a request that reads vectors names its profile in every
    // setup step, with `embed_items`, so the step works and loads no default local model. Validate
    // any explicit `embedding_profile` (including `workspace_overview`) before readiness work.
    let requested_profile = request_embedding_profile(&request);
    let resolved_profile = if request_reads_vectors(&request) || requested_profile.is_some() {
        Some(
            resolve_discover_backend(runtime, requested_profile.as_deref())?
                .profile
                .name()
                .to_string(),
        )
    } else {
        None
    };
    let semantic_profile = if request_reads_vectors(&request) {
        resolved_profile
    } else {
        None
    };

    let (mut workspace_lock, mut verified, graph_setup, graph_build_error, is_pending) =
        if needs_graph {
            let ensured = runtime
                .ensure_graph_ready_with_locks(
                    workspace_locks,
                    &workspace,
                    &dir_path,
                    allow_stale,
                    session_override,
                )
                .await
                .map_err(v2_internal_error("ensure_graph_ready"))?;
            match ensured {
                EnsureGraphReady::Ready {
                    guard, verified, ..
                } => (guard, verified, None, None, false),
                EnsureGraphReady::BuildFailed { guard, error } => {
                    (guard, None, None, Some(format!("{error:#}")), false)
                }
                EnsureGraphReady::PendingOrInterrupted { guard } => (guard, None, None, None, true),
                EnsureGraphReady::Busy { message, .. } => {
                    return v2_workspace_busy_refusal_result(&directory, message);
                }
                EnsureGraphReady::RecoveryRequired { message, .. } => {
                    return v2_workspace_recovery_required_result(&directory, &message);
                }
                EnsureGraphReady::TimedOut {
                    guard,
                    timeout_secs,
                    message,
                } => {
                    if !is_hybrid {
                        return ReadinessRefusal::auto_prepare_timed_out(
                            &directory,
                            timeout_secs,
                            message,
                        )
                        .with_setup_action(crate::response::SetupAction::workspace_prepare_for(
                            &directory,
                            semantic_profile.as_deref(),
                        ))
                        .into_v2_tool_result();
                    }
                    (guard, None, None, None, false)
                }
                EnsureGraphReady::SetupRequired { guard, setup } => {
                    (guard, None, Some(setup), None, false)
                }
            }
        } else {
            let guard = workspace_locks
                .lock_shared_root(&workspace, &dir_path)
                .await;
            let pending = session_override == Some(ReadFreshness::PendingOrInterrupted)
                || (runtime.workspace_locks().owns(&guard)
                    && runtime.observe_session(&guard).freshness
                        == ReadFreshness::PendingOrInterrupted);
            (guard, None, None, None, pending)
        };

    if wants_bm25 && !is_pending {
        let bm25_backend = automatic_embedding_backend();
        let bm25_paths = ProjectPaths::from_workspace(&workspace, &bm25_backend);
        let cache = search_cache.unwrap_or_else(|| runtime.search_cache());
        let bm25_outcome = ensure_bm25_fresh(
            workspace_lock,
            workspace_locks,
            runtime.artifact_root(),
            &bm25_paths.tantivy_rel,
            runtime.build_input_policy(),
            cache,
        )
        .await
        .map_err(v2_internal_error("ensure_bm25_fresh"))?;
        if bm25_outcome.lock_reacquired() {
            verified = None;
        }
        workspace_lock = bm25_outcome.into_guard();
    }

    let (runtime, search_cache) = (runtime.clone(), search_cache.cloned());
    let result = workspace_lock
        .run_read(move |guard| async move {
            let read = DiscoverRead {
                directory,
                request,
                include_coverage: include_coverage.unwrap_or(false),
                pagination,
                started,
                graph_setup,
                graph_build_error,
                verified,
                needs_graph,
                semantic_profile,
                request_key,
                cursor_graph,
                cursor_raw_request,
            };
            read.run(&guard, &runtime, search_cache.as_ref(), session)
                .await
        })
        .await
        .map_err(|error| v2_read_error("discover read", error))?;
    result
}

/// One discover request past admission, run under its read guard.
struct DiscoverRead {
    directory: String,
    request: DiscoverRequest,
    include_coverage: bool,
    pagination: crate::params::ListPaginationParams,
    started: Instant,
    graph_setup: Option<SetupRequired>,
    graph_build_error: Option<String>,
    /// Verified snapshot/fingerprint/input state carried out of `ensure_graph_ready` under the
    /// same held guard, avoiding duplicate snapshot open / fingerprint / `unit-inputs` parses.
    verified: Option<VerifiedSnapshotProbe>,
    /// The request reads the graph (every mode but text and exact-literal `by_content`).
    needs_graph: bool,
    /// The profile of a request that reads vectors, for its setup steps.
    semantic_profile: Option<String>,
    /// The request's cursor binding (`list_cursor::request_key`).
    request_key: String,
    /// The snapshot binding of the cursor the request continues, if any.
    cursor_graph: Option<String>,
    /// Raw request arguments carried only when `cursor_graph.is_some()`, so `cursor_stale` builds
    /// its replay `fix` lazily on the error path.
    cursor_raw_request: Option<serde_json::Value>,
}

impl DiscoverRead {
    async fn run(
        self,
        guard: &rmc_runtime::WorkspaceLockGuard,
        runtime: &rmc_runtime::RuntimeState,
        search_cache: Option<&SearchRuntimeCache>,
        session: SessionSource,
    ) -> Result<CallToolResult, McpError> {
        let Self {
            directory,
            request,
            include_coverage,
            pagination,
            started,
            graph_setup,
            graph_build_error,
            verified,
            needs_graph,
            semantic_profile,
            request_key,
            cursor_graph,
            cursor_raw_request,
        } = self;
        let dir_path = PathBuf::from(&directory);
        let (page, clamped_limit) = discover_page_clamped(&request, &pagination);
        let request_kind = discover_request_kind(&request);
        let (force_readiness, suppressed_profile_notice) = match &request {
            DiscoverRequest::WorkspaceOverview(WorkspaceOverviewParams {
                include_readiness: Some(false),
                embedding_profile: Some(profile),
                ..
            }) => (false, Some(profile.clone())),
            DiscoverRequest::WorkspaceOverview(WorkspaceOverviewParams {
                include_readiness,
                embedding_profile,
                ..
            }) => (
                include_readiness.unwrap_or(embedding_profile.is_some()),
                None,
            ),
            _ => (false, None),
        };
        let wants_bm25 = matches!(
            &request,
            DiscoverRequest::ByContent(ByContentParams {
                kind: ByContentKind::Text | ByContentKind::Hybrid,
                ..
            })
        );
        let observe_bm25 = wants_bm25 || force_readiness;
        let assess_embeddings = request_needs_embedding_readiness(&request) || force_readiness;
        let embedding_profile = request_embedding_profile(&request);
        let backend = resolve_discover_backend(runtime, embedding_profile.as_deref())?;
        let paths = ProjectPaths::from_workspace(guard.workspace_root(), &backend);
        let evidence = ReadinessEvidence::observe_with_probe(
            runtime,
            guard,
            session,
            observe_bm25.then_some(&paths),
            verified,
        )
        .map_err(v2_internal_error("workspace_graph_store"))?;
        let read =
            SnapshotRead::new(guard, evidence).map_err(v2_internal_error("snapshot_read"))?;
        let readiness = if assess_embeddings {
            read.assess(&backend)
        } else {
            read.assess_without_embeddings()
        };
        let SessionEvidence { freshness } = read.session().clone();
        let graph_key = rmc_tools_common::list_cursor::graph_key(readiness.snapshot);
        if cursor_graph
            .as_ref()
            .is_some_and(|expected| *expected != graph_key)
        {
            let cursor_fix = cursor_raw_request
                .as_ref()
                .and_then(rmc_tools_common::list_cursor::discover_error_fix_from_request);
            return Err(rmc_tools_common::list_cursor::stale_error_with_fix(
                cursor_fix,
            ));
        }

        if freshness == ReadFreshness::PendingOrInterrupted {
            let setup_action = crate::response::SetupAction::workspace_prepare_for(
                &directory,
                semantic_profile.as_deref(),
            );
            read.ensure_bm25_observed(runtime, &paths)
                .map_err(v2_internal_error("workspace_graph_store"))?;
            let full_readiness = read.assess(&backend);
            let reg = runtime.profile_registry();
            let mut readiness_view =
                discover_readiness(&full_readiness, &paths, &backend, &directory, reg);
            let mut response = empty_response(request_kind, directory, page);
            response
                .diagnostics
                .push(DiscoverDiagnostic::ReadFreshnessRefusal {
                    session_freshness: freshness,
                    setup_action,
                    message: "workspace has pending or interrupted edits not yet reflected in the published snapshot; discover refuses the last published graph until workspace(action=\"prepare\") refreshes it".to_string(),
                });
            deduplicate_readiness_setup_actions(&mut readiness_view, &response.diagnostics);
            suppress_default_embedding_nudge(&mut readiness_view, embedding_profile.is_some());
            response.readiness = Some(readiness_view);
            finalize_response(&mut response, started);
            return json_result_with_lines(&response, None);
        }

        if let Some(setup) = graph_setup.as_ref()
            && !matches!(
                &request,
                DiscoverRequest::ByContent(ByContentParams {
                    kind: ByContentKind::Hybrid,
                    ..
                })
            )
            && (matches!(
                readiness.snapshot_state,
                rmc_runtime::readiness::SnapshotState::Missing
            ) || !rmc_tools_common::stale_answer::answers_stale_until_captured(&setup.reason))
        {
            return ReadinessRefusal::requires_unit_inputs(&directory, setup).into_v2_tool_result();
        }

        // On-point slice 2 (proposal 8.1): a stale snapshot is no refusal any more. The gate let
        // it through because a background rebuild runs (or the last one failed); every mode
        // answers from it, the graph modes with the `stale_answer` marker below, and the semantic
        // legs with their own `stale_snapshot` reason (vectors belong to the snapshot's spans).
        let effective_setup =
            graph_setup
                .as_ref()
                .or_else(|| match read.evidence().input_state() {
                    rmc_runtime::SnapshotInputState::NeedsSetup(setup) => Some(setup),
                    _ => None,
                });
        let stale_answer = match (&readiness.snapshot_state, effective_setup) {
            (
                rmc_runtime::readiness::SnapshotState::Stale {
                    current_fingerprint,
                    ..
                },
                setup,
            ) if needs_graph => readiness.snapshot.map(|snapshot| {
                let marker = rmc_tools_common::stale_answer::StaleAnswer::of(
                    runtime,
                    snapshot,
                    current_fingerprint,
                    &directory,
                );
                match setup {
                    Some(setup) => {
                        let (new_files, count) =
                            rmc_tools_common::stale_answer::new_source_files(snapshot);
                        marker.blocked_by(setup, new_files, count)
                    }
                    None => marker,
                }
            }),
            _ => None,
        };

        let mut response = match request {
            DiscoverRequest::WorkspaceOverview(params) => {
                workspace_overview(&directory, &readiness, params, page)?
            }
            DiscoverRequest::Lookup(params) => lookup(
                &directory,
                &dir_path,
                &readiness,
                params,
                page,
                include_coverage,
            )?,
            DiscoverRequest::ByContent(params) => {
                let is_hybrid = matches!(params.kind, ByContentKind::Hybrid);
                let mut response = by_content(
                    &directory,
                    read.guard().workspace_root(),
                    &dir_path,
                    &paths,
                    &backend,
                    &readiness,
                    params,
                    page,
                    search_cache,
                    runtime,
                )
                .await?;
                if is_hybrid
                    && stale_answer.is_none()
                    && let Some(setup) = graph_setup.as_ref()
                {
                    // When no `stale_answer` diagnostic will be attached (missing snapshot),
                    // include the capture guidance once on `RequiresHypergraph`. When a stale
                    // snapshot exists, `stale_answer.capture.command` already supplies it once.
                    let guidance = setup.to_string();
                    for diagnostic in &mut response.diagnostics {
                        if let DiscoverDiagnostic::RequiresHypergraph { message, .. } = diagnostic {
                            *message = format!("{message}; {guidance}");
                        }
                    }
                }
                response
            }
            DiscoverRequest::SimilarTo(params) => {
                similar_to(
                    &directory,
                    read.guard().workspace_root(),
                    &dir_path,
                    &backend,
                    &readiness,
                    params,
                    page,
                    search_cache,
                )
                .await?
            }
            DiscoverRequest::Cluster(params) => {
                cluster(
                    &directory,
                    read.guard().workspace_root(),
                    &dir_path,
                    &backend,
                    &readiness,
                    params,
                    page,
                    search_cache,
                )
                .await?
            }
            DiscoverRequest::BySignature(params) => {
                by_signature(&directory, &readiness, params, page, include_coverage)?
            }
            DiscoverRequest::ByAttribute(params) => {
                by_attribute(&directory, &readiness, params, page)?
            }
            DiscoverRequest::Structural(params) => {
                structural(&directory, &dir_path, &readiness, params, page).await?
            }
            DiscoverRequest::StructuralSummary(params) => {
                structural_summary(&directory, &readiness, params, page)?
            }
            DiscoverRequest::ListContents(params) => {
                list_contents(&directory, &readiness, params, page, include_coverage)?
            }
        };
        if let Some((requested, applied)) = clamped_limit {
            response.diagnostics.push(DiscoverDiagnostic::RequestNotice {
                notice: "clamped",
                field: "limit".to_owned(),
                requested: Some(serde_json::json!(requested)),
                applied: Some(serde_json::json!(applied)),
                message: format!(
                    "{request_kind}: limit {requested} is above the page maximum {applied} of this mode, so {applied} rows are returned per page; next_cursor pages the rest"
                ),
            });
        }

        let unavailable = readiness
            .unavailable_reason()
            .filter(|reason| !reason.starts_with("no hypergraph snapshot"));
        if unavailable.is_some() || graph_build_error.is_some() {
            for diagnostic in &mut response.diagnostics {
                if let DiscoverDiagnostic::RequiresHypergraph { message, .. } = diagnostic {
                    if let Some(reason) = unavailable
                        && !message.contains(reason)
                    {
                        *message = format!("{message}; {reason}");
                    }
                    if let Some(build_error) = graph_build_error.as_deref()
                        && !message.contains(build_error)
                    {
                        *message = format!("{message}; auto-prepare failed: {build_error}");
                    }
                }
            }
        }

        if let Some(stale_answer) = stale_answer {
            response
                .diagnostics
                .push(DiscoverDiagnostic::StaleAnswer(stale_answer));
        }
        let has_capture_step = response.diagnostics.iter().any(|diagnostic| {
            matches!(
                diagnostic,
                DiscoverDiagnostic::StaleAnswer(stale) if stale.capture.is_some()
            )
        });
        if force_readiness
            || response_needs_readiness(&response)
            || (readiness.stale_capture().is_some() && !has_capture_step)
            || read.evidence().reduced_coverage().is_some()
        {
            let full_readiness;
            let readiness_for_view = if observe_bm25 && assess_embeddings {
                &readiness
            } else {
                read.ensure_bm25_observed(runtime, &paths)
                    .map_err(v2_internal_error("workspace_graph_store"))?;
                full_readiness = read.assess(&backend);
                &full_readiness
            };
            let reg = runtime.profile_registry();
            let mut readiness_view = discover_readiness(
                readiness_for_view,
                &paths,
                &backend,
                &response.directory,
                reg,
            );
            deduplicate_readiness_setup_actions(&mut readiness_view, &response.diagnostics);
            suppress_default_embedding_nudge(&mut readiness_view, embedding_profile.is_some());
            response.readiness = Some(readiness_view);
        } else if let Some(profile) = suppressed_profile_notice {
            response.diagnostics.push(DiscoverDiagnostic::RequestNotice {
                notice: "not_applied",
                field: "request.params.embedding_profile".to_owned(),
                requested: Some(serde_json::json!(profile)),
                applied: None,
                message: "workspace_overview: include_readiness is false, so embedding_profile had no readiness block to report".to_owned(),
            });
        }
        if let Some(snap) = readiness.snapshot {
            rmc_tools_discover_model::discover::candidates::fill_row_declarations(
                snap,
                readiness.is_fresh(),
                &mut response.candidates,
            );
        }
        response.next_cursor = next_cursor(&response.list_meta, &graph_key, &request_key);
        // The coverage detail is opt-in (on-point slice 1, proposal 7.1): without it the
        // diagnostics are one line each and a full scan sends no `work` report.
        response.include_coverage = include_coverage;
        finalize_response(&mut response, started);
        json_result_with_lines(&response, readiness.snapshot)
    }
}

/// The cursor of the page after this one, when there is one (on-point slice 6a): bound to the
/// snapshot (`graph_key`) and the request (`request_key`).
fn next_cursor(
    meta: &crate::response::ListMeta,
    graph_key: &str,
    request_key: &str,
) -> Option<String> {
    let next = meta.offset.saturating_add(meta.returned_match_count);
    let has_more = meta
        .has_more
        .unwrap_or(next < meta.total_match_count || meta.total_is_lower_bound == Some(true));
    (has_more && meta.returned_match_count > 0).then(|| {
        rmc_tools_common::list_cursor::encode(&rmc_tools_common::list_cursor::DiscoverCursor {
            graph: graph_key.to_owned(),
            request: request_key.to_owned(),
            offset: next,
            limit: meta.limit,
        })
    })
}

fn discover_request_kind(request: &DiscoverRequest) -> &'static str {
    match request {
        DiscoverRequest::WorkspaceOverview(_) => "workspace_overview",
        DiscoverRequest::Lookup(_) => "lookup",
        DiscoverRequest::ByContent(_) => "by_content",
        DiscoverRequest::SimilarTo(_) => "similar_to",
        DiscoverRequest::Cluster(_) => "cluster",
        DiscoverRequest::BySignature(_) => "by_signature",
        DiscoverRequest::ByAttribute(_) => "by_attribute",
        DiscoverRequest::Structural(_) => "structural",
        DiscoverRequest::StructuralSummary(_) => "structural_summary",
        DiscoverRequest::ListContents(_) => "list_contents",
    }
}

/// Whether the request needs upfront embedding coverage assessment (`read.assess(&backend)`).
///
/// `similar_to(estimate_only=true)` and `cluster(estimate_only=true)` compute their scope and
/// candidate-pair counts strictly from graph nodes/roles without touching `embeddings.redb`, so
/// skipping upfront embedding assessment avoids opening and faulting `embeddings.redb` on
/// estimate-only requests while preserving lazy full readiness when diagnostics require it.
fn request_needs_embedding_readiness(request: &DiscoverRequest) -> bool {
    match request {
        DiscoverRequest::ByContent(params) => {
            matches!(params.kind, ByContentKind::Semantic | ByContentKind::Hybrid)
        }
        DiscoverRequest::SimilarTo(params) => !params.estimate_only.unwrap_or(false),
        DiscoverRequest::Cluster(params) => !params.estimate_only.unwrap_or(false),
        _ => false,
    }
}

/// Whether the request reads item vectors: a semantic or hybrid `by_content`, `similar_to` and
/// `cluster`.
fn request_reads_vectors(request: &DiscoverRequest) -> bool {
    match request {
        DiscoverRequest::ByContent(params) => {
            matches!(params.kind, ByContentKind::Semantic | ByContentKind::Hybrid)
        }
        DiscoverRequest::SimilarTo(_) | DiscoverRequest::Cluster(_) => true,
        _ => false,
    }
}

fn request_embedding_profile(request: &DiscoverRequest) -> Option<String> {
    match request {
        DiscoverRequest::WorkspaceOverview(params) => params.embedding_profile.clone(),
        DiscoverRequest::ByContent(params) => params.embedding_profile.clone(),
        DiscoverRequest::SimilarTo(params) => params.embedding_profile.clone(),
        DiscoverRequest::Cluster(params) => params.embedding_profile.clone(),
        DiscoverRequest::Lookup(_)
        | DiscoverRequest::BySignature(_)
        | DiscoverRequest::ByAttribute(_)
        | DiscoverRequest::Structural(_)
        | DiscoverRequest::StructuralSummary(_)
        | DiscoverRequest::ListContents(_) => None,
    }
}

fn resolve_discover_backend(
    runtime: &rmc_runtime::RuntimeState,
    profile: Option<&str>,
) -> Result<rmc_engine_embeddings::EmbeddingBackend, McpError> {
    let registry = runtime.profile_registry();
    resolve_embedding_backend_with_registry(registry, profile)
        .map_err(|msg| embedding_profile_error(profile, registry, &msg))
}

/// The refusal of an embedding profile that cannot be resolved (on-point slice 6a, defect
/// `08 I-16`): it names `request.params.embedding_profile` and the profiles it accepts.
fn embedding_profile_error(
    profile: Option<&str>,
    registry: &rmc_runtime::ProfileRegistry,
    message: &str,
) -> McpError {
    let accepted: Vec<String> = registry
        .accepted_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut error = rmc_tools_common::wire_errors::request_error(
        "unknown_value",
        "request.params.embedding_profile",
    )
    .accepted(accepted);
    const HOST_CONFIG_HINT: &str = "accepted names are the built-in profiles plus any host-configured custom profiles (--embedding-profiles, RMC_EMBEDDING_PROFILES, or ~/.config/rust-code-mcp/embedding_profiles.toml); a workspace embedding_profiles.toml is not read";
    if let Some(profile) = profile {
        error = error
            .value(profile.to_owned())
            .detail(HOST_CONFIG_HINT.to_owned());
    } else {
        error = error.detail(format!("{message}; {HOST_CONFIG_HINT}"));
    }
    error.into_error()
}

fn validate_discover_request(request: &DiscoverRequest) -> Result<(), McpError> {
    match request {
        DiscoverRequest::Structural(params) => validate_structural_params(params)?,
        DiscoverRequest::StructuralSummary(params) => validate_structural_summary_params(params)?,
        _ => {}
    }
    Ok(())
}

/// On-point slice 6a: one error shape and one wording for each mistake of the mode options
/// (`unknown_value`, `missing_field`, `option_not_applicable`, each with its field path).
fn validate_structural_summary_params(params: &StructuralSummaryParams) -> Result<(), McpError> {
    use rmc_tools_common::wire_errors::{missing_field, option_not_applicable};
    let role = structural_aggregate_role_label(params.role);
    let got = format!("role {role}");
    match (params.role, params.rules.as_ref()) {
        (StructuralAggregateRole::ForbiddenDependencies, None) => {
            return Err(missing_field(
                "request.params.rules",
                "structural_summary role forbidden_dependencies requires `rules`",
            ));
        }
        (StructuralAggregateRole::ForbiddenDependencies, Some(_)) => {}
        (_, Some(_)) => {
            return Err(option_not_applicable(
                "request.params.rules",
                "role forbidden_dependencies",
                &got,
            ));
        }
        (_, None) => {}
    }
    if params.role != StructuralAggregateRole::CrateMetrics && params.sort_by.is_some() {
        return Err(option_not_applicable(
            "request.params.sort_by",
            "role crate_metrics",
            &got,
        ));
    }
    workspace_summary::validate_crate_names(params)?;
    if params.role != StructuralAggregateRole::NameCollisions && params.source_scope.is_some() {
        return Err(option_not_applicable(
            "request.params.source_scope",
            "role name_collisions",
            &got,
        ));
    }
    if let Some(raw) = params.source_scope.as_deref() {
        crate::response::parse_overlap_scope(Some(raw))?;
    }
    if params.symbol_limit.is_some() || params.symbol_offset.is_some() {
        let field = if params.symbol_limit.is_some() {
            "request.params.symbol_limit"
        } else {
            "request.params.symbol_offset"
        };
        if params.role != StructuralAggregateRole::CrateEdges {
            return Err(option_not_applicable(field, "role crate_edges", &got));
        }
        if !params.include_symbols.unwrap_or(false) {
            return Err(option_not_applicable(
                field,
                "role crate_edges with include_symbols: true",
                "a request without include_symbols",
            ));
        }
    }
    // On-point slice 5: `include_variants` acts only on the symbol list of `crate_edges`.
    if params.include_variants.is_some()
        && (params.role != StructuralAggregateRole::CrateEdges
            || !params.include_symbols.unwrap_or(false))
    {
        return Err(option_not_applicable(
            "request.params.include_variants",
            "role crate_edges with include_symbols: true",
            &got,
        ));
    }
    Ok(())
}

/// The wire name of a `structural_summary` role (`CrateEdges` → `crate_edges`).
fn structural_aggregate_role_label(role: StructuralAggregateRole) -> String {
    rmc_tools_common::wire_shape::snake_name(&format!("{role:?}"))
}

fn validate_structural_params(params: &StructuralParams) -> Result<(), McpError> {
    use rmc_tools_common::wire_errors::option_not_applicable;
    let got = format!("role {}", structural_role_name(params.role));
    let refuse = |field: &str, applies: &str| Err(option_not_applicable(field, applies, &got));
    if params.max_cycle_length.is_some() && !matches!(params.role, StructuralRole::Recursion) {
        return refuse("request.params.max_cycle_length", "role recursion");
    }
    if params.include_bounded.is_some() && !matches!(params.role, StructuralRole::UnboundedChannel)
    {
        return refuse("request.params.include_bounded", "role unbounded_channel");
    }
    if params.pub_only.is_some() && !matches!(params.role, StructuralRole::MissingRequiredDerive) {
        return refuse("request.params.pub_only", "role missing_required_derive");
    }
    if params.patterns.is_some() && !matches!(params.role, StructuralRole::FunctionBodyPattern) {
        return refuse("request.params.patterns", "role function_body_pattern");
    }
    if params.consumer_target_kinds.is_some() && !matches!(params.role, StructuralRole::DeadPub) {
        return refuse("request.params.consumer_target_kinds", "role dead_pub");
    }
    if (params.target_kinds.is_some() || params.source_scope.is_some())
        && !matches!(
            params.role,
            StructuralRole::DeadPub | StructuralRole::Unsafe
        )
    {
        let field = if params.target_kinds.is_some() {
            "request.params.target_kinds"
        } else {
            "request.params.source_scope"
        };
        return refuse(field, "roles dead_pub and unsafe");
    }
    if params.include_examples.is_some()
        && !matches!(
            params.role,
            StructuralRole::Recursion
                | StructuralRole::UnboundedChannel
                | StructuralRole::FunctionBodyPattern
                | StructuralRole::MutStatic
                | StructuralRole::MissingDocs
                | StructuralRole::MissingRequiredDerive
                | StructuralRole::Unsafe
                | StructuralRole::DeadPub
        )
    {
        return refuse(
            "request.params.include_examples",
            "roles recursion, unbounded_channel, function_body_pattern, mut_static, missing_docs, missing_required_derive, unsafe, and dead_pub",
        );
    }
    let expensive = matches!(
        params.role,
        StructuralRole::Unsafe
            | StructuralRole::UnboundedChannel
            | StructuralRole::FunctionBodyPattern
    );
    if !expensive && (params.estimate_only.is_some() || params.max_scan_items.is_some()) {
        let field = if params.estimate_only.is_some() {
            "request.params.estimate_only"
        } else {
            "request.params.max_scan_items"
        };
        return refuse(
            field,
            "the syntax-scan roles unsafe, unbounded_channel, and function_body_pattern",
        );
    }
    Ok(())
}

#[cfg(test)]
use rmc_tools_test_support::discover_support as test_support;

#[cfg(test)]
#[path = "../tests/discover_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/discover_syntax_audits_tests.rs"]
mod syntax_audits_tests;
