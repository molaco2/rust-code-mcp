//! Workspace identity and embedding-profile resolution shared by runtime callers.

use rmc_engine_embeddings::{EmbeddingBackend, resolve_profile};
use rmc_indexing::indexing::IndexingProjectPaths;
use rmc_workspace_fs::{ArtifactRel, WorkspaceFs};
use std::path::Path;

/// Runtime-facing Tantivy path and identity hashes derived for one workspace.
#[derive(Debug, Clone)]
pub struct ProjectPaths {
    pub dir_hash: String,
    pub indexing_identity: String,
    pub chunking_identity: String,
    pub tantivy_rel: ArtifactRel,
}

impl From<IndexingProjectPaths> for ProjectPaths {
    fn from(paths: IndexingProjectPaths) -> Self {
        Self {
            dir_hash: paths.dir_hash,
            indexing_identity: paths.indexing_identity,
            chunking_identity: paths.chunking_identity,
            tantivy_rel: paths.tantivy_rel,
        }
    }
}

/// Resolve an explicit embedding profile name or fall back to the server's automatic profile.
pub fn resolve_embedding_backend_for_mcp(
    embedding_profile: Option<&str>,
    directory: &Path,
) -> Result<EmbeddingBackend, String> {
    if let Some(profile) = embedding_profile {
        return Ok(EmbeddingBackend::from_profile(resolve_profile(
            profile, directory,
        )?));
    }
    Ok(crate::defaults::automatic_embedding_backend())
}

impl ProjectPaths {
    /// Derive the backend-independent Tantivy namespace for one admitted
    /// workspace without resolving an embedding profile or backend.
    pub fn from_workspace_bm25(workspace: &WorkspaceFs) -> Self {
        IndexingProjectPaths::from_workspace_bm25(workspace).into()
    }

    pub fn from_workspace(workspace: &WorkspaceFs, backend: &EmbeddingBackend) -> Self {
        IndexingProjectPaths::from_workspace(workspace, backend).into()
    }

    pub fn from_directory(dir: &Path, backend: &EmbeddingBackend) -> Self {
        IndexingProjectPaths::from_directory(dir, backend).into()
    }
}

#[cfg(test)]
#[path = "../tests/project_paths_tests.rs"]
mod tests;
