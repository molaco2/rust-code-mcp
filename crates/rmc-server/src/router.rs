//! MCP tool router for `rust-code-mcp`.
//!
//! `SearchToolRouter` is the MCP-protocol entry point. Every tool the server
//! exposes is declared in this module or its children as a `#[tool]` method; bodies delegate to
//! focused canonical tool crates (`rmc-tools-discover`, `rmc-tools-observe`, `rmc-tools-codemap`,
//! and `rmc-tools-lifecycle`). The router itself only does parameter wrapping, response
//! formatting, and optional sync-manager plumbing — no business logic.
//!
//! ```text
//! MCP Client
//!     ↓
//! SearchToolRouter (this module)
//!     ├─→ rmc_tools_discover                     (canonical target discovery)
//!     ├─→ rmc_tools_observe                      (canonical read-view inspection)
//!     ├─→ rmc_tools_codemap                      (build_codemap)
//!     └─→ rmc_tools_lifecycle                    (unified workspace tool + opt-in edit/recovery)
//! ```
//!
//! External callers should use the stable facade path:
//!
//! ```rust,no_run
//! use rmc_server::tools::SearchTool;
//!
//! # fn build(root: rmc_server::mcp::ArtifactRoot) {
//! let _router = SearchTool::new(root);
//! # }
//! ```

use std::collections::BTreeMap;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
};

#[cfg(test)]
use rmc_tools_lifecycle::runtime::CANONICAL_ENVELOPE_VERSION;
use rmc_tools_lifecycle::runtime::EDIT_ENVELOPE_VERSION;

#[path = "router_agent_surface.rs"]
mod agent_surface;
#[cfg(feature = "rust-edit")]
#[path = "router_edit_surface.rs"]
mod edit_surface;
#[path = "router_layout.rs"]
mod layout;
#[path = "router_nulls.rs"]
mod nulls;
#[path = "router_schema.rs"]
mod schema;

#[cfg(feature = "rust-edit")]
const CANONICAL_AGENT_TOOL_NAMES: &[&str] = &["observe", "discover", "simulate", "act"];
#[cfg(not(feature = "rust-edit"))]
const CANONICAL_AGENT_TOOL_NAMES: &[&str] = &["observe", "discover"];

/// Server instructions. Only a build with the `rust-edit` feature names the edit verbs.
#[cfg(feature = "rust-edit")]
const SERVER_INSTRUCTIONS: &str = "Rust code intelligence server: discover targets, observe code context, simulate edits (dry-run, read-only via allow_rebuild=false, delete_cascade), and act (apply or action=\"recover\"). Before any mutation or command execution, agents must call workspace(action=\"instructions\") with the intended workspace-relative target_path (omitting target_path reads only root AGENTS.md) and follow its root-to-leaf AGENTS.md chain. Use workspace for files/read/search/instructions/status/prepare/reset, build_codemap for task subgraphs, and tool_schema for per-tool schemas and examples.";
#[cfg(not(feature = "rust-edit"))]
const SERVER_INSTRUCTIONS: &str = "Rust code intelligence server: discover targets and observe code context (this build has no edit tools). Before any mutation or command execution, agents must call workspace(action=\"instructions\") with the intended workspace-relative target_path (omitting target_path reads only root AGENTS.md) and follow its root-to-leaf AGENTS.md chain. Use workspace for files/read/search/instructions/status/prepare/reset, build_codemap for task subgraphs, and tool_schema for per-tool schemas and examples.";

/// Convert a canonical tool's JSON result into the canonical envelope in **one single
/// `serde_json::Value` pass**.
///
/// Parses the primary JSON object once, drops all null object members (preserving array-element
/// `null`s, empty containers, and `MEANINGFUL_NULLS`), hoists `diagnostics`, `status`, `focus`,
/// `freshness`, `pagination`, `timings`, and `cost` symmetrically by removal across all canonical
/// tools (`observe`, `discover`, `simulate`, `act`) with zero duplicated fields, strips nulls from
/// `structured_content`, and writes the envelope once, by the one text rule of the server
/// (on-point output format, `rmc_tools_common::wire_text`): indented JSON, then a plain-text
/// block for each source text of the payload (a `show_body` body). Additional content blocks of
/// the tool become entries in the single top-level `diagnostics` list (omitted when empty).
///
/// On-point slice 6a: a `discover` or `observe` payload is shaped into envelope v2 first
/// (`rmc_tools_common::wire_shape`: three status facts, one location, kind, name and paging
/// shape) and carries `rmc.canonical-envelope.v2`; its paged list is the top-level `page`.
/// On-point slice 6c: that envelope says its version as `v: 2` and sends no `request_kind`
/// (the version name is `rmc_tools_lifecycle::runtime::CANONICAL_ENVELOPE_VERSION`). `simulate`
/// and `act` keep envelope v1 unchanged, with `schema_version` and `request_kind`.
#[cfg_attr(not(any(test, feature = "rust-edit")), allow(dead_code))]
fn canonical_envelope(
    request_kind: &'static str,
    mut result: CallToolResult,
) -> Result<CallToolResult, McpError> {
    let read_tool = matches!(request_kind, "discover" | "observe");
    let mut content = std::mem::take(&mut result.content).into_iter();
    let primary = content.next().ok_or_else(|| {
        McpError::internal_error(
            format!("canonical `{request_kind}` endpoint returned no primary JSON content"),
            None,
        )
    })?;
    let primary_text = primary.as_text().ok_or_else(|| {
        McpError::internal_error(
            format!("canonical `{request_kind}` endpoint returned non-text primary content"),
            None,
        )
    })?;
    let mut data: serde_json::Value =
        serde_json::from_str(&primary_text.text).map_err(|error| {
            McpError::internal_error(
                format!("canonical `{request_kind}` endpoint returned malformed JSON: {error}"),
                None,
            )
        })?;
    if !data.is_object() {
        return Err(McpError::internal_error(
            format!("canonical `{request_kind}` endpoint returned JSON that is not an object"),
            None,
        ));
    }

    // Native envelope-v2 results from `discover` and `observe` are already finalized by
    // `finalize_read_v2_result` (including extracted source blocks); return them verbatim.
    if read_tool
        && data.get("v").and_then(serde_json::Value::as_u64)
            == Some(u64::from(rmc_tools_common::wire_shape::ENVELOPE_V))
        && data.get("data").is_some()
    {
        let mut restored = vec![primary];
        restored.extend(content);
        result.content = restored;
        if let Some(structured) = result.structured_content.as_mut() {
            nulls::drop_null_members_in_value_for_tool(request_kind, structured);
        }
        return Ok(result);
    }

    // Single-pass null removal on `data` before hoisting so canonical verbs never re-parse JSON.
    nulls::drop_null_members_in_value_for_tool(request_kind, &mut data);

    // Every extra content block becomes one more entry of the envelope's single `diagnostics`
    // list, after the payload's own.
    let mut extra_diagnostics = Vec::new();
    for extra in content {
        let mut diagnostic = match extra.as_text() {
            Some(text) => serde_json::from_str(&text.text).unwrap_or_else(|_| {
                serde_json::json!({
                    "kind": "unstructured_canonical_caveat",
                    "message": text.text.clone(),
                })
            }),
            None => serde_json::json!({
                "kind": "non_text_canonical_caveat",
                "content": format!("{extra:?}"),
            }),
        };
        nulls::drop_null_members_in_value_for_tool(request_kind, &mut diagnostic);
        extra_diagnostics.push(diagnostic);
    }

    // The slots are hoisted by removal, so each value is sent once. Envelope v2 (`discover`,
    // `observe`) is built by `read_envelope`; envelope v1 (`simulate`, `act`) keeps its own slots.
    let envelope = if read_tool {
        rmc_tools_common::wire_shape::read_envelope(data, extra_diagnostics)
    } else {
        edit_envelope(request_kind, data, extra_diagnostics)
    };
    // On-point output format: the one text rule of every tool result, indented JSON and a block
    // of its own for each source text (`rmc_tools_common::wire_text`).
    result.content = rmc_tools_common::wire_text::render_blocks(envelope, 0)
        .into_iter()
        .map(ContentBlock::text)
        .collect();
    if let Some(structured) = result.structured_content.as_mut() {
        nulls::drop_null_members_in_value_for_tool(request_kind, structured);
    }
    Ok(result)
}

/// Envelope v1 of `simulate` and `act`: `schema_version`, `request_kind`, `status`, `focus`,
/// `data`, `diagnostics` (the payload's, then `extra`; left out when empty), `freshness`,
/// `pagination`, `timings` and `cost`, each hoisted from the payload by removal. `outcome` (when
/// `status` is absent, e.g. refused edits or clean recovery) gives `status` and stays in `data`.
fn edit_envelope(
    request_kind: &'static str,
    mut data: serde_json::Value,
    extra: Vec<serde_json::Value>,
) -> serde_json::Value {
    let Some(object) = data.as_object_mut() else {
        return data;
    };
    let mut diagnostics = match object.remove("diagnostics") {
        Some(serde_json::Value::Array(values)) => values,
        Some(value) if !value.is_null() => vec![value],
        _ => Vec::new(),
    };
    diagnostics.extend(extra);
    let status = object
        .remove("status")
        .or_else(|| object.get("outcome").cloned())
        .unwrap_or_else(|| serde_json::json!("ok"));
    let focus = object.remove("focus");
    let tail: Vec<(&str, Option<serde_json::Value>)> =
        ["freshness", "pagination", "timings", "cost"]
            .into_iter()
            .map(|slot| (slot, object.remove(slot)))
            .collect();
    // Slots with no value are not sent (no `null` fields, no empty `diagnostics` list).
    let mut envelope = serde_json::Map::new();
    envelope.insert(
        "schema_version".to_string(),
        serde_json::json!(EDIT_ENVELOPE_VERSION),
    );
    envelope.insert("request_kind".to_string(), serde_json::json!(request_kind));
    envelope.insert("status".to_string(), status);
    if let Some(focus) = focus {
        envelope.insert("focus".to_string(), focus);
    }
    envelope.insert("data".to_string(), data);
    if !diagnostics.is_empty() {
        envelope.insert(
            "diagnostics".to_string(),
            serde_json::Value::Array(diagnostics),
        );
    }
    for (name, value) in tail {
        if let Some(value) = value {
            envelope.insert(name.to_string(), value);
        }
    }
    serde_json::Value::Object(envelope)
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct ToolSchemaParams {
    #[schemars(description = "Exact registered MCP tool name.")]
    name: String,
}

/// Main tool router struct
#[derive(Clone)]
pub struct SearchToolRouter {
    tool_router: ToolRouter<Self>,
    /// Runtime-owned sync, cache, and lifecycle state.
    runtime: rmc_runtime::RuntimeState,
}

impl SearchToolRouter {
    // Each macro builds only the routes declared in its own impl block.
    fn tool_router() -> ToolRouter<Self> {
        let router = Self::agent_surface_router();
        #[cfg(feature = "rust-edit")]
        let router = router + Self::edit_surface_router();
        router
    }

    pub fn new(artifact_root: rmc_runtime::ArtifactRoot) -> Result<Self, String> {
        Ok(Self {
            tool_router: Self::tool_router(),
            runtime: rmc_runtime::RuntimeState::standalone(artifact_root)
                .map_err(|error| error.to_string())?,
        })
    }

    /// Create a new SearchToolRouter with background sync manager
    pub fn with_sync_manager(
        sync_manager: std::sync::Arc<rmc_runtime::SyncManager>,
        artifact_root: rmc_runtime::ArtifactRoot,
    ) -> Result<Self, String> {
        Ok(Self::with_runtime_state(
            rmc_runtime::RuntimeState::with_sync_manager(sync_manager, artifact_root)
                .map_err(|error| error.to_string())?,
        ))
    }

    pub fn with_server_runtime(runtime: &rmc_runtime::ServerRuntime) -> Self {
        Self::with_runtime_state(runtime.state())
    }

    pub fn with_runtime_state(runtime: rmc_runtime::RuntimeState) -> Self {
        Self {
            tool_router: Self::tool_router(),
            runtime,
        }
    }

    fn runtime_tool_surface_status(
        &self,
        include_details: bool,
    ) -> Result<rmc_tools_lifecycle::runtime::RuntimeToolSurfaceStatus, McpError> {
        let tools: BTreeMap<_, _> = self
            .tool_router
            .list_all()
            .into_iter()
            .map(|tool| (tool.name.to_string(), tool))
            .collect();
        let mut agent_tools = Vec::new();

        for &name in CANONICAL_AGENT_TOOL_NAMES {
            if let Some(tool) = tools.get(name) {
                let input_schema = if include_details {
                    Some(
                        serde_json::to_value(tool.input_schema.as_ref()).map_err(|error| {
                            McpError::internal_error(
                                format!("failed to serialize `{name}` tool schema: {error}"),
                                None,
                            )
                        })?,
                    )
                } else {
                    None
                };
                agent_tools.push(rmc_tools_lifecycle::runtime::RuntimeToolSurfaceEntry {
                    name: name.to_string(),
                    readiness: "ready".to_string(),
                    registered: true,
                    implemented: true,
                    description: include_details
                        .then(|| tool.description.clone().unwrap_or_default().to_string())
                        .unwrap_or_default(),
                    input_schema,
                });
            } else {
                agent_tools.push(rmc_tools_lifecycle::runtime::RuntimeToolSurfaceEntry {
                    name: name.to_string(),
                    readiness: "not_registered/not_implemented".to_string(),
                    registered: false,
                    implemented: false,
                    description: format!(
                        "Canonical `{name}` is not registered/not implemented in this build."
                    ),
                    input_schema: None,
                });
            }
        }

        Ok(rmc_tools_lifecycle::runtime::RuntimeToolSurfaceStatus::new(
            include_details
                .then(|| self.get_info().instructions.unwrap_or_default())
                .unwrap_or_default(),
            tools.keys().cloned().collect(),
            agent_tools,
        ))
    }
}

// `call_tool` and `list_tools` are what `#[rmcp::tool_handler]` writes, plus
// single-pass response shaping. Every result leaves in the one text rule of
// the server (on-point output format, `rmc_tools_common::wire_text`: indented
// JSON with short arrays on one line, source/plain text in blocks of its own):
// canonical tools finalize in `canonical_envelope` (or native v2 finalizers),
// `workspace` and `build_codemap` finalize directly via
// `finalize_json_result_with_token_cost`, verbatim tools (`tool_schema`) keep
// their nulls and are only written by the rule, and any other tool drops its
// null members and is written by it here.
impl ServerHandler for SearchToolRouter {
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool = request.name.clone();
        let call = ToolCallContext::new(self, request, context);
        match self.tool_router.call(call).await? {
            CallToolResponse::Complete(result) => Ok(sent_result(&tool, result).into()),
            other => Ok(other),
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tool_router.list_all()))
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_prompts()
                .enable_resources()
                .enable_tools()
                .build(),
        )
        .with_protocol_version(ProtocolVersion::LATEST)
        .with_server_info(Implementation::from_build_env())
        .with_instructions(SERVER_INSTRUCTIONS)
    }
}

/// The result of `tool` as `call_tool` sends it (on-point output format):
/// canonical tools, `workspace`, and `build_codemap` already finalized their
/// wire blocks (null drop, plain-text blocks, and converged `token_cost`); any
/// other tool drops its null members (except verbatim `tool_schema`) and is
/// written by the text rule here (`rmc_tools_common::wire_text`).
fn sent_result(tool: &str, result: CallToolResult) -> CallToolResult {
    if CANONICAL_AGENT_TOOL_NAMES.contains(&tool) || matches!(tool, "workspace" | "build_codemap") {
        return result;
    }
    let result = if nulls::is_verbatim_tool(tool) {
        result
    } else {
        nulls::drop_null_members(tool, result)
    };
    layout::compact_short_arrays(result)
}

#[cfg(test)]
#[path = "../tests/router_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../tests/router_tests.rs"]
mod tests;
