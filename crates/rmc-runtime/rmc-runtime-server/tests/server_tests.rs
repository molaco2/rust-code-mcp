use super::*;
use std::time::Duration;

fn artifact_root() -> ArtifactRoot {
    let path = tempfile::tempdir().unwrap().keep();
    ArtifactRoot::open(&path).unwrap()
}

fn test_runtime() -> ServerRuntime {
    ServerRuntime::new(3600, artifact_root()).unwrap()
}

#[test]
fn runtime_requires_host_artifact_root() {
    let missing = std::env::temp_dir().join("rmc-missing-artifact-root");
    let _ = std::fs::remove_dir_all(&missing);
    assert!(ArtifactRoot::open(&missing).is_err());
    let root = artifact_root();
    let identity = root.identity();
    let runtime = ServerRuntime::new(3600, root).unwrap();
    assert_eq!(runtime.state().artifact_root().identity(), identity);
}

#[tokio::test]
async fn runtime_status_reports_owned_empty_state() {
    let runtime = test_runtime();
    let status = runtime.state().status().await;

    assert!(status.sync.enabled);
    assert_eq!(status.sync.tracked_count, 0);
    assert_eq!(status.search_cache.entry_count, 0);
    assert!(!status.background_sync.enabled);
    assert!(!status.background_sync.running);
    let detail = status
        .background_sync
        .detail
        .expect("disabled background sync must carry a detail");
    assert!(
        detail.contains(crate::defaults::BACKGROUND_SYNC_ENV),
        "disabled-state detail must name the enabling knob: {}",
        detail
    );
    assert!(detail.contains("workspace(action=\"prepare\")"), "{detail}");
    assert_eq!(status.process.pid, std::process::id());
}

#[tokio::test]
async fn runtime_clear_workspace_clears_sync_tracking() {
    let runtime = test_runtime();
    let state = runtime.state();
    let workspace = tempfile::tempdir().expect("create temp workspace");

    state
        .sync_manager()
        .expect("runtime has sync manager")
        .track_directory(workspace.path().join("."))
        .await;
    let report = state
        .clear(RuntimeClearRequest {
            scope: RuntimeClearScope::Workspace,
            workspace: Some(workspace.path().to_path_buf()),
        })
        .await
        .expect("clear an admitted workspace");

    assert_eq!(report.sync_directories_untracked, 1);
    let status = state.status().await;
    assert_eq!(status.sync.tracked_count, 0);
}

#[tokio::test]
async fn runtime_clear_all_waits_for_workspace_operations() {
    let runtime = test_runtime();
    let state = runtime.state();
    let workspace = tempfile::tempdir().expect("create temp workspace");

    let guard = state
        .workspace_locks()
        .lock_exclusive(workspace.path())
        .await
        .expect("admit workspace");
    let clear_state = state.clone();
    let clear_task = tokio::spawn(async move {
        clear_state
            .clear(RuntimeClearRequest {
                scope: RuntimeClearScope::All,
                workspace: None,
            })
            .await
    });

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !clear_task.is_finished(),
        "global runtime clear should wait for in-flight workspace operations"
    );

    drop(guard);
    let report = tokio::time::timeout(Duration::from_secs(1), clear_task)
        .await
        .expect("runtime clear should complete after workspace operation finishes")
        .expect("clear task should not panic")
        .expect("global clear needs no admission");
    assert_eq!(report.scope, RuntimeClearScope::All);
}

#[tokio::test]
async fn runtime_background_sync_shutdown_stops_task() {
    let runtime = test_runtime();
    runtime.start_background_sync();

    let running_status = runtime.state().status().await;
    assert!(running_status.background_sync.enabled);
    assert!(running_status.background_sync.running);
    assert!(
        running_status.background_sync.detail.is_none(),
        "enabled background sync carries no disabled-state detail"
    );

    let report = runtime.shutdown_gracefully(Duration::from_secs(1)).await;

    assert_eq!(report.tasks_total, 1);
    assert_eq!(report.tasks_completed, 1);
    assert!(!report.timed_out);

    let stopped_status = runtime.state().status().await;
    assert!(!stopped_status.background_sync.running);
}
