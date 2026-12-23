// rmc-boundary: test-tooling
//! RW-05 — two writers / process-shared edit lease.
//!
//! Cross-process proof that only one process may hold the per-call Frontend workspace edit lease,
//! and that `EditSessionRegistry::lease_for_workspace` refuses with the stable
//! `workspace_session_busy` code while another process holds the lease — and releases immediately
//! on drop so idle MCP never blocks external writers.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rmc_runtime::{
    ArtifactRoot, EditSessionRegistry, WORKSPACE_SESSION_BUSY, WorkspaceRoot,
    try_hold_workspace_edit_lease,
};
use rmc_workspace_fs::{ArtifactFs, WorkspaceFs};

fn open_artifacts(path: &Path) -> ArtifactFs {
    ArtifactRoot::open(path).expect("artifact root").handle()
}

fn workspace_handle(path: &Path) -> WorkspaceFs {
    WorkspaceRoot::open(path).expect("workspace root").handle()
}

/// Child holds the process-shared edit lease; parent per-call lease acquisition refuses busy,
/// then admits immediately after the child releases — and drops cleanly so a subsequent caller
/// can acquire right away.
#[test]
fn two_process_edit_lease_one_winner_one_busy() {
    if std::env::var("RMC_EDIT_LEASE_IT_CHILD").as_deref() == Ok("winner") {
        let artifact_path = PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_IT_ARTIFACT").unwrap());
        let workspace_path =
            PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_IT_WORKSPACE").unwrap());
        let ready = PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_IT_READY").unwrap());
        let release = PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_IT_RELEASE").unwrap());

        let artifacts = open_artifacts(&artifact_path);
        let workspace_fs = workspace_handle(&workspace_path);
        let held = try_hold_workspace_edit_lease(&artifacts, &workspace_fs)
            .expect("child must own the workspace edit lease");
        std::fs::write(&ready, b"locked").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !release.exists() {
            assert!(
                Instant::now() < deadline,
                "parent did not release edit-lease child"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(held);
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let artifact_path = temp.path().join("artifacts");
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&artifact_path).unwrap();
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(
        workspace.join("src/lib.rs"),
        "pub fn value() -> i32 { 1 }\n",
    )
    .unwrap();
    let workspace = std::fs::canonicalize(workspace).unwrap();
    let workspace_fs = workspace_handle(&workspace);
    let artifacts = open_artifacts(&artifact_path);
    let ready = temp.path().join("entered");
    let release = temp.path().join("release");

    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg("two_process_edit_lease_one_winner_one_busy")
        .arg("--nocapture")
        .env("RMC_EDIT_LEASE_IT_CHILD", "winner")
        .env("RMC_EDIT_LEASE_IT_ARTIFACT", &artifact_path)
        .env("RMC_EDIT_LEASE_IT_WORKSPACE", &workspace)
        .env("RMC_EDIT_LEASE_IT_READY", &ready)
        .env("RMC_EDIT_LEASE_IT_RELEASE", &release);
    let mut child = child.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "child did not acquire the workspace edit lease"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let registry = EditSessionRegistry::new();
    let message = match registry.lease_for_workspace(&workspace_fs, &artifacts) {
        Ok(_) => panic!("second process must refuse while workspace edit lease is held"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        message.contains(WORKSPACE_SESSION_BUSY),
        "expected stable refuse message, got: {message}"
    );

    std::fs::write(&release, b"release").unwrap();
    let child_status = child.wait().unwrap();
    assert!(child_status.success(), "winning edit-lease child failed");

    let lease = registry
        .lease_for_workspace(&workspace_fs, &artifacts)
        .expect("per-call lease admits after winner releases");
    drop(lease);
    try_hold_workspace_edit_lease(&artifacts, &workspace_fs)
        .expect("dropping per-call lease releases OS lock immediately");
}
