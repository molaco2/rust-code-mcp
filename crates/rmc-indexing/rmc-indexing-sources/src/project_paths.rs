//! Pure derivation of the confined Tantivy namespace for one workspace.

use crate::identity::{
    active_bm25_chunking_identity, identity_hash, indexing_identity,
    indexing_identity_for_workspace, tantivy_indexing_identity,
};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_workspace_fs::{ArtifactRel, WorkspaceFs};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Confined Tantivy index path and identity hashes derived for one workspace.
#[derive(Debug, Clone)]
pub struct IndexingProjectPaths {
    pub dir_hash: String,
    pub indexing_identity: String,
    pub chunking_identity: String,
    pub tantivy_rel: ArtifactRel,
}

impl IndexingProjectPaths {
    /// Derive the backend-independent Tantivy namespace for one admitted
    /// workspace.
    pub fn from_workspace_bm25(workspace: &WorkspaceFs) -> Self {
        Self::from_workspace_with_chunking_identity(workspace, active_bm25_chunking_identity())
    }

    pub fn from_workspace(workspace: &WorkspaceFs, backend: &EmbeddingBackend) -> Self {
        let _ = backend;
        Self::from_workspace_bm25(workspace)
    }

    pub fn from_workspace_with_chunking_identity(
        workspace: &WorkspaceFs,
        chunking_identity: String,
    ) -> Self {
        let indexing_identity =
            indexing_identity_for_workspace(workspace.identity(), &chunking_identity);
        let dir_hash = identity_hash(&crate::identity::workspace_identity(workspace.identity()));
        let tantivy_hash = identity_hash(&indexing_identity);
        Self {
            dir_hash,
            indexing_identity,
            chunking_identity,
            tantivy_rel: ArtifactRel::new(&format!("index/{tantivy_hash}"))
                .expect("hex index key is relative"),
        }
    }

    pub fn from_directory(dir: &Path, backend: &EmbeddingBackend) -> Self {
        let _ = backend;
        Self::from_directory_with_chunking_identity(dir, active_bm25_chunking_identity())
    }

    fn from_directory_with_chunking_identity(dir: &Path, chunking_identity: String) -> Self {
        let dir_hash = dir_hash(dir);
        let indexing_identity = indexing_identity(dir, &chunking_identity);
        let tantivy_hash = identity_hash(&tantivy_indexing_identity(dir, &chunking_identity));
        Self {
            dir_hash,
            indexing_identity,
            chunking_identity,
            tantivy_rel: ArtifactRel::new(&format!("index/{tantivy_hash}"))
                .expect("hex index key is relative"),
        }
    }
}

fn dir_hash(dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(crate::identity::codebase_identity(dir).as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
#[path = "../tests/project_paths_tests.rs"]
mod tests;
