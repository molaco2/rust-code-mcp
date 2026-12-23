// rmc-boundary: test-tooling
use super::*;
use std::collections::BTreeMap;
#[cfg(feature = "rust-edit")]
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

#[cfg(feature = "rust-edit")]
fn open_session_with_rebuild(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
    rebuild: impl FnMut(&WorkspaceFs) -> anyhow::Result<()>,
) -> anyhow::Result<EditSession> {
    open_session_with_rebuild_options(workspace, graph_store, options, rebuild)
}

pub(super) fn workspace_handle(path: &Path) -> WorkspaceFs {
    WorkspaceRoot::open(path).expect("workspace root").handle()
}

#[test]
fn pending_flag_is_root_identity_keyed() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();

    assert!(!registry.has_pending_edits(&workspace));
    registry.mark_pending(&workspace.join("."));
    assert!(registry.has_pending_edits(&workspace));
    assert_eq!(registry.pending_workspaces().len(), 1);

    assert!(registry.clear_workspace(&workspace));
    assert!(!registry.has_pending_edits(&workspace));
    assert!(!registry.clear_workspace(&workspace));
}

#[test]
fn clear_all_reports_distinct_workspace_count() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    registry.mark_pending(&a);
    registry.mark_pending(&b);

    assert_eq!(registry.clear_all(), 2);
    assert!(registry.pending_workspaces().is_empty());
    assert_eq!(registry.clear_all(), 0);
}

#[cfg(feature = "rust-edit")]
#[test]
fn open_session_with_rebuild_invokes_rebuild_on_missing_snapshot() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let root = WorkspaceRoot::open(&workspace).unwrap().handle();
    let graph_store = rmc_graph_store::test_graph_store(temp.path(), &workspace).unwrap();

    let calls = AtomicUsize::new(0);
    let result = open_session_with_rebuild(
        &root,
        &graph_store,
        &rmc_graph_build::BuildOptions::legacy_cargo(),
        |_root| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );

    assert!(
        result.is_err(),
        "no snapshot is published, so open still fails after the rebuild attempt"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "rebuild attempted exactly once"
    );
}

#[test]
fn unconfigured_options_refuse_runtime_options_and_session_helpers_with_typed_setup_error() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let graph_store = rmc_graph_store::test_graph_store(temp.path(), &workspace).unwrap();
    let options = rmc_graph_build::BuildOptions::default();

    #[cfg(feature = "rust-edit")]
    {
        let root = WorkspaceRoot::open(&workspace).unwrap().handle();
        let calls = AtomicUsize::new(0);
        let errors = [
            open_session_with_rebuild_options(&root, &graph_store, &options, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            open_session_for_check_options(&root, &graph_store, &options),
            open_session_for_discovery_options(&root, &graph_store, &options),
        ]
        .map(|result| {
            result
                .err()
                .expect("an unconfigured plan source must refuse")
        });
        for error in &errors {
            assert!(
                error
                    .downcast_ref::<rmc_graph_build::BuildSetupRequired>()
                    .is_some(),
                "{error:#}"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no rebuild before the setup result"
        );
    }

    assert!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .is_none(),
        "no store write"
    );
    let refresh = ensure_runtime_options_for_current(&graph_store, &options).unwrap_err();
    assert!(
        refresh
            .downcast_ref::<rmc_graph_build::BuildSetupRequired>()
            .is_some(),
        "{refresh:#}"
    );
}

#[test]
fn read_freshness_is_fresh_without_pending() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    assert_eq!(registry.read_freshness(&workspace), ReadFreshness::Fresh);
}

#[test]
fn read_freshness_is_pending_or_interrupted_when_pending() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    registry.mark_pending(&workspace);
    assert_eq!(
        registry.read_freshness(&workspace),
        ReadFreshness::PendingOrInterrupted
    );
}

#[test]
fn read_freshness_caveat_and_pending_predicates() {
    assert!(ReadFreshness::Fresh.caveat().is_none());
    assert!(!ReadFreshness::Fresh.is_pending());
    assert!(ReadFreshness::PendingOrInterrupted.caveat().is_some());
    assert!(ReadFreshness::PendingOrInterrupted.is_pending());
    assert!(ReadFreshness::Stale.caveat().is_some());
    assert!(!ReadFreshness::Stale.is_pending());
}

// ---- PR-16: out-of-band edit detection ----

pub(super) fn read_set_of(entries: &[(&str, &Path)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|&(rel, abs)| (rel.to_string(), hash_file(abs)))
        .collect()
}

#[test]
fn clear_workspace_drops_the_external_baseline() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let file = workspace.join("src/a.rs");
    std::fs::write(&file, b"x").unwrap();
    registry.record_read_set(&workspace, &read_set_of(&[("src/a.rs", &file)]));

    assert!(
        registry.clear_workspace(&workspace),
        "the external baseline was held"
    );
    std::fs::write(&file, b"y").unwrap();
    let state = registry.external_edit_state(&workspace);
    assert!(
        !state.externally_dirty,
        "a cleared workspace tracks nothing"
    );
    assert_eq!(state.external_edit_epoch, 0);
}

// ---- RW-05: process-shared per-call edit lease ----

fn open_artifacts(path: &Path) -> ArtifactFs {
    std::fs::create_dir_all(path).expect("create artifact root");
    rmc_workspace_fs::ArtifactRoot::open(path)
        .expect("artifact root")
        .handle()
}

#[test]
fn workspace_edit_lease_refuses_second_holder_in_process() {
    let temp = TempDir::new().unwrap();
    let artifacts = open_artifacts(&temp.path().join("artifacts"));
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let root = workspace_handle(&workspace);

    let held = try_hold_workspace_edit_lease(&artifacts, &root).unwrap();
    let err = match try_hold_workspace_edit_lease(&artifacts, &root) {
        Ok(_) => panic!("second lease holder must be refused"),
        Err(error) => error,
    };
    assert!(
        err.to_string().contains(WORKSPACE_SESSION_BUSY),
        "expected stable busy refuse, got: {err:#}"
    );
    drop(held);
    try_hold_workspace_edit_lease(&artifacts, &root).expect("lease free after drop");
}

#[test]
fn cross_process_per_call_edit_lease_enforces_exclusion() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    if std::env::var("RMC_EDIT_LEASE_CHILD").as_deref() == Ok("winner") {
        let artifact_path = PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_ARTIFACT").unwrap());
        let workspace_path = PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_WORKSPACE").unwrap());
        let ready = PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_READY").unwrap());
        let release = PathBuf::from(std::env::var_os("RMC_EDIT_LEASE_RELEASE").unwrap());
        let artifacts = open_artifacts(&artifact_path);
        let root = workspace_handle(&workspace_path);
        let held = try_hold_workspace_edit_lease(&artifacts, &root)
            .expect("child must own the edit lease");
        std::fs::write(&ready, b"locked").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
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

    let temp = TempDir::new().unwrap();
    let artifact_path = temp.path().join("artifacts");
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&artifact_path).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let ready = temp.path().join("lease-entered");
    let release = temp.path().join("lease-release");

    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg("edit_sessions::tests::cross_process_per_call_edit_lease_enforces_exclusion")
        .arg("--nocapture")
        .env("RMC_EDIT_LEASE_CHILD", "winner")
        .env("RMC_EDIT_LEASE_ARTIFACT", &artifact_path)
        .env("RMC_EDIT_LEASE_WORKSPACE", &workspace)
        .env("RMC_EDIT_LEASE_READY", &ready)
        .env("RMC_EDIT_LEASE_RELEASE", &release);
    let mut child = child.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "child did not acquire edit lease"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let artifacts = open_artifacts(&artifact_path);
    let root = workspace_handle(&workspace);
    let message = match try_hold_workspace_edit_lease(&artifacts, &root) {
        Ok(_) => panic!("second process must refuse while edit lease is held"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        message.contains(WORKSPACE_SESSION_BUSY),
        "expected stable refuse message, got: {message}"
    );

    std::fs::write(&release, b"release").unwrap();
    let child_status = child.wait().unwrap();
    assert!(child_status.success(), "winning lease child failed");

    try_hold_workspace_edit_lease(&artifacts, &root)
        .expect("lease must open after cross-process release");
}
