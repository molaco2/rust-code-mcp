//! Server-facing confined indexing facade.

use crate::indexing::{EditionSource, IndexStats, UnifiedIndexer};
use anyhow::Result;
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_workspace_fs::{ArtifactFs, WorkspaceFs};
use std::path::Path;
use std::time::{Duration, Instant};

pub struct IncrementalIndexRequest {
    pub workspace: WorkspaceFs,
    pub tantivy_root: ArtifactFs,
    pub backend: EmbeddingBackend,
    pub codebase_loc: Option<usize>,
    pub force_reindex: bool,
    pub snapshot: Option<rmc_graph_store::OpenedSnapshot>,
    /// Chosen by the host mode, never by the indexer: only the legacy Cargo mode passes `CargoMetadata`.
    pub edition_source: EditionSource,
}

#[derive(Debug)]
pub struct IncrementalIndexOutcome {
    pub stats: IndexStats,
    pub elapsed: Duration,
}

pub async fn index_project_incrementally(
    request: IncrementalIndexRequest,
) -> Result<IncrementalIndexOutcome> {
    let started = Instant::now();
    let mut indexer = UnifiedIndexer::for_bm25_with_backend(
        Path::new("unused"),
        request.tantivy_root,
        request.codebase_loc,
        request.backend,
    )
    .await?
    .with_edition_source(request.edition_source);
    let stats = indexer
        .index_workspace_with_snapshot(
            &request.workspace,
            request.snapshot.as_ref(),
            request.force_reindex,
        )
        .await?;
    Ok(IncrementalIndexOutcome {
        stats,
        elapsed: started.elapsed(),
    })
}

#[cfg(test)]
#[path = "../tests/incremental_service_tests.rs"]
mod tests;
