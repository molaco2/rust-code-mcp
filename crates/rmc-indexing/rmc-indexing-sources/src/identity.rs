//! Shared cache identity helpers for indexing artifacts.

use rmc_config::config::IndexerCoreConfig;
use rmc_workspace_fs::{RootIdentity, WorkspaceRoot};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Active BM25/source-state chunking identity.
///
/// BM25 chunk boundaries are shared across embedding profiles. Profile-specific
/// token budgets belong to embedding/cache policy, not Tantivy or source freshness
/// identity.
pub(crate) fn active_bm25_chunking_identity() -> String {
    IndexerCoreConfig::default()
        .with_env_overrides()
        .chunking_cache_salt()
}

/// Canonicalize a codebase path for stable cache identity.
///
/// Callers validate paths before indexing, but compatibility callers and
/// health probes may pass paths that do not exist yet. In that case, hash the
/// exact absolute platform path units under a separate fallback domain. A
/// display string is not an identity: on Unix it can collapse distinct
/// non-UTF paths to the same replacement-character spelling.
pub(crate) fn codebase_identity(codebase_path: &Path) -> String {
    match WorkspaceRoot::open(codebase_path) {
        Ok(root) => workspace_identity(root.identity()),
        Err(_) => {
            let absolute =
                std::path::absolute(codebase_path).unwrap_or_else(|_| codebase_path.to_path_buf());
            format!(
                "workspace-path-fallback:v2:{}",
                rmc_graph_model::workspace_hash(&absolute)
            )
        }
    }
}

pub(crate) fn workspace_identity(identity: RootIdentity) -> String {
    format!("workspace:{}:{}", identity.device(), identity.inode())
}

pub(crate) fn indexing_identity_for_workspace(
    identity: RootIdentity,
    chunking_identity: &str,
) -> String {
    format!(
        "index:v1:path{}:chunking{}",
        workspace_identity(identity),
        chunking_identity
    )
}

/// Stable identity for indexing artifacts.
pub(crate) fn indexing_identity(codebase_path: &Path, chunking_identity: &str) -> String {
    let canonical_path = codebase_identity(codebase_path);
    format!(
        "index:v1:path{}:chunking{}",
        canonical_path, chunking_identity
    )
}

/// Stable identity for BM25/Tantivy artifacts (path+chunking only).
///
/// This intentionally excludes embedder identity so Tantivy/source-state paths stay
/// stable when only the embedding model/identity changes.
pub(crate) fn tantivy_indexing_identity(codebase_path: &Path, chunking_identity: &str) -> String {
    let canonical_path = codebase_identity(codebase_path);
    format!(
        "index:v1:path{}:chunking{}",
        canonical_path, chunking_identity
    )
}

/// SHA-256 hex digest for a stable identity string.
pub(crate) fn identity_hash(identity: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(identity.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
#[path = "../tests/identity_tests.rs"]
mod tests;
