//! Search readiness, post-edit refresh, and background sync.
#![recursion_limit = "512"]

use rmc_runtime_context::{BuildInputPolicy, SearchRuntimeCache, defaults, project_paths};
use rmc_runtime_edit_sessions::{
    ReadFreshness, WorkspaceLockError, WorkspaceLockGuard, WorkspaceLockRegistry, workspace_locks,
};

mod embedder_summary_cache;
pub mod embedding_carry;
pub mod query_vectors;
pub mod readiness;
pub mod search_refresh;
pub mod sync;
pub use query_vectors::ArtifactQueryVectors;
pub use search_refresh::{EnsureBm25Outcome, ensure_bm25_fresh};
pub use sync::{SyncManager, SyncManagerStatus};

#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/readiness_test_support.rs"]
pub mod test_support;
