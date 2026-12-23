pub use rmc_tools_discover_model::discover::*;
pub use rmc_tools_discover_model::discover::{candidates, declarations, response};
#[path = "discover_navigation.rs"]
pub mod navigation;
#[cfg(test)]
pub use rmc_tools_test_support::discover_support as test_support;

#[cfg(test)]
use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
