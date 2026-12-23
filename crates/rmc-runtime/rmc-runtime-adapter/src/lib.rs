//! `rmc-runtime` — shared execution state and server lifecycle for rust-code-mcp.
//!
//! Owns `RuntimeState`, `ServerRuntime`, `SyncManager`, `WorkspaceLockRegistry`,
//! `SearchRuntimeCache`, project-path resolution, readiness gates, and startup
//! defaults. Sits above graph, indexing, edit, and filesystem services and below
//! `rmc-tools` / `rmc-server`.

// The sync-manager background task's async Send inference can exceed the
// default recursion limit when ServerRuntime spawns it.
#![recursion_limit = "512"]
#![warn(unreachable_pub, dead_code)]

pub use rmc_runtime_context::{
    ReducedCoverage, STATIC_PLAN_DISABLE_ENV, build_inputs, cold_settings_failure_tag, defaults,
    project_paths, search_cache, static_plan_bridge, static_plan_disabled,
};
pub use rmc_runtime_edit_sessions::{edit_refresh, edit_sessions, workspace_locks};
pub use rmc_runtime_search::{
    ArtifactQueryVectors, query_vectors, readiness, search_refresh, sync,
};
pub use rmc_runtime_server::server;
#[cfg(feature = "rust-edit")]
pub use rmc_runtime_state::edit_plan;
pub use rmc_runtime_state::state;

pub use build_inputs::*;
pub use defaults::*;
pub use edit_refresh::*;
pub use edit_sessions::*;
pub use search_cache::*;
pub use search_refresh::{EnsureBm25Outcome, ensure_bm25_fresh};
pub use server::*;
pub use state::*;
pub use sync::*;
pub use workspace_locks::*;

// The Wave 3 §3.5 MCP edit-surface wire types (the freshness token + simulate/check/act results).
#[cfg(feature = "rust-edit")]
pub use edit_plan::{
    ActEdit, CheckedEdit, DiffSummary, DisplayPosition, DomainFreshness, EffectGroup,
    FreshnessReport, GateAllowlistHit, GateBoundaryMatch, GateReason, GateVerdict, PlanToken,
    QualityDeltaReport, RefreshSetup, ReviewableDiff, ReviewableHunk, SimulatedEdit,
    annotate_with_allowlist, compute_plan_hash,
};

pub use rmc_workspace_fs::{ArtifactFs, ArtifactRoot, RootIdentity, WorkspaceFs, WorkspaceRoot};

#[cfg(feature = "process-test-support")]
#[doc(hidden)]
pub use rmc_graph_store::fingerprint::deny_processes_for_test;
