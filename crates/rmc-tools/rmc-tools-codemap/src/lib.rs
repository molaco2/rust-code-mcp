//! Standalone `build_codemap` MCP tool endpoint.

pub mod codemap;
pub mod wire;

pub use codemap::handle_build_codemap;
pub use rmc_tools_common::{graph, response};
pub use rmc_tools_params_request as params;
pub use wire::{WireCodemap, WireCodemapEdge, WireCodemapNode};

#[cfg(test)]
pub(crate) mod test_support;
