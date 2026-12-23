use super::*;
use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};

#[tokio::test]
async fn facade_reuses_unchanged_confined_workspace() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(workspace_dir.path().join("lib.rs"), "pub fn value() {}\n").unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let first = index_project_incrementally(IncrementalIndexRequest {
        workspace: workspace.clone(),
        tantivy_root: artifacts.clone(),
        backend: EmbeddingBackend::default(),
        codebase_loc: None,
        force_reindex: false,
        snapshot: None,
        edition_source: EditionSource::None,
    })
    .await
    .unwrap();
    let second = index_project_incrementally(IncrementalIndexRequest {
        workspace,
        tantivy_root: artifacts,
        backend: EmbeddingBackend::default(),
        codebase_loc: None,
        force_reindex: false,
        snapshot: None,
        edition_source: EditionSource::None,
    })
    .await
    .unwrap();
    assert_eq!(first.stats.indexed_files, 1);
    assert_eq!(second.stats.unchanged_files, 1);
}
