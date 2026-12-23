pub use rmc_tools_discover_model::discover::*;
pub use rmc_tools_discover_model::discover::{candidates, declarations, response};
use rmc_tools_discover_navigation::discover::navigation;
pub const CONTENT_FETCH: usize = 50;
/// kNN fix 5.5: the most semantic items that a deep page of `by_content` reads.
pub const CONTENT_FETCH_MAX: usize = 500;
#[path = "discover_content_candidates.rs"]
pub mod content_candidates;
#[path = "discover_content_search.rs"]
pub mod content_search;
#[cfg(test)]
pub use rmc_tools_test_support::discover_support as test_support;
