use super::*;
use tempfile::TempDir;

#[tokio::test]
async fn test_sync_manager_creation() {
    let sync_manager = SyncManager::with_defaults(300);
    assert_eq!(sync_manager.interval, Duration::from_secs(300));
}

#[tokio::test]
async fn test_track_directory() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let test_dir = temp_dir.path().join("test");
    std::fs::create_dir(&test_dir).unwrap();

    // Track directory
    sync_manager.track_directory(test_dir.clone()).await;

    let tracked = sync_manager.get_tracked_directories().await;
    assert!(tracked.contains(&test_dir));
    assert_eq!(tracked.len(), 1);
}

#[tokio::test]
async fn test_untrack_directory() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let test_dir = temp_dir.path().join("test");
    std::fs::create_dir(&test_dir).unwrap();

    // Track and then untrack
    sync_manager.track_directory(test_dir.clone()).await;
    sync_manager.untrack_directory(&test_dir).await;

    let tracked = sync_manager.get_tracked_directories().await;
    assert!(tracked.is_empty());
}

#[tokio::test]
async fn test_track_directory_canonicalizes_existing_path() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let project_dir = temp_dir.path().join("project");
    std::fs::create_dir(&project_dir).unwrap();
    let dotted_dir = project_dir.join(".");

    sync_manager.track_directory(dotted_dir).await;

    let tracked = sync_manager.get_tracked_directories().await;
    assert_eq!(tracked, vec![std::fs::canonicalize(&project_dir).unwrap()]);
}

#[tokio::test]
async fn test_untrack_directory_canonicalizes_existing_path() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let project_dir = temp_dir.path().join("project");
    std::fs::create_dir(&project_dir).unwrap();

    sync_manager.track_directory(project_dir.clone()).await;
    sync_manager.untrack_directory(&project_dir.join(".")).await;

    let tracked = sync_manager.get_tracked_directories().await;
    assert!(tracked.is_empty());
}

#[tokio::test]
async fn test_untrack_all_directories() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let dir1 = temp_dir.path().join("test1");
    let dir2 = temp_dir.path().join("test2");
    std::fs::create_dir(&dir1).unwrap();
    std::fs::create_dir(&dir2).unwrap();
    sync_manager.track_directory(dir1).await;
    sync_manager.track_directory(dir2).await;

    let count = sync_manager.untrack_all_directories().await;

    assert_eq!(count, 2);
    let tracked = sync_manager.get_tracked_directories().await;
    assert!(tracked.is_empty());
}

#[tokio::test]
async fn runtime_sync_status_reports_tracked_directories() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let dir1 = temp_dir.path().join("test1");
    let dir2 = temp_dir.path().join("test2");
    std::fs::create_dir(&dir1).unwrap();
    std::fs::create_dir(&dir2).unwrap();
    sync_manager.track_directory(dir2.clone()).await;
    sync_manager.track_directory(dir1.clone()).await;

    let status = sync_manager.status().await;

    assert_eq!(status.tracked_count, 2);
    assert_eq!(
        status.tracked_directories,
        vec![dir1.display().to_string(), dir2.display().to_string()]
    );
    assert_eq!(sync_manager.tracked_count().await, 2);
}

#[tokio::test]
async fn test_track_multiple_directories() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let dir1 = temp_dir.path().join("test1");
    let dir2 = temp_dir.path().join("test2");
    let dir3 = temp_dir.path().join("test3");
    std::fs::create_dir(&dir1).unwrap();
    std::fs::create_dir(&dir2).unwrap();
    std::fs::create_dir(&dir3).unwrap();

    sync_manager.track_directory(dir1.clone()).await;
    sync_manager.track_directory(dir2.clone()).await;
    sync_manager.track_directory(dir3.clone()).await;

    let tracked = sync_manager.get_tracked_directories().await;
    assert_eq!(tracked.len(), 3);
    assert!(tracked.contains(&dir1));
    assert!(tracked.contains(&dir2));
    assert!(tracked.contains(&dir3));
}

#[tokio::test]
async fn test_track_same_directory_twice() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = TempDir::new().unwrap();
    let test_dir = temp_dir.path().join("test");
    std::fs::create_dir(&test_dir).unwrap();

    sync_manager.track_directory(test_dir.clone()).await;
    sync_manager.track_directory(test_dir.clone()).await;

    let tracked = sync_manager.get_tracked_directories().await;
    assert_eq!(tracked.len(), 1); // Should not duplicate
}

#[tokio::test]
async fn background_sync_tracking_is_profile_agnostic() {
    let sync_manager = SyncManager::with_defaults(300);
    let temp_dir = tempfile::tempdir().unwrap();
    let gpu_backend =
        rmc_engine_embeddings::EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let cpu_backend =
        rmc_engine_embeddings::EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    std::fs::create_dir(temp_dir.path().join("gpu")).unwrap();
    std::fs::create_dir(temp_dir.path().join("cpu")).unwrap();

    assert!(
        sync_manager
            .track_directory_for_backend(temp_dir.path().join("gpu"), &gpu_backend)
            .await
    );
    assert!(
        sync_manager
            .track_directory_for_backend(temp_dir.path().join("cpu"), &cpu_backend)
            .await
    );
    assert_eq!(sync_manager.get_tracked_directories().await.len(), 2);
}

#[tokio::test]
async fn sync_directory_runs_exclusively_without_read_semaphore_contention() {
    let temp_dir = TempDir::new().unwrap();
    let artifacts = temp_dir.path().join("artifacts");
    let busy_ws = temp_dir.path().join("busy-readers");
    let busy_ws_2 = temp_dir.path().join("busy-readers-2");
    let sync_ws = temp_dir.path().join("sync-target");
    std::fs::create_dir(&artifacts).unwrap();
    std::fs::create_dir(&busy_ws).unwrap();
    std::fs::create_dir(&busy_ws_2).unwrap();
    std::fs::create_dir(&sync_ws).unwrap();
    std::fs::write(sync_ws.join("lib.rs"), "pub fn synced() -> u32 { 1 }\n").unwrap();

    let artifact_root = rmc_workspace_fs::ArtifactRoot::open(&artifacts)
        .unwrap()
        .handle();
    let sync_manager = SyncManager::with_defaults(300);
    let workspace_locks = sync_manager.workspace_locks.clone();
    sync_manager
        .bind_artifact_root(artifact_root.clone())
        .unwrap();
    sync_manager
        .bind_input_policy(Arc::new(crate::BuildInputPolicy::default()))
        .unwrap();

    // Seed an existing BM25 index directory so `sync_directory_now` exercises the full confined
    // incremental rebuild path under `run_exclusive_async`.
    let backend = automatic_embedding_backend();
    let sync_fs = WorkspaceRoot::open(&sync_ws).unwrap().handle();
    let paths = crate::project_paths::ProjectPaths::from_workspace(&sync_fs, &backend);
    artifact_root.mkdir_all(&paths.tantivy_rel).unwrap();
    let tantivy_root = artifact_root.open_subroot(&paths.tantivy_rel).unwrap();
    index_project_incrementally(IncrementalIndexRequest {
        workspace: sync_fs,
        tantivy_root,
        backend,
        codebase_loc: None,
        force_reindex: true,
        snapshot: None,
        edition_source: rmc_indexing::indexing::EditionSource::default(),
    })
    .await
    .unwrap();

    // Saturate all READ_ADMISSION_LIMIT global read permits across two other workspaces (12 + 1).
    let entered = Arc::new(tokio::sync::Barrier::new(
        crate::workspace_locks::READ_ADMISSION_LIMIT + 1,
    ));
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let mut readers = Vec::new();
    for idx in 0..crate::workspace_locks::READ_ADMISSION_LIMIT {
        let dir = if idx < crate::workspace_locks::WORKSPACE_READ_LIMIT {
            busy_ws.clone()
        } else {
            busy_ws_2.clone()
        };
        let locks = workspace_locks.clone();
        let entered = Arc::clone(&entered);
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
    tokio::time::timeout(Duration::from_secs(5), entered.wait())
        .await
        .expect("all global read permits acquired");

    std::fs::write(sync_ws.join("lib.rs"), "pub fn synced() -> u32 { 2 }\n").unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        sync_manager.sync_directory_now(&sync_ws),
    )
    .await
    .expect("sync_directory_now must not stall behind saturated read semaphores")
    .expect("sync_directory_now succeeds");

    let _ = release_tx.send(true);
    for reader in readers {
        reader.await.unwrap();
    }
}
