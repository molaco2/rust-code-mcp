//! Unified non-source-mutating `workspace` MCP tool dispatcher.
//!
//! Collapses the 10 retired workspace/lifecycle/status tools into one discriminated sum:
//! `files | read | search | instructions | status | prepare | reset`.

use std::path::{Path, PathBuf};

use rmc_runtime::{
    EnforcementReport, RuntimeClearRequest, RuntimeClearScope, RuntimeState,
    WorkspaceFreshnessStatus,
};
use rmc_tools_params_request::{
    BuildHypergraphParams, WorkspaceAction, WorkspaceFilesParams, WorkspaceInstructionsParams,
    WorkspaceParams, WorkspacePrepareTarget, WorkspaceReadParams, WorkspaceResetScope,
    WorkspaceSearchParams, WorkspaceStatusView,
};
use rmcp::{
    ErrorData as McpError,
    model::{CallToolResult, ContentBlock},
};
use serde::Serialize;

use crate::health::{WorkspaceHealthStatus, workspace_health_and_freshness, workspace_health_status};
use crate::index::IndexCodebaseParams;
use crate::runtime::{
    CANONICAL_ACTION_SURFACE_VERSION, CANONICAL_ENVELOPE_VERSION, RUNTIME_STATUS_RESPONSE_VERSION,
    RuntimeToolSurfaceStatus, TOOL_SCHEMA_RESPONSE_VERSION,
};

#[derive(Debug, Serialize)]
struct WorkspaceStatusCompactMetadata {
    schema_version: &'static str,
    tool_schema_version: &'static str,
    canonical_action_surface_version: &'static str,
    canonical_envelope_version: &'static str,
    view: &'static str,
}

#[derive(Debug, Serialize)]
struct WorkspaceToolSurfaceSummary {
    readiness: &'static str,
    mode: &'static str,
    write_tools_enabled: bool,
    total_registered_tools: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    registered_tools: Vec<String>,
    canonical_verb_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    canonical_verbs: Vec<String>,
    registered_count: usize,
    expected_count: usize,
    schema_lookup_tool: &'static str,
}

#[derive(Debug, Serialize)]
struct WorkspaceStatusCompactResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    #[serde(flatten)]
    runtime: rmc_runtime::RuntimeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_freshness: Option<WorkspaceFreshnessStatus>,
    health: WorkspaceHealthStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    enforcement: Option<EnforcementReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enforcement_error: Option<String>,
    metadata: WorkspaceStatusCompactMetadata,
    tool_surface: WorkspaceToolSurfaceSummary,
}

#[derive(Debug, Serialize)]
struct WorkspaceStatusFullResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    #[serde(flatten)]
    runtime: rmc_runtime::RuntimeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_freshness: Option<WorkspaceFreshnessStatus>,
    health: WorkspaceHealthStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    enforcement: Option<EnforcementReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enforcement_error: Option<String>,
    tool_surface: RuntimeToolSurfaceStatus,
}

fn require_non_empty_workspace(
    workspace: String,
    action: &'static str,
) -> Result<String, McpError> {
    if workspace.is_empty() {
        return Err(invalid_workspace_required(action));
    }
    Ok(workspace)
}

fn invalid_workspace_required(action: &'static str) -> McpError {
    let message = format!("workspace is required for workspace(action=\"{action}\")");
    McpError::invalid_params(
        message.clone(),
        Some(serde_json::json!({
            "error": {
                "kind": "workspace_required",
                "message": message,
            }
        })),
    )
}

fn map_reset_scope(scope: WorkspaceResetScope) -> RuntimeClearScope {
    match scope {
        WorkspaceResetScope::All => RuntimeClearScope::All,
        WorkspaceResetScope::Workspace => RuntimeClearScope::Workspace,
        WorkspaceResetScope::SearchCacheOnly => RuntimeClearScope::SearchCacheOnly,
        WorkspaceResetScope::SyncTrackingOnly => RuntimeClearScope::SyncTrackingOnly,
    }
}

fn parse_tool_json(
    action: &'static str,
    result: &CallToolResult,
) -> Result<serde_json::Value, McpError> {
    let text = result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.as_str())
        .ok_or_else(|| {
            McpError::internal_error(
                format!("workspace(action=\"{action}\") sub-step returned no text content"),
                None,
            )
        })?;
    serde_json::from_str(text).map_err(|error| {
        McpError::internal_error(
            format!("workspace(action=\"{action}\") sub-step returned malformed JSON: {error}"),
            None,
        )
    })
}

fn push_prepare_diagnostic(
    object: &mut serde_json::Map<String, serde_json::Value>,
    kind: &'static str,
    message: String,
) {
    let entry = serde_json::json!({
        "kind": kind,
        "message": message,
    });
    match object
        .entry("diagnostics".to_string())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
    {
        serde_json::Value::Array(items) => items.push(entry),
        slot => *slot = serde_json::Value::Array(vec![entry]),
    }
}

fn serialize_prepare_payload(payload: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let body = serde_json::to_string_pretty(payload).map_err(|error| {
        McpError::internal_error(format!("Failed to serialize prepare result: {error}"), None)
    })?;
    Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
}

const WORKSPACE_KEPT_NULLS: &[&[&str]] = &[
    &["provider_usage", "cost"],
    &["tool_surface", "agent_tools", "input_schema"],
];

/// Dispatch one of the 7 unified non-source-mutating `workspace` actions.
pub async fn workspace<F>(
    params: WorkspaceParams,
    runtime: &RuntimeState,
    tool_surface: F,
) -> Result<CallToolResult, McpError>
where
    F: FnOnce(bool) -> Result<RuntimeToolSurfaceStatus, McpError>,
{
    let result = match params.0 {
        WorkspaceAction::Files {
            workspace,
            path,
            entry_type,
            extensions,
            path_contains,
            max_depth,
            offset,
            limit,
            view,
        } => {
            let workspace = require_non_empty_workspace(workspace, "files")?;
            rmc_tools_workspace::workspace::workspace_files(WorkspaceFilesParams {
                workspace,
                path,
                entry_type,
                extensions,
                path_contains,
                max_depth,
                offset,
                limit,
                view,
            })
            .await
        }
        WorkspaceAction::Read {
            workspace,
            path,
            range,
            max_bytes,
            utf8,
            line_numbers,
            view,
        } => {
            let workspace = require_non_empty_workspace(workspace, "read")?;
            rmc_tools_workspace::workspace::workspace_read(WorkspaceReadParams {
                workspace,
                path,
                range,
                max_bytes,
                utf8,
                line_numbers,
                view,
            })
            .await
        }
        WorkspaceAction::Search {
            workspace,
            path,
            query,
            mode,
            case_sensitive,
            extensions,
            path_contains,
            offset,
            limit,
            preview_bytes,
            max_files,
            max_total_bytes,
            max_file_bytes,
        } => {
            let workspace = require_non_empty_workspace(workspace, "search")?;
            rmc_tools_workspace::workspace::workspace_search(WorkspaceSearchParams {
                workspace,
                path,
                query,
                mode,
                case_sensitive,
                extensions,
                path_contains,
                offset,
                limit,
                preview_bytes,
                max_files,
                max_total_bytes,
                max_file_bytes,
            })
            .await
        }
        WorkspaceAction::Instructions {
            workspace,
            target_path,
        } => {
            let workspace = require_non_empty_workspace(workspace, "instructions")?;
            let admitted = runtime
                .admit_workspace(Path::new(&workspace))
                .map_err(|error| {
                    McpError::invalid_params(format!("workspace authority refused: {error}"), None)
                })?;
            rmc_tools_workspace::workspace::workspace_instructions(
                WorkspaceInstructionsParams {
                    workspace,
                    target_path,
                },
                admitted,
            )
            .await
        }
        WorkspaceAction::Status {
            workspace,
            view,
            embedding_profile,
        } => workspace_status(workspace, view, embedding_profile, runtime, tool_surface).await,
        WorkspaceAction::Prepare {
            workspace,
            target,
            force_rebuild,
            native_fact_scope,
            embed_items,
            embedding_profile,
        } => {
            let workspace = require_non_empty_workspace(workspace, "prepare")?;
            workspace_prepare(
                workspace,
                target,
                force_rebuild,
                native_fact_scope,
                embed_items,
                embedding_profile,
                runtime,
            )
            .await
        }
        WorkspaceAction::Reset { workspace, scope } => {
            workspace_reset(workspace, scope, runtime).await
        }
    }?;
    Ok(
        rmc_tools_common::wire_text::finalize_json_result_with_token_cost(
            result,
            WORKSPACE_KEPT_NULLS,
        ),
    )
}

async fn workspace_status<F>(
    workspace: Option<String>,
    view: WorkspaceStatusView,
    embedding_profile: Option<String>,
    runtime: &RuntimeState,
    tool_surface: F,
) -> Result<CallToolResult, McpError>
where
    F: FnOnce(bool) -> Result<RuntimeToolSurfaceStatus, McpError>,
{
    let (canonical_label, workspace_freshness, health, enforcement, enforcement_error) =
        match workspace {
            Some(raw) if raw.is_empty() => return Err(invalid_workspace_required("status")),
            Some(raw) => {
                let supplied = Path::new(&raw);
                let admitted_supplied = runtime.admit_workspace(supplied).map_err(|error| {
                    McpError::invalid_params(
                        format!("Failed to admit workspace for status: {error:#}"),
                        None,
                    )
                })?;
                let canonical =
                    std::fs::canonicalize(supplied).unwrap_or_else(|_| PathBuf::from(&raw));
                let admitted = runtime
                    .admit_workspace(&canonical)
                    .unwrap_or(admitted_supplied);
                let (health, freshness) = workspace_health_and_freshness(
                    &admitted,
                    &canonical,
                    embedding_profile,
                    runtime,
                )
                .await?;
                let (enforcement, enforcement_error) = match runtime.enforcement_report(&canonical)
                {
                    Ok(report) => (Some(report), None),
                    Err(error) => (
                        None,
                        Some(format!("Failed to load enforcement report: {error:#}")),
                    ),
                };
                (
                    Some(canonical.display().to_string()),
                    Some(freshness),
                    health,
                    enforcement,
                    enforcement_error,
                )
            }
            None => {
                let health = workspace_health_status(None, embedding_profile, runtime).await?;
                (None, None, health, None, None)
            }
        };

    let runtime_status = runtime.status().await;
    let include_details = view == WorkspaceStatusView::Full;
    let surface = tool_surface(include_details)?;
    let body = match view {
        WorkspaceStatusView::Compact => {
            let canonical_verbs: Vec<String> = surface
                .agent_tools
                .iter()
                .filter(|entry| entry.registered && entry.implemented)
                .map(|entry| entry.name.clone())
                .collect();
            let registered_count = canonical_verbs.len();
            let expected_count = surface.agent_tools.len();
            let readiness = if registered_count == expected_count {
                "ready"
            } else {
                "degraded"
            };
            serde_json::to_string_pretty(&WorkspaceStatusCompactResponse {
                workspace: canonical_label,
                runtime: runtime_status,
                workspace_freshness,
                health,
                enforcement,
                enforcement_error,
                metadata: WorkspaceStatusCompactMetadata {
                    schema_version: RUNTIME_STATUS_RESPONSE_VERSION,
                    tool_schema_version: TOOL_SCHEMA_RESPONSE_VERSION,
                    canonical_action_surface_version: CANONICAL_ACTION_SURFACE_VERSION,
                    canonical_envelope_version: CANONICAL_ENVELOPE_VERSION,
                    view: "compact",
                },
                tool_surface: WorkspaceToolSurfaceSummary {
                    readiness,
                    mode: surface.mode,
                    write_tools_enabled: surface.write_tools_enabled,
                    total_registered_tools: surface.total_registered_tools,
                    registered_tools: surface.registered_tools,
                    canonical_verb_count: registered_count,
                    canonical_verbs,
                    registered_count,
                    expected_count,
                    schema_lookup_tool: "tool_schema",
                },
            })
        }
        WorkspaceStatusView::Full => serde_json::to_string_pretty(&WorkspaceStatusFullResponse {
            workspace: canonical_label,
            runtime: runtime_status,
            workspace_freshness,
            health,
            enforcement,
            enforcement_error,
            tool_surface: surface,
        }),
    }
    .map_err(|error| {
        McpError::internal_error(format!("Failed to serialize status: {error}"), None)
    })?;

    Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
}

async fn run_bm25_prepare(
    workspace: String,
    force_rebuild: Option<bool>,
    embedding_profile: Option<String>,
    runtime: &RuntimeState,
) -> Result<serde_json::Value, McpError> {
    let index_result = crate::index::index_codebase(
        IndexCodebaseParams {
            directory: workspace,
            force_reindex: force_rebuild,
            model: None,
            embedding_profile,
        },
        runtime,
        runtime.background_sync_manager(),
        Some(runtime.search_cache()),
    )
    .await?;
    parse_tool_json("prepare", &index_result)
}

async fn workspace_prepare(
    workspace: String,
    target: WorkspacePrepareTarget,
    force_rebuild: Option<bool>,
    native_fact_scope: Option<rmc_tools_params_request::NativeFactScopeParam>,
    embed_items: Option<bool>,
    embedding_profile: Option<String>,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    // Reject non-admittable workspace roots up front across all targets.
    runtime
        .admit_workspace(Path::new(&workspace))
        .map_err(|error| {
            McpError::invalid_params(format!("cannot admit workspace: {error}"), None)
        })?;
    if target != WorkspacePrepareTarget::Bm25 {
        rmc_runtime::project_paths::resolve_embedding_backend_with_registry(
            runtime.profile_registry(),
            embedding_profile.as_deref(),
        )
        .map_err(|msg| McpError::invalid_params(msg, None))?;
    }

    match target {
        WorkspacePrepareTarget::Bm25 => {
            return match run_bm25_prepare(
                workspace.clone(),
                force_rebuild,
                embedding_profile,
                runtime,
            )
            .await
            {
                Ok(bm25) => serialize_prepare_payload(&serde_json::json!({
                    "status": "ok",
                    "target": "bm25",
                    "workspace_root": workspace,
                    "bm25": bm25,
                })),
                Err(bm25_error) => serialize_prepare_payload(&serde_json::json!({
                    "status": "failed",
                    "target": "bm25",
                    "workspace_root": workspace,
                    "bm25": {
                        "status": "failed",
                        "error": bm25_error.message.as_ref(),
                    },
                    "diagnostics": [{
                        "kind": "bm25_prepare_failed",
                        "message": bm25_error.message.as_ref(),
                    }],
                })),
            };
        }
        WorkspacePrepareTarget::Hypergraph => {
            return crate::graph_core_build::build_hypergraph(
                BuildHypergraphParams {
                    directory: workspace,
                    force_rebuild,
                    native_fact_scope,
                    embed_items,
                    embedding_profile,
                },
                runtime,
            )
            .await;
        }
        WorkspacePrepareTarget::All => {}
    }

    let build_outcome = crate::graph_core_build::build_hypergraph(
        BuildHypergraphParams {
            directory: workspace.clone(),
            force_rebuild,
            native_fact_scope,
            embed_items,
            embedding_profile: embedding_profile.clone(),
        },
        runtime,
    )
    .await;
    let bm25_embedding_profile = if embed_items.unwrap_or(false) {
        None
    } else {
        embedding_profile
    };

    match build_outcome {
        Ok(build_result) => {
            let mut payload = parse_tool_json("prepare", &build_result)?;
            // Active writer lease or pending recovery must refuse immediately before touching BM25.
            if matches!(
                payload.get("code").and_then(serde_json::Value::as_str),
                Some("workspace_session_busy" | "recovery_required")
            ) {
                return Ok(build_result);
            }

            let graph_ready = payload.get("graph_id").is_some();
            let bm25_outcome = run_bm25_prepare(
                workspace.clone(),
                force_rebuild,
                bm25_embedding_profile,
                runtime,
            )
            .await;

            if let Some(object) = payload.as_object_mut() {
                if graph_ready {
                    let reused = object
                        .get("reused")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    object.insert(
                        "hypergraph".to_string(),
                        serde_json::json!({
                            "status": "ready",
                            "reused": reused,
                        }),
                    );
                    match bm25_outcome {
                        Ok(bm25) => {
                            object.insert("bm25".to_string(), bm25);
                        }
                        Err(bm25_error) => {
                            let message = bm25_error.message.to_string();
                            object.insert(
                                "status".to_string(),
                                serde_json::Value::String("partial".to_string()),
                            );
                            object.insert(
                                "bm25".to_string(),
                                serde_json::json!({
                                    "status": "failed",
                                    "error": message,
                                }),
                            );
                            push_prepare_diagnostic(object, "bm25_prepare_failed", message);
                        }
                    }
                } else {
                    // Hypergraph returned an actionable setup refusal (e.g. requires_unit_inputs),
                    // which does not block BM25 indexing. Report both outcomes together.
                    let hypergraph_status = object
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("requires_setup")
                        .to_string();
                    object.insert(
                        "hypergraph".to_string(),
                        serde_json::json!({
                            "status": hypergraph_status,
                        }),
                    );
                    match bm25_outcome {
                        Ok(bm25) => {
                            object.insert("bm25".to_string(), bm25);
                        }
                        Err(bm25_error) => {
                            let message = bm25_error.message.to_string();
                            object.insert(
                                "bm25".to_string(),
                                serde_json::json!({
                                    "status": "failed",
                                    "error": message,
                                }),
                            );
                            push_prepare_diagnostic(object, "bm25_prepare_failed", message);
                        }
                    }
                }
            }
            serialize_prepare_payload(&payload)
        }
        Err(build_error) => {
            let build_message = build_error.message.to_string();
            let bm25_outcome = run_bm25_prepare(
                workspace.clone(),
                force_rebuild,
                bm25_embedding_profile,
                runtime,
            )
            .await;
            let payload = match bm25_outcome {
                Ok(bm25) => serde_json::json!({
                    "status": "partial",
                    "workspace_root": workspace,
                    "hypergraph": {
                        "status": "failed",
                        "error": build_message,
                    },
                    "bm25": bm25,
                    "diagnostics": [{
                        "kind": "hypergraph_prepare_failed",
                        "message": build_message,
                    }],
                }),
                Err(bm25_error) => {
                    let bm25_message = bm25_error.message.to_string();
                    serde_json::json!({
                        "status": "failed",
                        "workspace_root": workspace,
                        "hypergraph": {
                            "status": "failed",
                            "error": build_message,
                        },
                        "bm25": {
                            "status": "failed",
                            "error": bm25_message,
                        },
                        "diagnostics": [
                            {
                                "kind": "hypergraph_prepare_failed",
                                "message": build_message,
                            },
                            {
                                "kind": "bm25_prepare_failed",
                                "message": bm25_message,
                            },
                        ],
                    })
                }
            };
            serialize_prepare_payload(&payload)
        }
    }
}

async fn workspace_reset(
    workspace: Option<String>,
    scope: Option<WorkspaceResetScope>,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    if workspace.as_deref() == Some("") {
        return Err(invalid_workspace_required("reset"));
    }
    let resolved_scope = match (scope, workspace.as_ref()) {
        (Some(WorkspaceResetScope::Workspace), None) => {
            return Err(McpError::invalid_params(
                "workspace is required when scope is 'workspace'",
                None,
            ));
        }
        (Some(scope), _) => map_reset_scope(scope),
        (None, Some(_)) => RuntimeClearScope::Workspace,
        (None, None) => RuntimeClearScope::All,
    };

    let report = runtime
        .clear(RuntimeClearRequest {
            scope: resolved_scope,
            workspace: workspace.map(PathBuf::from),
        })
        .await
        .map_err(|error| McpError::invalid_params(format!("{error:#}"), None))?;
    let body = serde_json::to_string_pretty(&report).map_err(|error| {
        McpError::internal_error(format!("Failed to serialize reset report: {error}"), None)
    })?;
    Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
}

#[cfg(test)]
#[path = "../tests/workspace_tests.rs"]
mod tests;
