pub use rmc_tools_discover_model::discover::*;
pub use rmc_tools_discover_model::discover::{candidates, declarations, model, response};
use rmc_tools_discover_navigation::discover::navigation;
#[path = "discover_structural.rs"]
pub mod structural;
#[path = "discover_syntax_audits.rs"]
pub mod syntax_audits;
#[path = "discover_workspace_roles.rs"]
pub mod workspace_roles;
#[path = "discover_workspace_summary.rs"]
pub mod workspace_summary;
#[cfg(test)]
pub use rmc_tools_test_support::discover_support as test_support;

#[cfg(test)]
use rmc_graph_model::ItemKind;
#[cfg(test)]
use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
#[cfg(test)]
use rmc_tools_discover_model::discover::candidates::*;
#[cfg(test)]
use rmc_tools_discover_model::discover::response::*;
#[cfg(test)]
use std::time::Instant;
