//! Shared runtime contract metadata, tool-surface descriptors, and explicit workspace recovery.

#[cfg(feature = "rust-edit")]
use rmc_runtime::RuntimeState;
#[cfg(feature = "rust-edit")]
use rmcp::{
    ErrorData as McpError,
    model::{CallToolResult, ContentBlock},
};
use serde::Serialize;
use serde_json::Value;

/// Wire identity for the runtime-status response contract.
pub const RUNTIME_STATUS_RESPONSE_VERSION: &str = "rmc.runtime-status.v1";

/// Wire identity for the compact, single-tool schema response.
pub const TOOL_SCHEMA_RESPONSE_VERSION: &str = "rmc.tool-schema.v1";

/// Adopted maximum for any one compact `tool_schema` response.
pub const TOOL_SCHEMA_RESPONSE_BYTE_BUDGET: usize = 64 * 1024;

/// Wire identity for the currently registered canonical action surface.
pub const CANONICAL_ACTION_SURFACE_VERSION: &str = "rmc.canonical-action-surface.v2";

/// Stable wire identity for the canonical response envelope of the read tools (`discover`,
/// `observe`): version 2 since on-point slice 6a (one response shape).
pub const CANONICAL_ENVELOPE_VERSION: &str = "rmc.canonical-envelope.v2";

/// The short version member that the read tools' envelope sends for
/// [`CANONICAL_ENVELOPE_VERSION`]: `v: 2` (on-point slice 6c, the lean envelope).
pub const CANONICAL_ENVELOPE_V: u64 = rmc_tools_common::wire_shape::ENVELOPE_V;

/// The envelope version that the edit verbs (`simulate`, `act`) keep: slice 6a moved only the
/// read tools to version 2.
pub const EDIT_ENVELOPE_VERSION: &str = "rmc.canonical-envelope.v1";

/// Adopted budget for an ordinary status response with an otherwise empty standalone runtime.
pub const RUNTIME_STATUS_COMPACT_BYTE_BUDGET: usize = 16 * 1024;

/// Registration and schema readiness metadata for one canonical tool reported in `workspace(status)`.
#[derive(Debug, Serialize)]
pub struct RuntimeToolSurfaceEntry {
    pub name: String,
    pub readiness: String,
    pub registered: bool,
    pub implemented: bool,
    pub description: String,
    pub input_schema: Option<Value>,
}

/// Server instructions, registered MCP tool inventory, and canonical verb descriptors returned
/// by `workspace(status)`.
#[derive(Debug, Serialize)]
pub struct RuntimeToolSurfaceStatus {
    pub instructions: String,
    /// Compile-time capability mode: `"read_only"` on default 5-tool builds,
    /// `"read_write"` when compiled with `--features rust-edit`.
    pub mode: &'static str,
    /// Whether compile-time write tools (`simulate`, `act`) are compiled in.
    pub write_tools_enabled: bool,
    /// Total MCP tools registered on the router (`5` default, `7` with `--features rust-edit`).
    pub total_registered_tools: usize,
    /// Sorted names of all registered MCP tools.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub registered_tools: Vec<String>,
    pub agent_tools: Vec<RuntimeToolSurfaceEntry>,
}

impl RuntimeToolSurfaceStatus {
    /// Assemble a consistent tool-surface status from registered tool names and canonical verb
    /// descriptors, deriving compile-time capability mode from `cfg!(feature = "rust-edit")`.
    pub fn new(
        instructions: String,
        registered_tools: Vec<String>,
        agent_tools: Vec<RuntimeToolSurfaceEntry>,
    ) -> Self {
        let write_tools_enabled = cfg!(feature = "rust-edit");
        let mode = if write_tools_enabled {
            "read_write"
        } else {
            "read_only"
        };
        let canonical_registered = agent_tools
            .iter()
            .filter(|entry| entry.registered && entry.implemented)
            .count();
        let total_registered_tools = registered_tools.len().max(canonical_registered);
        Self {
            instructions,
            mode,
            write_tools_enabled,
            total_registered_tools,
            registered_tools,
            agent_tools,
        }
    }
}

/// Finish an interrupted workspace `.rmc-journal` transaction without applying a new edit.
/// Dispatched exclusively through `act(action="recover")`.
#[cfg(feature = "rust-edit")]
pub(crate) async fn recover_workspace(
    runtime: &RuntimeState,
    workspace: &str,
) -> Result<CallToolResult, McpError> {
    let report = match runtime
        .recover_workspace(std::path::Path::new(workspace))
        .await
    {
        Ok(report) => serde_json::to_value(report).map_err(|error| {
            McpError::internal_error(
                format!("failed to serialize recovery report: {error}"),
                None,
            )
        })?,
        Err(error) => match workspace_operation_refusal(runtime, workspace, &error) {
            Some(refusal) => refusal,
            None => {
                return Err(McpError::internal_error(
                    format!("act(action=\"recover\") failed: {error:#}"),
                    None,
                ));
            }
        },
    };
    Ok(CallToolResult::success(vec![ContentBlock::text(
        report.to_string(),
    )]))
}

/// Expected writer exclusion and pending-recovery conditions are actionable data, not RPC faults.
#[cfg(feature = "rust-edit")]
pub(crate) fn workspace_operation_refusal(
    runtime: &RuntimeState,
    workspace: &str,
    error: &anyhow::Error,
) -> Option<Value> {
    if error
        .downcast_ref::<rmc_runtime::WorkspaceSessionBusy>()
        .is_some()
    {
        return Some(serde_json::json!({
            "status": "busy",
            "code": "workspace_session_busy",
            "workspace_root": workspace,
            "source_state": "unchanged",
            "edit_applied": false,
            "graph_refreshed": false,
            "retryable": true,
            "message": rmc_runtime::WORKSPACE_SESSION_BUSY,
        }));
    }
    if error
        .downcast_ref::<rmc_runtime::WorkspaceRecoveryRequired>()
        .is_some()
    {
        let _ = runtime;
        return Some(serde_json::json!({
            "outcome": "refused",
            "code": "recovery_required",
            "workspace_root": workspace,
            "source_state": "unchanged",
            "edit_applied": false,
            "graph_refreshed": false,
            "setup_action": {"tool": "act", "arguments": {"workspace": workspace, "action": "recover"}},
            "message": "Call act(action=\"recover\") for this workspace. Recovery can write source but never applies a new edit. If graph_refresh_required is true, call workspace(action=\"prepare\") before repeating simulate.",
        }));
    }
    None
}

#[cfg(test)]
#[path = "../tests/runtime_tests.rs"]
mod tests;

#[cfg(all(test, feature = "rust-edit"))]
#[path = "../tests/recovery_tests.rs"]
mod recovery_tests;
