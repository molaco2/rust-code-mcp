//! `rmc-server` — RMCP adapter and compatibility facade.
//!
//! Owns the RMCP tool router (`SearchToolRouter`) and re-exports the migrated
//! crates (`rmc-runtime`, `rmc-tools`) under their historical
//! `rmc_server::{mcp,tools}` paths for downstream compatibility.

// The sync-manager background task's async Send inference can exceed the
// default recursion limit when ServerRuntime spawns it.
#![recursion_limit = "512"]
#![warn(unreachable_pub, dead_code)]

pub mod mcp;
pub mod router;
pub mod tools;

pub use router::SearchToolRouter;
pub use router::SearchToolRouter as SearchTool;
