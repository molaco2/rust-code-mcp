//! Graph build, index, runtime, health, unified workspace, and edit endpoint behavior.

#[cfg(feature = "rust-edit")]
pub mod edit;
#[cfg(feature = "rust-edit")]
pub mod edit_params;
pub mod graph_core_build;
pub mod health;
pub mod index;
pub mod runtime;
pub mod workspace;

pub use graph_core_build::build_hypergraph;
pub use rmc_tools_common::response;
pub use rmc_tools_params_request as params;

#[cfg(test)]
pub use rmc_tools_test_support as test_support;
