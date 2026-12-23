use super::*;
use rmc_indexing::indexing::open_bm25_search;
use tempfile::TempDir;

struct ArtifactCleanup {
    artifact_root: rmc_workspace_fs::ArtifactFs,
    tantivy_rel: rmc_workspace_fs::ArtifactRel,
}

impl ArtifactCleanup {
    fn new(paths: &ProjectPaths, runtime: &rmc_runtime::RuntimeState) -> Self {
        let cleanup = Self {
            artifact_root: runtime.artifact_root().clone(),
            tantivy_rel: paths.tantivy_rel.clone(),
        };
        cleanup.clean();
        cleanup
    }

    fn clean(&self) {
        let _ = self
            .artifact_root
            .remove_tree_bounded(&self.tantivy_rel, rmc_workspace_fs::MAX_FILES_OPENED);
    }
}

impl Drop for ArtifactCleanup {
    fn drop(&mut self) {
        self.clean();
    }
}

#[tokio::test]
async fn test_index_codebase_invalid_directory() {
    let params = IndexCodebaseParams {
        directory: "/nonexistent/path".to_string(),
        force_reindex: None,
        model: None,
        embedding_profile: None,
    };

    let runtime = crate::test_support::test_runtime();
    let result = index_codebase(params, &runtime, None, None).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_index_codebase_not_a_directory() {
    let temp_dir = TempDir::new().unwrap();
    let file_path = temp_dir.path().join("test.txt");
    std::fs::write(&file_path, "test").unwrap();

    let params = IndexCodebaseParams {
        directory: file_path.to_string_lossy().to_string(),
        force_reindex: None,
        model: None,
        embedding_profile: None,
    };

    let runtime = crate::test_support::test_runtime();
    let result = index_codebase(params, &runtime, None, None).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_index_codebase_success() {
    let temp_dir = TempDir::new().unwrap();
    let test_codebase = temp_dir.path().join("codebase");
    std::fs::create_dir(&test_codebase).unwrap();
    std::fs::write(
        test_codebase.join("test.rs"),
        "fn main() { println!(\"hello\"); }",
    )
    .unwrap();
    let paths = ProjectPaths::from_directory(&test_codebase, &automatic_embedding_backend());
    let runtime = crate::test_support::test_runtime();
    let _cleanup = ArtifactCleanup::new(&paths, &runtime);

    let params = IndexCodebaseParams {
        directory: test_codebase.to_string_lossy().to_string(),
        force_reindex: None,
        model: None,
        embedding_profile: None,
    };

    let result = index_codebase(params, &runtime, None, None).await;
    assert!(result.is_ok());
    let tantivy_root = runtime.open_tantivy_root(&paths.tantivy_rel).unwrap();
    assert!(
        tantivy_root
            .stat(&rmc_workspace_fs::ArtifactRel::new("meta.json").unwrap())
            .is_ok()
    );
    assert!(open_bm25_search(tantivy_root).is_ok());
}

fn stats(total: usize, indexed: usize, unchanged: usize, skipped: usize) -> IndexStats {
    IndexStats {
        total_files: total,
        indexed_files: indexed,
        unchanged_files: unchanged,
        skipped_files: skipped,
        total_chunks: 0,
        chunks_in_index: None,
    }
}

/// output-9 step 6: an up-to-date run is JSON, and it gives the chunks of the index, not the 0
/// chunks that the run wrote.
#[test]
fn up_to_date_result_is_json_with_the_chunks_of_the_index() {
    let mut stats = stats(28, 0, 28, 0);
    stats.chunks_in_index = Some(120);
    let result = index_codebase_result(
        &stats,
        "/workspace",
        "disabled",
        false,
        std::time::Duration::from_millis(33),
        Vec::new(),
    );
    let json = serde_json::to_value(&result).expect("serializes");
    assert_eq!(json["outcome"], "up_to_date");
    assert!(json.get("rebuild_reason").is_none());
    assert_eq!(json["files"]["unchanged"], 28);
    assert_eq!(json["files"]["indexed"], 0);
    assert_eq!(json["chunks"]["in_index"], 120);
    assert_eq!(json["chunks"]["written"], 0);
    assert_eq!(json["indexing_mode"], "bm25_only");
    assert_eq!(json["elapsed_ms"], 33);
    assert!(json.get("ignored_params").is_none());
}

#[test]
fn skip_only_run_is_not_up_to_date_and_not_empty() {
    let result = index_codebase_result(
        &stats(28, 0, 0, 28),
        "/workspace",
        "disabled",
        false,
        std::time::Duration::from_millis(33),
        Vec::new(),
    );
    assert_eq!(result.outcome, "no_updates_needed");
    assert_eq!(result.files.rust, 28);
    assert_eq!(result.files.skipped_or_removed, 28);
}

#[test]
fn no_rust_files_only_when_total_is_zero_and_ignored_params_are_named() {
    let result = index_codebase_result(
        &stats(0, 0, 0, 0),
        "/workspace",
        "disabled",
        false,
        std::time::Duration::from_millis(33),
        ignored_params(Some("qwen3-0.6b"), Some("local-cpu-small")),
    );
    assert_eq!(result.outcome, "no_rust_files");
    assert_eq!(result.ignored_params, vec!["embedding_profile", "model"]);
}

#[test]
fn a_written_index_names_its_rebuild_reason() {
    let mut written = stats(10, 10, 0, 0);
    written.total_chunks = 40;
    written.chunks_in_index = Some(40);
    let forced = index_codebase_result(
        &written,
        "/workspace",
        "disabled",
        true,
        std::time::Duration::from_millis(1),
        Vec::new(),
    );
    assert_eq!(forced.outcome, "indexed");
    assert_eq!(forced.rebuild_reason, Some("force_reindex"));
    assert_eq!(forced.chunks.written, 40);
    let changed = index_codebase_result(
        &written,
        "/workspace",
        "disabled",
        false,
        std::time::Duration::from_millis(1),
        Vec::new(),
    );
    assert_eq!(changed.rebuild_reason, Some("source_changed"));
}

#[test]
fn ignored_params_names_no_field_when_none_is_set() {
    assert!(ignored_params(None, None).is_empty());
}

#[tokio::test]
async fn index_codebase_runs_exclusively_without_read_semaphore_contention() {
    let temp_dir = TempDir::new().unwrap();
    let busy_ws = temp_dir.path().join("busy-readers");
    let busy_ws_2 = temp_dir.path().join("busy-readers-2");
    let target_ws = temp_dir.path().join("target-index");
    std::fs::create_dir(&busy_ws).unwrap();
    std::fs::create_dir(&busy_ws_2).unwrap();
    std::fs::create_dir(&target_ws).unwrap();
    std::fs::write(
        target_ws.join("lib.rs"),
        "pub fn indexed_value() -> u32 { 7 }\n",
    )
    .unwrap();

    let runtime = crate::test_support::test_runtime();
    let paths = ProjectPaths::from_directory(&target_ws, &automatic_embedding_backend());
    let _cleanup = ArtifactCleanup::new(&paths, &runtime);

    // Hold all READ_ADMISSION_LIMIT global read permits across two other workspaces (12 + 1).
    let entered = std::sync::Arc::new(tokio::sync::Barrier::new(
        rmc_runtime::READ_ADMISSION_LIMIT + 1,
    ));
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let mut readers = Vec::new();
    for idx in 0..rmc_runtime::READ_ADMISSION_LIMIT {
        let dir = if idx < rmc_runtime::WORKSPACE_READ_LIMIT {
            busy_ws.clone()
        } else {
            busy_ws_2.clone()
        };
        let locks = runtime.workspace_locks().clone();
        let entered = std::sync::Arc::clone(&entered);
        let mut release = release_rx.clone();
        readers.push(tokio::spawn(async move {
            let guard = locks.lock_shared(&dir).await.unwrap();
            guard
                .run_read(move |guard| async move {
                    let _guard = guard;
                    entered.wait().await;
                    let _ = release.wait_for(|done| *done).await;
                })
                .await
                .unwrap();
        }));
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.wait())
        .await
        .expect("all global read permits acquired");

    let params = IndexCodebaseParams {
        directory: target_ws.to_string_lossy().to_string(),
        force_reindex: None,
        model: None,
        embedding_profile: None,
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        index_codebase(params, &runtime, None, None),
    )
    .await
    .expect("index_codebase must not stall behind saturated read semaphores");
    assert!(result.is_ok(), "index_codebase failed: {result:?}");

    let _ = release_tx.send(true);
    for reader in readers {
        reader.await.unwrap();
    }
}
