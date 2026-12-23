//! Server-owned tasks and runtime shutdown.
#![recursion_limit = "512"]

use rmc_runtime_context::BuildInputPolicy;
#[cfg(test)]
use rmc_runtime_context::defaults;
use rmc_runtime_search::sync;
use rmc_runtime_state::state;
use rmc_workspace_fs::ArtifactRoot;

pub mod server;
pub use server::*;
