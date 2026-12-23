// rmc-boundary: test-tooling
//! Per-call Frontend writer lease ownership under exclusive local workspace guards.

use std::path::{Path, PathBuf};

use rmc_graph_store::{WORKSPACE_SESSION_BUSY, try_hold_workspace_edit_lease};
use rmc_runtime_edit_sessions::{EditSessionRegistry, WorkspaceLockRegistry};
use rmc_workspace_fs::{ArtifactFs, ArtifactRoot, WorkspaceFs, WorkspaceRoot};

struct Fixture {
    _directory: tempfile::TempDir,
    workspace_path: PathBuf,
    workspace: WorkspaceFs,
    artifacts: ArtifactFs,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let target =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/shared-edit-lease");
        std::fs::create_dir_all(&target)?;
        let directory = tempfile::tempdir_in(target)?;
        let workspace_path = directory.path().join("workspace");
        let artifact_path = directory.path().join("artifacts");
        std::fs::create_dir_all(workspace_path.join("src"))?;
        std::fs::create_dir(&artifact_path)?;
        std::fs::write(
            workspace_path.join("src/lib.rs"),
            "pub fn value() -> i32 { 1 }\n",
        )?;
        let workspace_path = std::fs::canonicalize(workspace_path)?;
        let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
        let artifacts = ArtifactRoot::open(&artifact_path)?.handle();
        Ok(Self {
            _directory: directory,
            workspace_path,
            workspace,
            artifacts,
        })
    }
}

#[tokio::test]
async fn per_call_operation_lease_survives_registry_clear_and_releases_on_drop()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let registry = EditSessionRegistry::new();
    let locks = WorkspaceLockRegistry::new();
    let guard = locks
        .lock_exclusive_root(&fixture.workspace, &fixture.workspace_path)
        .await;
    let operation = registry.lease_under(&guard, &fixture.artifacts)?;
    registry.mark_pending_root(&fixture.workspace, &fixture.workspace_path);
    assert!(registry.clear_workspace_root(&fixture.workspace));
    let error = try_hold_workspace_edit_lease(&fixture.artifacts, &fixture.workspace)
        .err()
        .expect("registry clear must not release an active per-call lease");
    assert!(error.to_string().contains(WORKSPACE_SESSION_BUSY));
    drop(operation);
    try_hold_workspace_edit_lease(&fixture.artifacts, &fixture.workspace)?;
    Ok(())
}

#[tokio::test]
async fn shared_local_guard_cannot_acquire_writer_lease() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let registry = EditSessionRegistry::new();
    let locks = WorkspaceLockRegistry::new();
    let guard = locks
        .lock_shared_root(&fixture.workspace, &fixture.workspace_path)
        .await;
    assert!(registry.lease_under(&guard, &fixture.artifacts).is_err());
    try_hold_workspace_edit_lease(&fixture.artifacts, &fixture.workspace)?;
    Ok(())
}
