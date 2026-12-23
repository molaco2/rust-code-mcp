//! Host policy, paths, defaults, and the runtime's embedding cache.

pub mod build_inputs;
mod capture_cache;
pub mod defaults;
pub mod project_paths;
pub mod search_cache;
mod sidecar_cache;
pub mod static_plan_bridge;

pub use build_inputs::*;
pub use defaults::*;
pub use search_cache::*;
#[cfg(any(test, feature = "test-support"))]
pub use static_plan_bridge::static_plan_test_hooks;
pub use static_plan_bridge::{
    ReducedCoverage, STATIC_PLAN_DISABLE_ENV, cold_settings_failure_tag, static_plan_disabled,
};
