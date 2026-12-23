//! Compact opt-in edit endpoints: ONLY `simulate` and `act` under `#[cfg(feature = "rust-edit")]`.
//!
//! `simulate` unifies edit planning (`allow_rebuild: true`, default), strictly read-only dry-check
//! (`allow_rebuild: false`, retiring `check`), paginated diff preview, and bounded `delete_cascade`
//! discovery (moved from `discover`, with optional direct `PlanToken` minting).
//! `act` is the sole source-mutating verb: commits edits (`op` immediate or `token` deferred) OR
//! recovers interrupted `.rmc-journal` transactions (`action: "recover"`, retiring `recover_workspace`).

use rmcp::{
    ErrorData as McpError, handler::server::wrapper::Parameters, model::CallToolResult, tool,
    tool_router,
};

use super::{SearchToolRouter, canonical_envelope};

#[tool_router(router = edit_surface_router, vis = "pub(super)")]
impl SearchToolRouter {
    /// Project a structured code edit, dry-check read-only, or discover a bounded delete cascade
    /// without modifying any files.
    #[tool(
        description = "Dry-run edit planning, read-only check, and bounded `delete_cascade` discovery without modifying files. Two mutually exclusive shapes: (1) `{workspace, op, allow_rebuild?, hunk_cursor?, hunk_limit?}`: projects any tagged `EditOp` variant (see `input_schema` / `tool_schema(name=\"simulate\")`) returning gate verdict, `diff_summary`, paginated `diff`, and `quality`. `allow_rebuild: true` (default) refreshes stale snapshots and mints a `token`; `allow_rebuild: false` is strictly read-only (no rebuild, subprocess, or token). `bounded_delete` never auto-discovers a cascade; its optional `witness` `{graph_id, digest}` refuses unless unchanged, executable, and selects exactly root + dependents. (2) `{workspace, delete_cascade: {target, max_nodes?, full_policy_identity?, mint_token?}, hunk_cursor?, hunk_limit?}`: proposes read-only (max_nodes <= 256; nothing rebuilt) root, boundaries, digest, witness, and exact `bounded_delete` op; `mint_token: true` also projects and mints a `token`."
    )]
    pub(super) async fn simulate(
        &self,
        Parameters(params): Parameters<rmc_tools_lifecycle::edit_params::SimulateEditParams>,
    ) -> Result<CallToolResult, McpError> {
        canonical_envelope(
            "simulate",
            rmc_tools_lifecycle::edit::simulate_edit(&self.runtime, params).await?,
        )
    }

    /// Apply a structured code edit (immediate or deferred via token) OR recover an interrupted
    /// workspace transaction (`action: "recover"`).
    #[tool(
        description = "Sole source-mutating verb (`--features rust-edit` only). Two mutually exclusive shapes: (1) `{workspace, action?: \"apply\", op, token?}`: commits `op` through the semantic gate and `.rmc-journal` (omit `token` for immediate apply, or pass a `simulate` `token`). Runs no caller subprocess (Cargo proof checks use read-only toolchain probes). (2) `{workspace, action: \"recover\"}`: finishes an interrupted `.rmc-journal` under the writer lease without applying an edit or rebuilding."
    )]
    pub(super) async fn act(
        &self,
        Parameters(params): Parameters<rmc_tools_lifecycle::edit_params::ActEditParams>,
    ) -> Result<CallToolResult, McpError> {
        canonical_envelope(
            "act",
            rmc_tools_lifecycle::edit::act_edit(&self.runtime, params).await?,
        )
    }
}
