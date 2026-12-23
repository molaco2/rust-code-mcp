// On-point slice 2: background builds of the freshness gate.
use super::*;
use crate::BuildInputPolicy;
use crate::state::{EnsureGraphReady, RuntimeState};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// A workspace with explicit unit inputs (process-free builds) and its artifact root, below this
/// repository's `target/`, never the system temporary folder.
struct Fixture {
    _dir: tempfile::TempDir,
    ws: PathBuf,
    runtime: RuntimeState,
}

impl Fixture {
    fn new() -> Self {
        use sha2::{Digest, Sha256};
        let base =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/runtime-freshness-tests");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("freshness-")
            .tempdir_in(&base)
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("ws");
        let artifacts = root.join("artifacts");
        let units_dir = artifacts.join("unit-inputs");
        let units_path = units_dir.join("units.json");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&units_dir).unwrap();
        let source = "pub fn value() -> u32 { 1 }\n";
        std::fs::write(ws.join("src/lib.rs"), source).unwrap();
        let hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        let inputs = serde_json::json!({
            "schema": 1,
            "producer": {
                "producer": "background-build-fixture-v1",
                "compiler": "supplied-compiler-v1",
                "bridge": "supplied-bridge-v1"
            },
            "host_triple": "x86_64-unknown-linux-gnu",
            "target_triple": "x86_64-unknown-linux-gnu",
            "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
            "units": [{
                "id": "fixture-lib",
                "package_id": "fixture@1",
                "package_name": "fixture",
                "crate_name": "fixture",
                "target_name": "fixture",
                "target_kind": "lib",
                "source_root": "workspace",
                "root": "src/lib.rs",
                "edition": "2021",
                "target_triple": "x86_64-unknown-linux-gnu",
                "domain": "target",
                "cfg": [],
                "cfg_completeness": "complete",
                "features": [],
                "check_cfg": [],
                "semantic_options": {},
                "dependency_aliases": {},
                "sources": {"src/lib.rs": hash},
                "discovery": [],
                "generated": {
                    "completeness": "complete",
                    "environment": {},
                    "sources": [],
                    "host_outputs": {}
                }
            }],
            "declared_digest": null
        });
        std::fs::write(&units_path, serde_json::to_vec(&inputs).unwrap()).unwrap();
        let runtime = RuntimeState::standalone_with_input_policy(
            rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
            BuildInputPolicy::UnitInputs(Some(units_path)),
        )
        .unwrap();
        Self {
            _dir: dir,
            ws,
            runtime,
        }
    }

    fn workspace(&self) -> WorkspaceFs {
        self.runtime.admit_workspace(&self.ws).unwrap()
    }

    fn edit(&self, body: &str) {
        std::fs::write(self.ws.join("src/lib.rs"), body).unwrap();
    }

    fn current(&self) -> Option<OpenedSnapshot> {
        let store = self
            .runtime
            .workspace_graph_store(&self.workspace())
            .unwrap();
        rmc_graph_store::open_current(&store).unwrap()
    }

    /// Whether the current snapshot matches the source on disk.
    fn current_is_fresh(&self) -> bool {
        let snapshot = self.current().expect("a published snapshot");
        rmc_graph_store::compute_fingerprint_for_manifest(snapshot.workspace(), snapshot.manifest())
            .unwrap()
            == snapshot.fingerprint()
    }

    fn current_has_item(&self, leaf: &str) -> bool {
        let snapshot = self.current().expect("a published snapshot");
        let rtxn = snapshot.read_txn().unwrap();
        rtxn.nodes()
            .unwrap()
            .any(|entry| entry.unwrap().1.qualified_name.ends_with(leaf))
    }

    async fn ensure(&self, wait: Duration, allow_stale: bool) -> EnsureGraphReady {
        let limits = NativeLimits {
            max_elapsed: wait,
            ..rmc_graph_build::limits::DEFAULT_NATIVE_LIMITS
        };
        self.runtime
            .ensure_graph_ready_with_custom_limits(
                self.runtime.workspace_locks(),
                &self.workspace(),
                &self.ws,
                allow_stale,
                None,
                limits,
            )
            .await
            .unwrap()
    }

    /// A cold build that publishes, waited for in full.
    async fn publish(&self) {
        match self.ensure(Duration::from_secs(60), false).await {
            EnsureGraphReady::Ready { .. } => {}
            other => panic!("the first build publishes: {other:?}"),
        }
        assert!(self.current_is_fresh());
    }
}

/// A hook that blocks the next background build of `fixture` on its thread until released, and
/// says when the build thread has reached it.
fn block_next_build(fixture: &Fixture) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    on_next_background_build(fixture.workspace().identity(), move || {
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(60));
    });
    (entered_rx, release_tx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_background_build_runs_per_workspace_without_blocking_readers() {
    let fixture = Fixture::new();
    fixture.publish().await;
    let workspace = fixture.workspace();
    fixture.edit("pub fn value() -> u32 { 2 }\npub fn first_edit() {}\n");
    let (entered, release) = block_next_build(&fixture);

    // The first call starts the build and answers from the stale snapshot when its wait ends.
    match fixture.ensure(Duration::ZERO, false).await {
        EnsureGraphReady::Ready {
            guard, auto_built, ..
        } => {
            assert!(!auto_built);
            assert!(!guard.is_exclusive(), "the answer holds a shared guard");
        }
        other => panic!("a stale snapshot is answered at once: {other:?}"),
    }
    entered
        .recv_timeout(Duration::from_secs(30))
        .expect("the build thread runs");
    let build = fixture
        .runtime
        .running_background_build(&workspace)
        .expect("one build runs");
    assert!(matches!(
        fixture.runtime.rebuild_state(&workspace),
        RebuildState::Running {
            waited_out: true,
            ..
        }
    ));

    // The build holds no in-process workspace lock: even an exclusive lock is free.
    let exclusive = tokio::time::timeout(
        Duration::from_secs(5),
        fixture
            .runtime
            .workspace_locks()
            .lock_exclusive_root(&workspace, &fixture.ws),
    )
    .await
    .expect("a running background build blocks no reader or writer lock");
    drop(exclusive);

    // It holds the process-shared writer lease, so no second writer (in any process) starts.
    let busy = fixture
        .runtime
        .edit_sessions()
        .lease_for_workspace(&workspace, fixture.runtime.artifact_root())
        .expect_err("the build holds the writer lease");
    assert!(
        busy.downcast_ref::<rmc_graph_store::WorkspaceSessionBusy>()
            .is_some()
    );

    // Calls while it runs answer stale at once and start no second build.
    for _ in 0..3 {
        match fixture.ensure(Duration::from_secs(30), false).await {
            EnsureGraphReady::Ready {
                auto_built: false, ..
            } => {}
            other => panic!("a waited-out build answers stale at once: {other:?}"),
        }
        let running = fixture
            .runtime
            .running_background_build(&workspace)
            .expect("the build still runs");
        assert!(Arc::ptr_eq(&running, &build), "never a second build");
    }

    release.send(()).unwrap();
    assert!(
        fixture
            .runtime
            .wait_for_background_build(&workspace, Duration::from_secs(60))
            .await
    );
    assert!(fixture.current_is_fresh(), "the build published the edit");
    assert!(fixture.current_has_item("first_edit"));
    assert_eq!(
        fixture.runtime.rebuild_state(&workspace),
        RebuildState::Idle
    );
    assert!(matches!(
        fixture.runtime.background_build_status(&workspace),
        Some(BackgroundBuildStatus {
            last: Some(BackgroundBuildEnd::Published { .. }),
            ..
        })
    ));
    fixture
        .runtime
        .edit_sessions()
        .lease_for_workspace(&workspace, fixture.runtime.artifact_root())
        .expect("the lease is free after the build");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_out_wait_is_remembered_only_while_its_build_runs() {
    let fixture = Fixture::new();
    let workspace = fixture.workspace();
    let (entered, release) = block_next_build(&fixture);

    // No snapshot yet, and the first build does not finish within the wait: a timeout.
    match fixture.ensure(Duration::ZERO, false).await {
        EnsureGraphReady::TimedOut { guard, message, .. } => {
            assert!(!guard.is_exclusive());
            assert!(message.contains("runs in the background"), "{message}");
            assert!(
                message.contains("workspace(action=\"prepare\")"),
                "{message}"
            );
        }
        other => panic!("expected TimedOut, got {other:?}"),
    }
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(
        !fixture.runtime.has_auto_build_failure(&workspace),
        "a timeout is never a remembered failure"
    );

    // The next call does not fail at once with the same refusal: it waits for the same build,
    // which publishes once released.
    let runtime = fixture.runtime.clone();
    let ws = fixture.ws.clone();
    let next = tokio::spawn(async move {
        let limits = NativeLimits {
            max_elapsed: Duration::from_secs(60),
            ..rmc_graph_build::limits::DEFAULT_NATIVE_LIMITS
        };
        let workspace = runtime.admit_workspace(&ws).unwrap();
        runtime
            .ensure_graph_ready_with_custom_limits(
                runtime.workspace_locks(),
                &workspace,
                &ws,
                false,
                None,
                limits,
            )
            .await
            .unwrap()
    });
    release.send(()).unwrap();
    match next.await.unwrap() {
        EnsureGraphReady::Ready { auto_built, .. } => {
            assert!(auto_built, "the waited-for build published")
        }
        other => panic!("the call after the timeout answers: {other:?}"),
    }
    assert!(fixture.current_is_fresh());
    assert!(
        fixture
            .runtime
            .running_background_build(&workspace)
            .is_none()
    );
    assert!(!fixture.runtime.has_auto_build_failure(&workspace));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_cancels_the_build_and_leaves_no_half_publication_or_held_lock() {
    let fixture = Fixture::new();
    fixture.publish().await;
    let workspace = fixture.workspace();
    let before = fixture.current().unwrap().graph_id().to_string();
    fixture.edit("pub fn value() -> u32 { 3 }\n");
    let (entered, release) = block_next_build(&fixture);
    assert!(matches!(
        fixture.ensure(Duration::ZERO, true).await,
        EnsureGraphReady::Ready { .. }
    ));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();

    // Shut down while the build runs: cancel it, then let its thread go on to its budget check.
    let runtime = fixture.runtime.clone();
    let shutdown = tokio::spawn(async move {
        runtime
            .shutdown_background_builds(Duration::from_secs(30))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.send(()).unwrap();
    let report = shutdown.await.unwrap();
    assert_eq!(
        report,
        BackgroundShutdownReport {
            cancelled: 1,
            joined: 1,
            timed_out: false
        }
    );

    // Nothing half-published: no publication marker, CURRENT is the old snapshot and opens.
    let store = fixture.runtime.workspace_graph_store(&workspace).unwrap();
    assert!(!rmc_graph_store::publication_pending(&store).unwrap());
    assert_eq!(fixture.current().unwrap().graph_id(), before);
    assert!(
        !fixture.current_is_fresh(),
        "the cancelled build published nothing"
    );
    // No stuck lock: the lease and the workspace lock are free, and nothing is remembered.
    fixture
        .runtime
        .edit_sessions()
        .lease_for_workspace(&workspace, fixture.runtime.artifact_root())
        .expect("the lease is free after the shutdown");
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture
            .runtime
            .workspace_locks()
            .lock_exclusive_root(&workspace, &fixture.ws),
    )
    .await
    .expect("the workspace lock is free after the shutdown");
    assert!(!fixture.runtime.has_auto_build_failure(&workspace));
    assert!(matches!(
        fixture.runtime.background_build_status(&workspace),
        Some(BackgroundBuildStatus {
            last: Some(BackgroundBuildEnd::Cancelled { .. }),
            ..
        })
    ));

    // The next call builds the edit and publishes it.
    assert!(matches!(
        fixture.ensure(Duration::from_secs(60), false).await,
        EnsureGraphReady::Ready {
            auto_built: true,
            ..
        }
    ));
    assert!(fixture.current_is_fresh());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_during_a_background_build_never_publishes_as_fresh_for_the_new_source() {
    let fixture = Fixture::new();
    fixture.publish().await;
    let workspace = fixture.workspace();
    fixture.edit("pub fn value() -> u32 { 4 }\npub fn first_edit() {}\n");
    // The second edit lands on the build thread, after the gate took the pre-build fingerprint
    // and resolved the inputs, before the Frontend build reads the source.
    let path = fixture.ws.join("src/lib.rs");
    on_next_background_build(workspace.identity(), move || {
        std::fs::write(
            &path,
            "pub fn value() -> u32 { 5 }\npub fn first_edit() {}\npub fn second_edit() {}\n",
        )
        .unwrap();
    });
    let _ = fixture.ensure(Duration::from_secs(60), false).await;
    assert!(
        fixture
            .runtime
            .wait_for_background_build(&workspace, Duration::from_secs(60))
            .await
    );
    // Whatever the first build did, no snapshot claims the new source without holding it.
    if fixture.current_is_fresh() {
        assert!(fixture.current_has_item("second_edit"));
    }
    // The next call rebuilds the newest source, and that snapshot holds the second edit.
    let _ = fixture.ensure(Duration::from_secs(60), false).await;
    assert!(
        fixture
            .runtime
            .wait_for_background_build(&workspace, Duration::from_secs(60))
            .await
    );
    assert!(fixture.current_is_fresh());
    assert!(fixture.current_has_item("second_edit"));
}

#[test]
fn snapshot_drift_names_the_changed_source_files_only() {
    let fixture = Fixture::new();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(fixture.publish());
    let snapshot = fixture.current().unwrap();
    assert_eq!(snapshot_drift(&snapshot).unwrap(), SnapshotDrift::default());
    fixture.edit("pub fn value() -> u32 { 6 }\n");
    assert_eq!(
        snapshot_drift(&snapshot).unwrap(),
        SnapshotDrift {
            changed_files: vec!["src/lib.rs".to_string()],
            changed_file_count: 1,
        }
    );
}

#[test]
fn a_cancel_before_the_budget_exists_is_applied_when_it_is_armed() {
    let cancel = BuildCancel::default();
    cancel.cancel();
    let applied = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&applied);
    cancel.arm(move || seen.store(true, Ordering::SeqCst));
    assert!(applied.load(Ordering::SeqCst));
    assert!(cancel.is_cancelled());
}

/// Fixture with a valid `Cargo.toml`, `UnitInputSet` (`declared_digest`), and `.plan.json` sidecar
/// so process-free automatic source refresh (Entry points A and B) is active end-to-end.
struct SidecarFixture {
    _dir: tempfile::TempDir,
    ws: PathBuf,
    units_path: PathBuf,
    sidecar_path: PathBuf,
    runtime: RuntimeState,
}

impl SidecarFixture {
    fn new(prefix: &str) -> Self {
        use rmc_graph_build::UnitInputSet;
        use rmc_graph_build::unit_walk::{HostConfigScope, collect_plan_sidecar, sidecar_path_for};
        use std::collections::BTreeMap;

        let base =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/runtime-freshness-tests");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(&base)
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("ws");
        let artifacts = root.join("artifacts");
        let units_dir = artifacts.join("unit-inputs");
        let units_path = units_dir.join("units.json");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&units_dir).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let source = "pub fn value() -> u32 { 1 }\n";
        std::fs::write(ws.join("src/lib.rs"), source).unwrap();
        let hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        let raw = serde_json::json!({
            "schema": 1,
            "producer": {
                "producer": "phase4-freshness-fixture-v1",
                "compiler": "supplied-compiler-v1",
                "bridge": "supplied-bridge-v1"
            },
            "host_triple": "x86_64-unknown-linux-gnu",
            "target_triple": "x86_64-unknown-linux-gnu",
            "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
            "units": [{
                "id": "fixture-lib",
                "package_id": "fixture@0.1.0",
                "package_name": "fixture",
                "crate_name": "fixture",
                "target_name": "fixture",
                "target_kind": "lib",
                "source_root": "workspace",
                "root": "src/lib.rs",
                "edition": "2021",
                "target_triple": "x86_64-unknown-linux-gnu",
                "domain": "target",
                "cfg": [],
                "cfg_completeness": "complete",
                "features": [],
                "check_cfg": [],
                "semantic_options": {},
                "dependency_aliases": {},
                "sources": {"src/lib.rs": hash},
                "discovery": [],
                "generated": {
                    "completeness": "complete",
                    "environment": {},
                    "sources": [],
                    "host_outputs": {}
                }
            }],
            "declared_digest": null
        });
        let mut set: UnitInputSet = serde_json::from_value(raw).unwrap();
        set.declared_digest = Some(set.digest().unwrap());
        std::fs::write(&units_path, serde_json::to_vec(&set).unwrap()).unwrap();

        let runtime = RuntimeState::standalone_with_input_policy(
            rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
            BuildInputPolicy::UnitInputs(Some(units_path.clone())),
        )
        .unwrap();
        let workspace = runtime.admit_workspace(&ws).unwrap();
        let sidecar = collect_plan_sidecar(
            &workspace,
            &set,
            BTreeMap::from([("fixture-lib".to_string(), true)]),
            BTreeMap::from([("fixture-lib".to_string(), Default::default())]),
            &HostConfigScope::default(),
        )
        .unwrap();
        let sidecar_path = sidecar_path_for(&units_path);
        std::fs::write(&sidecar_path, sidecar.to_json_bytes().unwrap()).unwrap();

        Self {
            _dir: dir,
            ws,
            units_path,
            sidecar_path,
            runtime,
        }
    }

    fn workspace(&self) -> WorkspaceFs {
        self.runtime.admit_workspace(&self.ws).unwrap()
    }

    fn current(&self) -> Option<OpenedSnapshot> {
        let store = self
            .runtime
            .workspace_graph_store(&self.workspace())
            .unwrap();
        rmc_graph_store::open_current(&store).unwrap()
    }

    fn current_is_fresh(&self) -> bool {
        let snapshot = self.current().expect("a published snapshot");
        rmc_graph_store::compute_fingerprint_for_manifest(snapshot.workspace(), snapshot.manifest())
            .unwrap()
            == snapshot.fingerprint()
    }

    fn current_has_item(&self, leaf: &str) -> bool {
        let snapshot = self.current().expect("a published snapshot");
        let rtxn = snapshot.read_txn().unwrap();
        rtxn.nodes()
            .unwrap()
            .any(|entry| entry.unwrap().1.qualified_name.ends_with(leaf))
    }

    async fn ensure(&self, wait: Duration, allow_stale: bool) -> EnsureGraphReady {
        let limits = NativeLimits {
            max_elapsed: wait,
            ..rmc_graph_build::limits::DEFAULT_NATIVE_LIMITS
        };
        self.runtime
            .ensure_graph_ready_with_custom_limits(
                self.runtime.workspace_locks(),
                &self.workspace(),
                &self.ws,
                allow_stale,
                None,
                limits,
            )
            .await
            .unwrap()
    }

    async fn publish(&self) {
        match self.ensure(Duration::from_secs(60), false).await {
            EnsureGraphReady::Ready { .. } => {}
            other => panic!("expected Ready, got {other:?}"),
        }
        assert!(self.current_is_fresh());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_refresh_end_to_end_handles_add_chained_rename_remove_plan_refusal_with_zero_processes()
 {
    use rmc_graph_build::UnitInputSet;
    use rmc_graph_build::native::PlanningProcessObserver;
    use rmc_graph_build::unit_walk::PlanSidecar;
    use rmc_graph_store::fingerprint::deny_processes_for_test;
    use rmc_runtime_context::backup_path_for;

    let fixture = SidecarFixture::new("auto-refresh-e2e-");
    fixture.publish().await;
    let workspace = fixture.workspace();
    let prev_path = backup_path_for(&fixture.units_path);

    let planning_guard = PlanningProcessObserver::install(true);
    let store_guard = deny_processes_for_test();

    // 1. Entry point B: add a brand-new `mod x;` + `src/x.rs` (neither in old sources nor probes).
    let before_edit1 = std::fs::read(&fixture.units_path).unwrap();
    std::fs::write(
        fixture.ws.join("src/lib.rs"),
        "pub mod x;\npub fn value() -> u32 { x::alpha_x() }\n",
    )
    .unwrap();
    std::fs::write(
        fixture.ws.join("src/x.rs"),
        "pub fn alpha_x() -> u32 { 10 }\n",
    )
    .unwrap();

    match fixture.ensure(Duration::from_secs(60), false).await {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!("add-module must auto-refresh and publish fresh: {other:?}"),
    }
    assert!(fixture.current_is_fresh(), "snapshot is fresh after edit 1");
    assert!(
        fixture.current_has_item("x::alpha_x"),
        "x::alpha_x queryable"
    );
    assert_eq!(std::fs::read(&prev_path).unwrap(), before_edit1);
    let after_edit1 = std::fs::read(&fixture.units_path).unwrap();
    let set1 = UnitInputSet::from_json(&after_edit1).unwrap();
    let side1 =
        PlanSidecar::from_json_bytes(&std::fs::read(&fixture.sidecar_path).unwrap()).unwrap();
    assert_eq!(set1.declared_digest, Some(side1.unit_inputs_digest));
    assert!(set1.units[0].sources.contains_key("src/x.rs"));

    // 2. Chained second Entry point B: add `mod y;` + `src/y.rs` immediately without capture.
    std::fs::write(
        fixture.ws.join("src/lib.rs"),
        "pub mod x;\npub mod y;\npub fn value() -> u32 { x::alpha_x() + y::beta_y() }\n",
    )
    .unwrap();
    std::fs::write(
        fixture.ws.join("src/y.rs"),
        "pub fn beta_y() -> u32 { 20 }\n",
    )
    .unwrap();

    match fixture.ensure(Duration::from_secs(60), false).await {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!("chained add-module must auto-refresh and publish fresh: {other:?}"),
    }
    assert!(fixture.current_is_fresh(), "snapshot is fresh after edit 2");
    assert!(fixture.current_has_item("x::alpha_x"));
    assert!(fixture.current_has_item("y::beta_y"));
    assert_eq!(std::fs::read(&prev_path).unwrap(), after_edit1);
    let after_edit2 = std::fs::read(&fixture.units_path).unwrap();
    let set2 = UnitInputSet::from_json(&after_edit2).unwrap();
    let side2 =
        PlanSidecar::from_json_bytes(&std::fs::read(&fixture.sidecar_path).unwrap()).unwrap();
    assert_eq!(set2.declared_digest, Some(side2.unit_inputs_digest));

    // 3. Entry point A: rename `src/y.rs` -> `src/z.rs`.
    std::fs::remove_file(fixture.ws.join("src/y.rs")).unwrap();
    std::fs::write(
        fixture.ws.join("src/lib.rs"),
        "pub mod x;\npub mod z;\npub fn value() -> u32 { x::alpha_x() + z::gamma_z() }\n",
    )
    .unwrap();
    std::fs::write(
        fixture.ws.join("src/z.rs"),
        "pub fn gamma_z() -> u32 { 30 }\n",
    )
    .unwrap();

    match fixture.ensure(Duration::from_secs(60), false).await {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!("rename-module must auto-refresh and publish fresh: {other:?}"),
    }
    assert!(fixture.current_is_fresh());
    assert!(fixture.current_has_item("z::gamma_z"));
    assert!(!fixture.current_has_item("y::beta_y"));

    // 4. Entry point A: remove `src/z.rs`.
    std::fs::remove_file(fixture.ws.join("src/z.rs")).unwrap();
    std::fs::write(
        fixture.ws.join("src/lib.rs"),
        "pub mod x;\npub fn value() -> u32 { x::alpha_x() }\n",
    )
    .unwrap();
    match fixture.ensure(Duration::from_secs(60), false).await {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!("remove-module must auto-refresh and publish fresh: {other:?}"),
    }
    assert!(fixture.current_is_fresh());
    assert!(fixture.current_has_item("x::alpha_x"));
    assert!(!fixture.current_has_item("z::gamma_z"));

    // 5. Plan input edit (`Cargo.toml`): returns SetupRequired naming Cargo.toml without overwriting.
    let before_plan_edit_units = std::fs::read(&fixture.units_path).unwrap();
    let before_plan_edit_sidecar = std::fs::read(&fixture.sidecar_path).unwrap();
    std::fs::write(
        fixture.ws.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    match fixture.ensure(Duration::from_secs(60), false).await {
        EnsureGraphReady::SetupRequired { setup, .. } => {
            assert_eq!(setup.reason.code(), "sources_changed");
            assert!(
                setup
                    .reason
                    .plan_trigger()
                    .is_some_and(|trigger| trigger.starts_with("static plan refused:")),
                "{setup}"
            );
        }
        other => panic!("Cargo.toml edit must return SetupRequired, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(&fixture.units_path).unwrap(),
        before_plan_edit_units
    );
    assert_eq!(
        std::fs::read(&fixture.sidecar_path).unwrap(),
        before_plan_edit_sidecar
    );
    assert!(
        !fixture.runtime.background_build_running(&workspace),
        "no background build left running"
    );

    assert_eq!(planning_guard.attempts(), 0, "0 planning processes");
    assert_eq!(store_guard.attempts(), 0, "0 store processes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_refresh_holds_writer_lease_so_parallel_waiter_never_sees_partial_files() {
    use rmc_graph_build::UnitInputSet;
    use rmc_graph_build::unit_walk::PlanSidecar;

    let fixture = SidecarFixture::new("auto-refresh-lease-");
    fixture.publish().await;
    let workspace = fixture.workspace();

    // Add a new module (Entry point B runs on the background build thread under the writer lease).
    std::fs::write(
        fixture.ws.join("src/lib.rs"),
        "pub mod extra;\npub fn value() -> u32 { extra::added() }\n",
    )
    .unwrap();
    std::fs::write(
        fixture.ws.join("src/extra.rs"),
        "pub fn added() -> u32 { 42 }\n",
    )
    .unwrap();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    on_next_background_build(workspace.identity(), move || {
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(60));
    });

    // First call starts background build and returns stale immediately (`wait = 0`).
    match fixture.ensure(Duration::ZERO, false).await {
        EnsureGraphReady::Ready {
            auto_built: false, ..
        } => {}
        other => panic!("expected immediate stale answer while build runs: {other:?}"),
    }
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("background build thread entered");

    // While the background build holds the OS writer lease, a competing writer sees Busy.
    let busy = fixture
        .runtime
        .edit_sessions()
        .lease_for_workspace(&workspace, fixture.runtime.artifact_root())
        .expect_err("background build holds writer lease across refresh and build");
    assert!(
        busy.downcast_ref::<rmc_graph_store::WorkspaceSessionBusy>()
            .is_some()
    );

    // A concurrent reader checking `<hash>.json` + `<hash>.plan.json` always parses valid JSON
    // with matching digests (never a partial file).
    let units_before =
        UnitInputSet::from_json(&std::fs::read(&fixture.units_path).unwrap()).unwrap();
    let sidecar_before =
        PlanSidecar::from_json_bytes(&std::fs::read(&fixture.sidecar_path).unwrap()).unwrap();
    assert_eq!(
        units_before.declared_digest,
        Some(sidecar_before.unit_inputs_digest)
    );

    // Spawn a parallel waiter (mirrors `prepare` waiting for the background build).
    let wait_runtime = fixture.runtime.clone();
    let wait_ws = workspace.clone();
    let waiter = tokio::spawn(async move {
        wait_runtime
            .wait_for_background_build(&wait_ws, Duration::from_secs(60))
            .await
    });

    release_tx.send(()).unwrap();
    assert!(waiter.await.unwrap(), "parallel waiter observes completion");

    assert!(fixture.current_is_fresh(), "refreshed snapshot published");
    assert!(fixture.current_has_item("extra::added"));
    let units_after =
        UnitInputSet::from_json(&std::fs::read(&fixture.units_path).unwrap()).unwrap();
    let sidecar_after =
        PlanSidecar::from_json_bytes(&std::fs::read(&fixture.sidecar_path).unwrap()).unwrap();
    assert_eq!(
        units_after.declared_digest,
        Some(sidecar_after.unit_inputs_digest)
    );
    assert!(units_after.units[0].sources.contains_key("src/extra.rs"));

    // Writer lease is cleanly released after completion.
    fixture
        .runtime
        .edit_sessions()
        .lease_for_workspace(&workspace, fixture.runtime.artifact_root())
        .expect("writer lease released after refresh and publish");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recapture_after_edition_change_invalidates_readiness_and_auto_rebuilds_without_prepare() {
    use crate::ReadFreshness;
    use rmc_graph_build::UnitInputSet;
    use rmc_graph_build::unit_walk::{
        HostConfigScope, collect_plan_sidecar, publish_unit_input_pair,
    };
    use rmc_runtime_search::readiness::{
        ReadinessEvidence, SessionSource, SnapshotState, assess, requested_missing_policy,
    };
    use std::collections::BTreeMap;

    let fixture = SidecarFixture::new("recapture-auto-rebuild-");
    fixture.publish().await;
    let workspace = fixture.workspace();
    let backend = rmc_runtime_context::automatic_embedding_backend();

    // Baseline: fresh across `workspace_freshness` and `readiness::assess`.
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&fixture.ws)
            .read_freshness,
        ReadFreshness::Fresh
    );
    {
        let guard = fixture
            .runtime
            .workspace_locks()
            .lock_shared_root(&workspace, &fixture.ws)
            .await;
        let ev = ReadinessEvidence::observe(&fixture.runtime, &guard, SessionSource::Observe, None)
            .unwrap();
        assert!(assess(&ev, &backend).is_fresh());
    }
    let before_snap = fixture.current().unwrap();
    let before_edition = before_snap
        .manifest()
        .explicit_inputs
        .as_ref()
        .unwrap()
        .unit_inputs["units"][0]["edition"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(before_edition, "2021");

    // 1. Edit Cargo.toml edition 2021 -> 2024 with ZERO `.rs` edits.
    std::fs::write(
        fixture.ws.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();

    // Unified freshness: `workspace_freshness`, `readiness::assess` (+ knn_policy), and
    // `ensure_graph_ready` ALL agree stale / blocked naming Cargo.toml.
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&fixture.ws)
            .read_freshness,
        ReadFreshness::Stale,
        "workspace_freshness must report stale on Cargo.toml change"
    );
    {
        let guard = fixture
            .runtime
            .workspace_locks()
            .lock_shared_root(&workspace, &fixture.ws)
            .await;
        let ev = ReadinessEvidence::observe(&fixture.runtime, &guard, SessionSource::Observe, None)
            .unwrap();
        let readiness = assess(&ev, &backend);
        assert!(
            matches!(readiness.snapshot_state, SnapshotState::Stale { .. }),
            "readiness::assess must agree snapshot is stale on Cargo.toml change"
        );
        assert!(
            readiness
                .knn_policy(requested_missing_policy(None))
                .is_none(),
            "semantic retrieval must be disabled when plan is stale"
        );
    }
    match fixture.ensure(Duration::from_secs(60), false).await {
        EnsureGraphReady::SetupRequired { setup, .. } => {
            assert!(
                setup
                    .reason
                    .plan_trigger()
                    .is_some_and(|trigger| trigger.starts_with("static plan refused:")),
                "{setup}"
            );
        }
        other => panic!("expected SetupRequired naming Cargo.toml, got {other:?}"),
    }

    // Also verify that even if an auto-build failure had been remembered for the pre-recapture
    // capture state, running `rmc-input-capture` invalidates it immediately.
    let pre_fp = rmc_graph_store::compute_fingerprint(&workspace).ok();
    fixture.runtime.record_auto_build_failure(
        &workspace,
        pre_fp,
        AutoBuildFailureKind::BuildFailed {
            message: "synthetic pre-recapture failure".to_string(),
        },
    );

    // 2. Simulate `rmc-input-capture` publishing the new 2024 capture + v2 sidecar (NO `prepare`!).
    let mut updated_set =
        UnitInputSet::from_json(&std::fs::read(&fixture.units_path).unwrap()).unwrap();
    updated_set.declared_digest = None;
    updated_set.units[0].edition = "2024".to_string();
    updated_set.declared_digest = Some(updated_set.digest().unwrap());
    let updated_sidecar = collect_plan_sidecar(
        &workspace,
        &updated_set,
        BTreeMap::from([("fixture-lib".to_string(), true)]),
        BTreeMap::from([("fixture-lib".to_string(), Default::default())]),
        &HostConfigScope::default(),
    )
    .unwrap();
    publish_unit_input_pair(
        &fixture.units_path,
        &serde_json::to_vec(&updated_set).unwrap(),
        &updated_sidecar.to_json_bytes().unwrap(),
        false,
    )
    .unwrap();

    // Before the rebuild runs, readiness & workspace_freshness STILL report Stale (never Fresh
    // while serving the old 2021 snapshot!).
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&fixture.ws)
            .read_freshness,
        ReadFreshness::Stale,
        "recaptured file must mark old 2021 snapshot stale before rebuild"
    );
    {
        let guard = fixture
            .runtime
            .workspace_locks()
            .lock_shared_root(&workspace, &fixture.ws)
            .await;
        let ev = ReadinessEvidence::observe(&fixture.runtime, &guard, SessionSource::Observe, None)
            .unwrap();
        let readiness = assess(&ev, &backend);
        assert!(
            matches!(readiness.snapshot_state, SnapshotState::Stale { .. }),
            "readiness must report Stale while CURRENT is still 2021"
        );
    }

    // 3. Ordinary read gate (`ensure_graph_ready`, NO `prepare`!) detects Recaptured, starts an
    // automatic background rebuild, and publishes the new 2024 snapshot!
    match fixture.ensure(Duration::from_secs(60), false).await {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!("ordinary read after recapture must auto-rebuild 2024 graph: {other:?}"),
    }

    let after_snap = fixture.current().unwrap();
    assert_ne!(after_snap.graph_id(), before_snap.graph_id());
    let after_edition = after_snap
        .manifest()
        .explicit_inputs
        .as_ref()
        .unwrap()
        .unit_inputs["units"][0]["edition"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(after_edition, "2024");
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&fixture.ws)
            .read_freshness,
        ReadFreshness::Fresh
    );
    {
        let guard = fixture
            .runtime
            .workspace_locks()
            .lock_shared_root(&workspace, &fixture.ws)
            .await;
        let ev = ReadinessEvidence::observe(&fixture.runtime, &guard, SessionSource::Observe, None)
            .unwrap();
        assert!(assess(&ev, &backend).is_fresh());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_background_build_evicts_immediately_and_clear_all_breaks_cancellation_inversion() {
    use crate::state::{RuntimeClearRequest, RuntimeClearScope};
    use rmc_graph_build::limits::DEFAULT_NATIVE_LIMITS;

    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-data");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("lane-evict-")
        .tempdir_in(&base)
        .unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws_a_dir = root.join("ws-a");
    let ws_b_dir = root.join("ws-b");
    let artifacts = root.join("artifacts");
    std::fs::create_dir_all(ws_a_dir.join("src")).unwrap();
    std::fs::create_dir_all(ws_b_dir.join("src")).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();

    let runtime = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let ws_a = runtime.admit_workspace(&ws_a_dir).unwrap();
    let ws_b = runtime.admit_workspace(&ws_b_dir).unwrap();

    // 1. Occupy the reusable build lane with ws_a's background build.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    on_next_background_build(ws_a.identity(), move || {
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(30));
    });
    let lease_a = runtime
        .edit_sessions()
        .lease_for_workspace(&ws_a, runtime.artifact_root())
        .unwrap();
    let build_a = runtime
        .spawn_background_build(
            &ws_a,
            lease_a,
            BuildOptions::default(),
            DEFAULT_NATIVE_LIMITS,
            None,
        )
        .unwrap();
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("ws_a build entered worker thread");

    // 2. Queue ws_b behind ws_a; cancelling ws_b evicts it IMMEDIATELY and frees its lease.
    let lease_b1 = runtime
        .edit_sessions()
        .lease_for_workspace(&ws_b, runtime.artifact_root())
        .unwrap();
    runtime
        .spawn_background_build(
            &ws_b,
            lease_b1,
            BuildOptions::default(),
            DEFAULT_NATIVE_LIMITS,
            None,
        )
        .unwrap();
    assert!(
        runtime
            .edit_sessions()
            .lease_for_workspace(&ws_b, runtime.artifact_root())
            .is_err(),
        "queued ws_b build holds writer lease"
    );
    assert!(
        runtime
            .cancel_background_build(&ws_b, Duration::from_secs(5))
            .await,
        "queued ws_b build must cancel immediately without waiting for ws_a"
    );
    runtime
        .edit_sessions()
        .lease_for_workspace(&ws_b, runtime.artifact_root())
        .expect("evicted ws_b build must release writer lease before signaling completion");
    assert!(matches!(
        runtime.background_build_status(&ws_b),
        Some(BackgroundBuildStatus {
            last: Some(BackgroundBuildEnd::Cancelled { .. }),
            ..
        })
    ));

    // 3. Re-queue ws_b AND simulate a `prepare` holding ws_b's exclusive lock waiting on the lane;
    //    `clear(All)` must cancel ws_a & evict ws_b BEFORE `lock_all()` so nothing inverts.
    let lease_b2 = runtime
        .edit_sessions()
        .lease_for_workspace(&ws_b, runtime.artifact_root())
        .unwrap();
    runtime
        .spawn_background_build(
            &ws_b,
            lease_b2,
            BuildOptions::default(),
            DEFAULT_NATIVE_LIMITS,
            None,
        )
        .unwrap();
    let exclusive_b = runtime
        .workspace_locks()
        .lock_exclusive_root(&ws_b, &ws_b_dir)
        .await;
    let lane_waiter_runtime = runtime.clone();
    let lane_waiter = tokio::spawn(async move {
        let _guard = exclusive_b;
        lane_waiter_runtime.run_on_build_lane(|| 1usize).await
    });

    let clear_runtime = runtime.clone();
    let clear_task = tokio::spawn(async move {
        clear_runtime
            .clear(RuntimeClearRequest {
                scope: RuntimeClearScope::All,
                workspace: None,
            })
            .await
    });

    // Wait until `clear(All)` has BOTH cancelled ws_a AND evicted queued ws_b
    // BEFORE releasing ws_a (HashMap iteration visits ws_a and ws_b in arbitrary order).
    let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !build_a.cancel.is_cancelled() || runtime.running_background_build(&ws_b).is_some() {
        assert!(
            tokio::time::Instant::now() < cancel_deadline,
            "clear(All) must cancel ws_a and evict queued ws_b before waiting on workspace locks"
        );
        tokio::task::yield_now().await;
    }

    release_tx.send(()).unwrap();
    assert_eq!(lane_waiter.await.unwrap().unwrap(), 1);
    let report = tokio::time::timeout(Duration::from_secs(10), clear_task)
        .await
        .expect("clear(All) completes without inversion")
        .unwrap()
        .unwrap();
    assert_eq!(report.scope, RuntimeClearScope::All);
    runtime.shutdown_build_lane().await;
}
