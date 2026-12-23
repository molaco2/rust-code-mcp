//! Shared runtime state and its edit coordinator.
#![recursion_limit = "512"]

#[cfg(test)]
use rmc_runtime_context::SearchRuntimeCacheKey;
use rmc_runtime_context::{
    BuildInputPolicy, RefreshLease, RefreshRetry, SearchRuntimeCache, SearchRuntimeCacheStatus,
    SetupReason, SetupRequired, defaults,
};
#[cfg(feature = "rust-edit")]
use rmc_runtime_context::{automatic_embedding_backend, project_paths};
#[cfg(feature = "rust-edit")]
pub mod edit_plan;
#[cfg(feature = "rust-edit")]
use rmc_runtime_edit_sessions::edit_refresh;
use rmc_runtime_edit_sessions::edit_refresh::load_enforcement_config;
use rmc_runtime_edit_sessions::{
    EditSessionRegistry, ExternalEditState, ReadFreshness, WorkspaceLockError, WorkspaceLockGuard,
    WorkspaceLockRegistry, edit_sessions,
};
#[cfg(feature = "rust-edit")]
use rmc_runtime_search::search_refresh;
use rmc_runtime_search::{SyncManager, SyncManagerStatus, readiness};

pub mod state;
pub use state::*;
