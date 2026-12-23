use super::*;
use rmc_workspace_fs::WorkspaceRoot;

#[test]
fn bm25_namespace_is_profile_independent() {
    let temp = tempfile::tempdir().unwrap();
    let cpu = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let remote = EmbeddingBackend::from_profile_name("openrouter-qwen3-8b").unwrap();
    let cpu_paths = ProjectPaths::from_directory(temp.path(), &cpu);
    let remote_paths = ProjectPaths::from_directory(temp.path(), &remote);
    assert_eq!(cpu_paths.tantivy_rel, remote_paths.tantivy_rel);
    assert_eq!(cpu_paths.chunking_identity, remote_paths.chunking_identity);
}

#[test]
fn from_workspace_bm25_matches_backend_paths_without_backend() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = WorkspaceRoot::open(manifest_dir).unwrap().handle();
    let cpu = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let remote = EmbeddingBackend::from_profile_name("openrouter-qwen3-8b").unwrap();

    let bm25 = ProjectPaths::from_workspace_bm25(&workspace);
    for expected in [
        ProjectPaths::from_workspace(&workspace, &cpu),
        ProjectPaths::from_workspace(&workspace, &remote),
    ] {
        assert_eq!(bm25.dir_hash, expected.dir_hash);
        assert_eq!(bm25.indexing_identity, expected.indexing_identity);
        assert_eq!(bm25.chunking_identity, expected.chunking_identity);
        assert_eq!(bm25.tantivy_rel, expected.tantivy_rel);
    }
}
