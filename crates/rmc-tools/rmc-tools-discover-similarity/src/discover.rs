use rmc_tools_discover_content::discover::{content_candidates, content_search};
pub use rmc_tools_discover_model::discover::*;
pub use rmc_tools_discover_model::discover::{candidates, declarations, response};
use rmc_tools_discover_navigation::discover::navigation;
#[path = "discover_similarity.rs"]
pub mod similarity;
#[cfg(test)]
pub use rmc_tools_test_support::discover_support as test_support;

#[cfg(test)]
use crate::params::NavigationTargetParams;
#[cfg(test)]
use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
