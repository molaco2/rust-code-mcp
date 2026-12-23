use super::*;

use crate::test_support::open_or_create_index;
use rmc_engine_search::schema::ChunkSchema;
use rmc_workspace_fs::ArtifactRoot;
use tempfile::TempDir;

#[test]
fn open_bm25_search_returns_err_for_missing_path() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let search = open_bm25_search(root);

    assert!(search.is_err());
}

#[test]
fn open_bm25_search_does_not_create_missing_path() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let _ = open_bm25_search(root);
    assert!(!temp_dir.path().join("meta.json").exists());
}

#[test]
fn open_bm25_search_returns_err_for_directory_without_meta_json() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let entry_count_before = std::fs::read_dir(temp_dir.path()).unwrap().count();
    let search = open_bm25_search(root);
    let entry_count_after = std::fs::read_dir(temp_dir.path()).unwrap().count();
    assert!(search.is_err());
    assert_eq!(entry_count_after, entry_count_before);
    assert!(!temp_dir.path().join("meta.json").exists());
}

#[test]
fn open_bm25_search_opens_valid_tantivy_index() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let schema = ChunkSchema::new();
    open_or_create_index(root.clone(), schema.schema().clone()).unwrap();
    let search = open_bm25_search(root);

    assert!(
        search.is_ok(),
        "Failed to open BM25 search: {:?}",
        search.err()
    );
}
