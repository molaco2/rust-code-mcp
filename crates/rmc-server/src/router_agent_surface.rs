//! Unified workspace tool, canonical agent verbs, codemap build, and schema lookup endpoints.

use rmc_tools_lifecycle::runtime::{
    CANONICAL_ACTION_SURFACE_VERSION, TOOL_SCHEMA_RESPONSE_VERSION,
};
#[cfg(test)]
use rmc_tools_params_request::DiscoverParams;
use rmc_tools_params_request::{BuildCodemapParams, ObserveParams, WorkspaceParams};
use rmcp::{
    ErrorData as McpError, handler::server::wrapper::Parameters, model::CallToolResult, tool,
    tool_router,
};

#[cfg(test)]
use super::canonical_envelope;
use super::{CANONICAL_AGENT_TOOL_NAMES, SearchToolRouter, ToolSchemaParams};

#[tool_router(router = agent_surface_router, vis = "pub(super)")]
impl SearchToolRouter {
    /// Unified non-source-mutating workspace exploration, status, preparation, and reset tool.
    #[tool(
        description = "Unified workspace tool with 7 actions: `files`, `read`, `search`, `instructions`, `status`, `prepare`, `reset`. Never modifies repository source files.
- `files`: Confined directory listing (index-free; `view`: compact [default, `paths_block` plain-text lines with trailing `/` on dirs] | full [legacy `entries[]`]; optional 1-based `max_depth` relative to `path`; excludes `.git`, `.jj`, `target`, `.skeleton`, `.rust-code-mcp`, `.rmc`, `.rmc-cache`, `.rmc-index`, `.hypergraph`, `.cache/rust-code-mcp*`; `excluded_directories` lists skipped excluded dirs encountered before traversal stops, exact when `total_exact: true`).
- `read`: Bounded line/byte read (optional `range`, defaults to lines 1..=200; `max_bytes` default 131072, max 1 MiB; `view`: compact [default, core metadata] | full [all 18 fields including `sha256` and `returned_bytes` over raw `returned_range` bytes]). The text is a plain-text block after the JSON (`content_block`), under one `// <path>:<lines>` header line with `N: ` line-number prefixes in lines mode (`line_numbers` default true); `instructions` files stay raw.
- `search`: Index-free literal/regex search with pagination (default limit 25, max 1000) and byte caps.
- `instructions`: Un-truncated root-to-leaf AGENTS.md chain for workspace-relative `target_path` (omit for root AGENTS.md only; call before mutation/commands).
- `status`: Runtime health, workspace freshness, and `rmc.toml` policy (`view`: compact|full).
- `prepare`: Build/refresh hypergraph and/or BM25 (`target`: all|hypergraph|bm25); reports both independently (`provider_usage.cost` stays null unless reported).
- `reset`: Clear runtime caches/tracking (`scope`: all|workspace|search_cache_only|sync_tracking_only; default: `workspace` when `workspace` is given, else `all` workspaces)."
    )]
    pub(super) async fn workspace(
        &self,
        Parameters(params): Parameters<WorkspaceParams>,
    ) -> Result<CallToolResult, McpError> {
        rmc_tools_lifecycle::workspace::workspace(params, &self.runtime, |include_details| {
            self.runtime_tool_surface_status(include_details)
        })
        .await
    }

    /// Build a task-conditioned subgraph (codemap) of the indexed workspace
    #[tool(
        description = "Standalone context tool (prefer `discover` + `observe`). Builds a task-conditioned subgraph (`nodes` with short unique hex `id`/`qualified_name`/`kind`/`file`/`line`/`span`/`relevance`/`is_seed`, compact `edges` tuples `[from, to, kind]` or `[from, to, kind, weight]`, `stats`, `diagnostics`, `token_cost`; use `format='outline'` for module hierarchy) over the hypergraph using direct calls, non-import uses, and local trait dispatch (excludes `dyn Trait` over external traits and indirect `Fn` calls). Pass `task_prompt` (BM25 + semantic KNN seeds; requires fresh snapshot) and/or `seed_qualified_names` (`pub`/`pub(crate)` items; works on stale snapshots with diagnostic). Defaults: max_nodes=30 (cap 500), depth=3 (cap 5), max_incoming_per_node=8, embedding_policy='no_rerank', format='json' (json|mermaid|outline|all; mermaid/outline return 2 blocks: JSON metadata with `mermaid_block`/`outline_block`, `stats`, `diagnostics`, `token_cost`, then plain text), include_tests=false. Auto-prepares snapshots when unit inputs are configured."
    )]
    pub(super) async fn build_codemap(
        &self,
        Parameters(BuildCodemapParams {
            workspace,
            task_prompt,
            embedding_profile,
            seed_qualified_names,
            max_nodes,
            depth,
            max_incoming_per_node,
            embedding_policy,
            format,
            include_snippets,
            include_tests,
            allow_full_embed,
        }): Parameters<BuildCodemapParams>,
    ) -> Result<CallToolResult, McpError> {
        // P10 R6: the session caveat comes from the request's evidence, observed under its guard.
        rmc_tools_codemap::handle_build_codemap(
            &workspace,
            task_prompt.as_deref(),
            embedding_profile.as_deref(),
            seed_qualified_names.as_deref(),
            max_nodes,
            depth,
            max_incoming_per_node,
            embedding_policy.as_deref(),
            format,
            include_snippets,
            include_tests,
            allow_full_embed,
            &self.runtime,
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }

    /// Return the authoritative registered schema for exactly one MCP tool
    #[tool(
        description = "Fetch one registered MCP tool's authoritative input schema, metadata, and runnable examples by exact name. Read-only and index-free."
    )]
    pub(super) async fn tool_schema(
        &self,
        Parameters(ToolSchemaParams { name }): Parameters<ToolSchemaParams>,
    ) -> Result<CallToolResult, McpError> {
        let tool = self
            .tool_router
            .list_all()
            .into_iter()
            .find(|tool| tool.name.as_ref() == name.as_str())
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("unknown registered MCP tool `{name}`"),
                    Some(serde_json::json!({
                        "kind": "unknown_tool",
                        "requested_name": name.clone(),
                        "schema_version": TOOL_SCHEMA_RESPONSE_VERSION,
                        "canonical_action_surface_version": CANONICAL_ACTION_SURFACE_VERSION,
                    })),
                )
            })?;

        let canonical_name = CANONICAL_AGENT_TOOL_NAMES
            .contains(&tool.name.as_ref())
            .then_some(tool.name.as_ref());
        let surface = if canonical_name.is_some() {
            "canonical"
        } else {
            "registered"
        };
        let examples = rmc_tools_params_request::tool_schema_examples(tool.name.as_ref());
        // On-point slice 6b (proposal 12, schema diet): `tools/list` sends the lean schema of
        // `discover` and `observe`; this is the full one, with the guide and the response fields.
        let full_schema = super::schema::full_input_schema(tool.name.as_ref());
        let input_schema = serde_json::to_value(
            full_schema
                .as_deref()
                .unwrap_or_else(|| tool.input_schema.as_ref()),
        )
        .map_err(|error| {
            McpError::internal_error(
                format!("failed to serialize `{}` tool schema: {error}", tool.name),
                None,
            )
        })?;
        let mut response = serde_json::json!({
            "schema_version": TOOL_SCHEMA_RESPONSE_VERSION,
            "canonical_action_surface_version": CANONICAL_ACTION_SURFACE_VERSION,
            "name": tool.name,
            "surface": surface,
            "canonical_name": canonical_name,
            "description": tool.description.clone().unwrap_or_default(),
            "examples": examples,
            "input_schema": input_schema,
        });
        if let Some(guide) = super::schema::guide(tool.name.as_ref()) {
            response["guide"] = serde_json::json!(guide);
        }
        if let Some(fields) = super::schema::response_fields(tool.name.as_ref()) {
            response["response_fields"] = fields;
        }
        let body = serde_json::to_string(&response).map_err(|error| {
            McpError::internal_error(
                format!(
                    "failed to serialize `{}` tool schema response: {error}",
                    tool.name
                ),
                None,
            )
        })?;

        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(body),
        ]))
    }

    // ----- Canonical read/discover surface -----

    /// Canonical read-view navigation over a graph snapshot
    ///
    /// PR-8: takes the raw argument object (schema unchanged via the explicit
    /// `input_schema`) so a malformed `{workspace, request:{lens,params}}` wrapper is
    /// answered with shape guidance instead of rmcp's bare serde error.
    #[tool(
        description = "Read-view inspection of the hypergraph snapshot. Pass top-level `workspace` and `request: {lens, params}`; lens is `goto`, `zoom`, `show_body`, `show_callers` or `follow_trail`. Target: `qualified_name`, `node_id` (64 hex, or a unique 8+ hex prefix), or a workspace-relative `file` with `byte_start`/`byte_end` and/or `line_start`/`line_end`: any location of a response is a target as it is. `detail`: omitted (the default view), `overview`, `inspect` or `debug`. Envelope v2: `status` is `{answered, complete, exhaustive}`; a paged list is `page` (send `next_cursor` alone for the next page) and every other cut list has `<list>_page` with `hint` or `next_step`; an error's `data` has `kind`, `field` and, when one parses, `fix`. `budget` refuses a response larger than it (by its `token_cost`) and never trims. Coverage detail is opt-in (`include_coverage`). A stale snapshot is rebuilt in the background (the call waits up to 25 s, then answers with `stale_answer`). The tuning options (list limits, `budget`, `ids`, `debug`, `allow_stale_snapshot`, the map pane), the guide and every response field: `tool_schema(name=\"observe\")`.",
        input_schema = super::schema::observe_list_schema()
    )]
    pub(super) async fn observe(
        &self,
        args: rmcp::model::JsonObject,
    ) -> Result<CallToolResult, McpError> {
        let params = rmc_tools_params_request::parse_observe_params_v2(args)?;
        self.observe_typed(params).await
    }

    /// Typed body of [`Self::observe`], shared with in-crate tests.
    pub(super) async fn observe_typed(
        &self,
        params: ObserveParams,
    ) -> Result<CallToolResult, McpError> {
        // P10 R6: observe attaches the out-of-band and session caveats it observed under its guard.
        rmc_tools_observe::observe::observe(params, &self.runtime).await
    }

    /// Canonical target discovery over the graph-only substrate
    ///
    /// PR-8: takes the raw argument object (schema unchanged via the explicit
    /// `input_schema`) so a malformed `{workspace, request:{mode,params}}` wrapper is
    /// answered with shape guidance instead of rmcp's bare serde error.
    #[tool(
        description = "Target discovery over the hypergraph and BM25 indexes. Pass top-level `workspace` and `request: {mode, params}`; mode is `workspace_overview`, `lookup`, `by_content`, `similar_to`, `cluster`, `by_signature`, `by_attribute`, `structural`, `structural_summary` or `list_contents`. A row gives `qualified_name`, `item_kind` (or `node_kind`), `file`, lines and bytes: send it to `observe` as it is. Production code only by default (`include_tests`, `include_examples`). Envelope v2: `status` is `{answered, complete, exhaustive}`; `{answered: false, complete: true, exhaustive: true}` proves 0 findings (`page.total == 0`, clean `structural` scans), while an empty page past the end of a list is `answered: true`; the list is paged by `page` (top-level `cursor`: its `next_cursor`); an error's `data` has `kind`, `field` and, when one parses, `fix`. Every option is applied or refused; a clamped or unapplied value gets a `request_notice`. Semantic modes take `embedding_profile` and read cached item vectors (OpenRouter never embeds items on a read, only the single search query). Auto-prepares missing/stale hypergraph snapshots process-free. The tuning options (scan caps, `allow_stale_snapshot`), the guide and every response field: `tool_schema(name=\"discover\")`.",
        input_schema = super::schema::discover_list_schema()
    )]
    pub(super) async fn discover(
        &self,
        args: rmcp::model::JsonObject,
    ) -> Result<CallToolResult, McpError> {
        let request = serde_json::Value::Object(args.clone());
        let params = rmc_tools_params_request::parse_discover_params_v2(args)?;
        rmc_tools_discover::discover::discover_observed_with_request(
            params,
            Some(&request),
            &self.runtime,
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }

    /// Typed body of [`Self::discover`], shared with in-crate tests.
    #[cfg(test)]
    pub(super) async fn discover_typed(
        &self,
        params: DiscoverParams,
    ) -> Result<CallToolResult, McpError> {
        // P10 R6 / PR-17: discover observes the session freshness and the out-of-band edit state under
        // its read guard (stale/pending refusal or fresh snapshot read).
        rmc_tools_discover::discover::discover_observed(
            params,
            &self.runtime,
            self.runtime.workspace_locks(),
            Some(self.runtime.search_cache()),
        )
        .await
    }
}

#[cfg(test)]
#[path = "../tests/router_agent_surface_tests.rs"]
mod tests;
