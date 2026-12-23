//! Slice 4 §7.3 Mandatory 5-Point Release Gate under `deny_processes_globally_for_test()`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rmc_graph_build::UnitInputSet;
use rmc_graph_build::limits::DEFAULT_NATIVE_LIMITS;
use rmc_graph_build::native::deny_processes_globally_for_test as deny_build_processes;
use rmc_graph_build::static_plan::oracle::populate_partial_registry_cache_for_direct_deps;
use rmc_graph_build::static_plan::{StaticPlanOptions, plan_and_walk_static_with_env};
use rmc_graph_build::unit_walk::{
    HostConfigScope, PlanSidecar, collect_plan_sidecar, publish_unit_input_pair, sidecar_path_for,
};
use rmc_graph_store::fingerprint::deny_processes_globally_for_test as deny_store_processes;
use rmc_graph_store::open_current;
use rmc_runtime::readiness::{
    ReadinessEvidence, SessionSource, SnapshotState, assess, requested_missing_policy,
};
use rmc_runtime::{
    BuildInputPolicy, EnsureGraphReady, RefreshLease, RuntimeState, STATIC_PLAN_DISABLE_ENV,
    SetupReason, SnapshotInputState, automatic_embedding_backend, backup_path_for,
    cold_settings_failure_tag,
};
use rmc_runtime_context::static_plan_test_hooks::{StaticPlanTestConfig, install, update};
use rmc_workspace_fs::{ArtifactRoot, WorkspaceFs, WorkspaceRoot};

static GATE_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    key: &'static str,
    prev: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, val: Option<&str>) -> Self {
        let prev = std::env::var_os(key);
        // SAFETY: all gate tests are serialized by `GATE_LOCK`.
        unsafe {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: serialized by `GATE_LOCK`.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn gate_tempdir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/test-data/slice4-release-gate");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(tag)
        .tempdir_in(std::fs::canonicalize(&base).unwrap())
        .unwrap()
}

fn gate_dirs(tag: &str) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
    let dir = gate_tempdir(tag);
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (ws, art, cargo_home) = (
        root.join("ws"),
        root.join("artifacts"),
        root.join("cargo-home"),
    );
    std::fs::create_dir_all(&art).unwrap();
    std::fs::create_dir_all(&cargo_home).unwrap();
    (dir, root, ws, art, cargo_home)
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for &(rel, body) in files {
        let full = root.join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, body).unwrap();
    }
}

fn write_synthetic_workspace(ws: &Path) {
    write_files(
        ws,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"gate_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nfake_serde = \"1.0.0\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"fake_serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"gate_demo\"\nversion = \"0.1.0\"\ndependencies = [\n \"fake_serde\",\n]\n",
            ),
            (
                "src/lib.rs",
                "pub struct Item { pub id: u32 }\npub fn alpha() -> u32 { 1 }\n",
            ),
        ],
    );
}

fn unpack_fake_serde(cargo_home: &Path) {
    write_files(
        &cargo_home.join("registry/src/index.crates.io-test/fake_serde-1.0.0"),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"fake_serde\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
            ),
            (
                "src/lib.rs",
                "#[proc_macro_derive(FakeSerialize, attributes(fake))]\npub fn derive_fake() {}\n",
            ),
        ],
    );
}

fn isolated_options(cargo_home: &Path, ws: &Path) -> StaticPlanOptions {
    StaticPlanOptions {
        host_scope: HostConfigScope {
            cargo_home: Some(Some(cargo_home.to_path_buf())),
            ancestor_stop: Some(ws.parent().unwrap().to_path_buf()),
        },
        ..Default::default()
    }
}

async fn ensure_ready(
    runtime: &RuntimeState,
    ws: &WorkspaceFs,
    ws_path: &Path,
) -> EnsureGraphReady {
    let limits = rmc_graph_build::limits::NativeLimits {
        max_elapsed: Duration::from_secs(60),
        ..DEFAULT_NATIVE_LIMITS
    };
    runtime
        .ensure_graph_ready_with_custom_limits(
            runtime.workspace_locks(),
            ws,
            ws_path,
            false,
            None,
            limits,
        )
        .await
        .unwrap()
}

async fn assert_auto_built(runtime: &RuntimeState, ws: &WorkspaceFs, ws_path: &Path) {
    assert!(matches!(
        ensure_ready(runtime, ws, ws_path).await,
        EnsureGraphReady::Ready {
            auto_built: true,
            ..
        }
    ));
}

fn assert_plan_drift(runtime: &RuntimeState, ws: &WorkspaceFs, art_path: &Path) {
    let store = runtime.workspace_graph_store(ws).unwrap();
    let snap = open_current(&store).unwrap().unwrap();
    assert!(matches!(
        runtime
            .build_input_policy()
            .evaluate_snapshot_input_state(ws, art_path, snap.manifest()),
        SnapshotInputState::PlanDrift { .. }
    ));
}

fn snapshot_has_item(runtime: &RuntimeState, ws: &WorkspaceFs, suffix: &str) -> bool {
    let store = runtime.workspace_graph_store(ws).unwrap();
    let snap = open_current(&store).unwrap().expect("published snapshot");
    let rtxn = snap.read_txn().unwrap();
    rtxn.nodes()
        .unwrap()
        .any(|e| e.unwrap().1.qualified_name.ends_with(suffix))
}

async fn with_readiness<R>(
    runtime: &RuntimeState,
    ws: &WorkspaceFs,
    ws_path: &Path,
    f: impl FnOnce(ReadinessEvidence<'_>) -> R,
) -> R {
    let guard = runtime
        .workspace_locks()
        .lock_shared_root(ws, ws_path)
        .await;
    f(ReadinessEvidence::observe(runtime, &guard, SessionSource::Observe, None).unwrap())
}

fn setup_gate_runtime(
    art_path: &Path,
    ws_path: &Path,
    cargo_home: &Path,
) -> (
    RuntimeState,
    WorkspaceFs,
    PathBuf,
    Arc<AtomicUsize>,
    rmc_runtime_context::static_plan_test_hooks::StaticPlanTestGuard,
) {
    let runtime = RuntimeState::standalone_with_input_policy(
        ArtifactRoot::open(art_path).unwrap(),
        BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let ws = runtime.admit_workspace(ws_path).unwrap();
    let expected = runtime
        .build_input_policy()
        .expected_path(&ws, art_path)
        .unwrap();
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let hook = install(
        &ws,
        StaticPlanTestConfig {
            options: isolated_options(cargo_home, ws_path),
            env: Some(BTreeMap::new()),
            plan_calls: Some(Arc::clone(&plan_calls)),
            before_publish: None,
        },
    );
    (runtime, ws, expected, plan_calls, hook)
}

fn open_art(root: &Path, name: &str) -> (PathBuf, rmc_workspace_fs::ArtifactFs) {
    let path = root.join(name);
    std::fs::create_dir_all(&path).unwrap();
    let fs = ArtifactRoot::open(&path).unwrap().handle();
    (path, fs)
}

fn write_demo_manifest(ws: &Path, comment: &str) {
    std::fs::write(
        ws.join("Cargo.toml"),
        format!("[package]\nname = \"gate_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n# {comment}\n\n[dependencies]\nfake_serde = \"1.0.0\"\n"),
    )
    .unwrap();
}

fn collect_sidecar_bytes(ws: &WorkspaceFs, set: &UnitInputSet, scope: &HostConfigScope) -> Vec<u8> {
    collect_plan_sidecar(ws, set, BTreeMap::new(), BTreeMap::new(), scope)
        .unwrap()
        .to_json_bytes()
        .unwrap()
}

fn lock_and_deny_processes() -> (std::sync::MutexGuard<'static, ()>, impl Drop, impl Drop) {
    (
        GATE_LOCK.lock().unwrap_or_else(PoisonError::into_inner),
        deny_build_processes(),
        deny_store_processes(),
    )
}

#[tokio::test]
async fn gate_1_to_4_cold_start_reduced_coverage_option_a_target_and_env_drift() {
    let _guards = lock_and_deny_processes();

    let (_dir, _root, ws_path, art_path, cargo_home) = gate_dirs("gates14-");
    write_synthetic_workspace(&ws_path);

    let (runtime, ws, expected, plan_calls, _hook) =
        setup_gate_runtime(&art_path, &ws_path, &cargo_home);
    let backend = automatic_embedding_backend();

    // Gate 1 (cold read-only): `ReadinessEvidence::observe` must NOT create `unit-inputs/`.
    with_readiness(&runtime, &ws, &ws_path, |ev| {
        let r = assess(&ev, &backend);
        assert!(matches!(r.snapshot_state, SnapshotState::Missing));
        assert!(r.diagnostics.iter().any(|d| d.contains("auto-prepare")));
    })
    .await;
    assert!(!art_path.join("unit-inputs").exists());

    // Gate 1a (cold empty `$CARGO_HOME`): auto-plans with 0 subprocesses & surfaces reduced coverage.
    assert_auto_built(&runtime, &ws, &ws_path).await;
    assert_eq!(plan_calls.load(Ordering::SeqCst), 1);
    assert!(expected.is_file() && sidecar_path_for(&expected).is_file());
    with_readiness(&runtime, &ws, &ws_path, |ev| {
        let cov = ev
            .reduced_coverage()
            .expect("empty CARGO_HOME records reduced coverage");
        assert!(cov.uncached_registry_derives.contains("fake_serde"));
        assert!(
            assess(&ev, &backend)
                .diagnostics
                .iter()
                .any(|d| d.contains("reduced static-plan coverage"))
        );
    })
    .await;

    // Gate 1a upgrade: populate `$CARGO_HOME` with 0 workspace edits -> `PlanDrift` -> auto-upgrade!
    unpack_fake_serde(&cargo_home);
    assert_plan_drift(&runtime, &ws, &art_path);
    assert_auto_built(&runtime, &ws, &ws_path).await;
    assert_eq!(plan_calls.load(Ordering::SeqCst), 2);
    with_readiness(&runtime, &ws, &ws_path, |ev| {
        assert!(
            ev.reduced_coverage().is_none(),
            "cached derive crate clears reduced coverage"
        );
    })
    .await;

    // Gate 2 (warm `mod foo;` edit): handled strictly by Option A -> 0 additional static-plan calls!
    write_files(
        &ws_path,
        &[
            ("src/foo.rs", "pub fn added_fn() -> u32 { 7 }\n"),
            (
                "src/lib.rs",
                "pub mod foo;\npub struct Item { pub id: u32 }\npub fn alpha() -> u32 { 1 }\n",
            ),
        ],
    );
    assert_auto_built(&runtime, &ws, &ws_path).await;
    assert_eq!(
        plan_calls.load(Ordering::SeqCst),
        2,
        "Option A must not invoke plan_and_walk_static"
    );
    assert!(snapshot_has_item(&runtime, &ws, "foo::added_fn"));

    // Gate 3 (warm `tests/extra.rs` target addition): read-only PlanDrift, then static replan + .prev.
    write_files(&ws_path, &[("tests/extra.rs", "#[test]\nfn t() {}\n")]);
    let before_bytes = std::fs::read(&expected).unwrap();
    assert_plan_drift(&runtime, &ws, &art_path);
    assert_eq!(std::fs::read(&expected).unwrap(), before_bytes);
    assert_auto_built(&runtime, &ws, &ws_path).await;
    assert_eq!(plan_calls.load(Ordering::SeqCst), 3);
    assert!(backup_path_for(&expected).is_file());
    let updated: UnitInputSet =
        UnitInputSet::from_json(&std::fs::read(&expected).unwrap()).unwrap();
    assert!(
        updated
            .units
            .iter()
            .any(|u| u.root == "tests/extra.rs" && u.target_kind == "test")
    );

    // Gate 4 (env-change invalidation with 0 file edits): PlanDrift + Stale + auto-replan.
    let tag_before = cold_settings_failure_tag(&ws);
    update(&ws, |cfg| {
        cfg.env = Some(BTreeMap::from([(
            "CARGO_PROFILE_DEV_OVERFLOW_CHECKS".into(),
            "false".into(),
        )]));
    });
    assert_ne!(tag_before, cold_settings_failure_tag(&ws));
    let before_env_bytes = std::fs::read(&expected).unwrap();
    with_readiness(&runtime, &ws, &ws_path, |ev| {
        assert!(matches!(
            ev.input_state(),
            SnapshotInputState::PlanDrift { .. }
        ));
        let r = assess(&ev, &backend);
        assert!(matches!(r.snapshot_state, SnapshotState::Stale { .. }));
        assert!(r.knn_policy(requested_missing_policy(None)).is_none());
    })
    .await;
    assert_eq!(std::fs::read(&expected).unwrap(), before_env_bytes);
    assert_auto_built(&runtime, &ws, &ws_path).await;
    assert_eq!(plan_calls.load(Ordering::SeqCst), 4);
}

#[test]
fn gate_1b_apex3_cold_start_partial_and_empty_cache_byte_parity() {
    let _guards = lock_and_deny_processes();

    let apex_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../apex-3");
    if !apex_path.join("Cargo.lock").is_file() {
        return;
    }
    let apex_canon = std::fs::canonicalize(&apex_path).unwrap();
    let ws = WorkspaceRoot::open(&apex_canon).unwrap().handle();

    let dir = gate_tempdir("apex3-");
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (partial_home, empty_home) = (
        root.join("partial-cargo-home"),
        root.join("empty-cargo-home"),
    );
    std::fs::create_dir_all(&partial_home).unwrap();
    std::fs::create_dir_all(&empty_home).unwrap();
    let (art_partial, art_fs) = open_art(&root, "art-partial");
    let (art_empty, art_empty_fs) = open_art(&root, "art-empty");
    let dst_index = populate_partial_registry_cache_for_direct_deps(
        &apex_canon,
        &partial_home,
        &["accesskit_consumer"],
    )
    .unwrap();
    assert!(!dst_index.join("accesskit_consumer-0.31.0").exists());
    assert!(dst_index.join("serde-1.0.228").is_dir());

    let partial_opts = isolated_options(&partial_home, &apex_canon);
    let _hook = install(
        &ws,
        StaticPlanTestConfig {
            options: partial_opts.clone(),
            env: Some(BTreeMap::new()),
            plan_calls: None,
            before_publish: None,
        },
    );
    let policy = BuildInputPolicy::UnitInputs(None);
    policy
        .resolve_with_lease(&ws, &art_partial, RefreshLease::Acquire(&art_fs))
        .unwrap();
    let expected = policy.expected_path(&ws, &art_partial).unwrap();
    let disk_inputs = std::fs::read(&expected).unwrap();
    let direct = plan_and_walk_static_with_env(&ws, &partial_opts, &BTreeMap::new()).unwrap();
    assert_eq!(
        disk_inputs, direct.inputs_bytes,
        "MCP published bytes must match direct static plan"
    );
    assert_eq!(direct.unit_inputs.units.len(), 16);
    assert_eq!(
        direct
            .unit_inputs
            .units
            .iter()
            .filter(|u| u.semantic_options.contains_key("rmc.derive_helpers.serde"))
            .count(),
        4
    );
    assert!(direct.unproven_external_aliases.is_empty());

    // Empty `$CARGO_HOME`: succeeds with 0 subprocesses & records serde reduced coverage.
    update(&ws, |cfg| {
        cfg.options = isolated_options(&empty_home, &apex_canon);
    });
    policy
        .resolve_with_lease(&ws, &art_empty, RefreshLease::Acquire(&art_empty_fs))
        .unwrap();
    let empty_expected = policy.expected_path(&ws, &art_empty).unwrap();
    let sidecar =
        PlanSidecar::from_json_bytes(&std::fs::read(sidecar_path_for(&empty_expected)).unwrap())
            .unwrap();
    assert!(sidecar.uncached_registry_derives.contains("serde"));
    assert!(sidecar.unproven_external_aliases.contains("serde"));
}

#[test]
fn gate_5_pair_aware_cas_races_opt_in_external_and_kill_switch_guards() {
    let _guards = lock_and_deny_processes();

    let (_dir, root, ws_path, art_path, cargo_home) = gate_dirs("gate5-");
    write_synthetic_workspace(&ws_path);
    unpack_fake_serde(&cargo_home);

    let ws = WorkspaceRoot::open(&ws_path).unwrap().handle();
    let art_fs = ArtifactRoot::open(&art_path).unwrap().handle();
    let opts = isolated_options(&cargo_home, &ws_path);
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let policy = BuildInputPolicy::UnitInputs(None);
    let expected = policy.expected_path(&ws, &art_path).unwrap();

    // 5a. Cold-start CAS race (`ExpectAbsent`): concurrent opt-in capture wins & is preserved verbatim.
    let mut opt_in_plan = plan_and_walk_static_with_env(&ws, &opts, &BTreeMap::new()).unwrap();
    opt_in_plan
        .unit_inputs
        .source_roots
        .push(rmc_graph_build::unit_inputs::SourceRootInput {
            id: "rust-src".into(),
            path: cargo_home.display().to_string(),
            ownership: rmc_graph_build::unit_inputs::SourceOwnership::Std,
        });
    opt_in_plan.unit_inputs.declared_digest = None;
    let opt_in_digest = opt_in_plan.unit_inputs.digest().unwrap();
    opt_in_plan.unit_inputs.declared_digest = Some(opt_in_digest);
    let opt_in_bytes = serde_json::to_vec(&opt_in_plan.unit_inputs).unwrap();
    let opt_in_sidecar = collect_sidecar_bytes(&ws, &opt_in_plan.unit_inputs, &opts.host_scope);
    let race_inputs = opt_in_bytes.clone();
    let race_sidecar = opt_in_sidecar.clone();
    let _hook = install(
        &ws,
        StaticPlanTestConfig {
            options: opts.clone(),
            env: Some(BTreeMap::new()),
            plan_calls: Some(Arc::clone(&plan_calls)),
            before_publish: Some(Box::new(move |path| {
                publish_unit_input_pair(path, &race_inputs, &race_sidecar, false).unwrap();
            })),
        },
    );
    policy
        .resolve_with_lease(&ws, &art_path, RefreshLease::Acquire(&art_fs))
        .expect("CAS conflict re-reads concurrent valid opt-in capture");
    assert_eq!(std::fs::read(&expected).unwrap(), opt_in_bytes);

    // 5c. Opt-in capture guard: Cargo.toml drift refuses without overwriting opt-in capture.
    write_demo_manifest(&ws_path, "opt-in guard");
    let opt_err = policy
        .resolve_with_lease(&ws, &art_path, RefreshLease::Acquire(&art_fs))
        .unwrap_err();
    assert_eq!(opt_err.reason.code(), "sources_changed");
    assert_eq!(std::fs::read(&expected).unwrap(), opt_in_bytes);

    // 5b. Warm-replan sidecar-only CAS race (`ExpectPair`): identical inputs + newer sidecar preserved!
    let (art2, art2_fs) = open_art(&root, "art2");
    let expected2 = policy.expected_path(&ws, &art2).unwrap();
    policy
        .resolve_with_lease(&ws, &art2, RefreshLease::Acquire(&art2_fs))
        .unwrap();
    let stable_inputs = std::fs::read(&expected2).unwrap();
    let stable_set = UnitInputSet::from_json(&stable_inputs).unwrap();
    write_demo_manifest(&ws_path, "sidecar race");
    let newer_sidecar = collect_sidecar_bytes(&ws, &stable_set, &opts.host_scope);
    let race2_inputs = stable_inputs.clone();
    let race2_sidecar = newer_sidecar.clone();
    update(&ws, |cfg| {
        cfg.before_publish = Some(Box::new(move |path| {
            publish_unit_input_pair(path, &race2_inputs, &race2_sidecar, false).unwrap();
        }));
    });
    policy
        .resolve_with_lease(&ws, &art2, RefreshLease::Acquire(&art2_fs))
        .expect("sidecar-only CAS conflict re-reads and preserves newer sidecar");
    assert_eq!(std::fs::read(&expected2).unwrap(), stable_inputs);
    assert_eq!(
        std::fs::read(sidecar_path_for(&expected2)).unwrap(),
        newer_sidecar
    );

    // 5d. External `--unit-inputs` stays strictly read-only on cold start.
    let ext_path = root.join("external.json");
    let ext_err = BuildInputPolicy::UnitInputs(Some(ext_path.clone()))
        .resolve_with_lease(&ws, &art2, RefreshLease::Acquire(&art2_fs))
        .unwrap_err();
    assert_eq!(ext_err.reason, SetupReason::MissingInputs);
    assert!(!ext_path.exists());

    // 5e. Kill switch (`RMC_STATIC_PLAN_DISABLE=1`) fails closed without calling static planner.
    let (art3, art3_fs) = open_art(&root, "art3");
    let before_calls = plan_calls.load(Ordering::SeqCst);
    let _disable = EnvGuard::set(STATIC_PLAN_DISABLE_ENV, Some("1"));
    let kill_err = policy
        .resolve_with_lease(&ws, &art3, RefreshLease::Acquire(&art3_fs))
        .unwrap_err();
    assert_eq!(kill_err.reason, SetupReason::MissingInputs);
    assert_eq!(plan_calls.load(Ordering::SeqCst), before_calls);

    // 5f. Kill switch (`RMC_STATIC_PLAN_DISABLE=1`) on warm PlanDrift fails closed (`SourcesChanged`).
    let warm_before = std::fs::read(&expected2).unwrap();
    write_demo_manifest(&ws_path, "warm kill switch");
    let warm_kill = policy
        .resolve_with_lease(&ws, &art2, RefreshLease::Acquire(&art2_fs))
        .unwrap_err();
    assert_eq!(warm_kill.reason.code(), "sources_changed");
    assert_eq!(plan_calls.load(Ordering::SeqCst), before_calls);
    assert_eq!(std::fs::read(&expected2).unwrap(), warm_before);
}

#[tokio::test]
async fn gate_6_unwitnessed_body_edit_fast_path_and_two_hop_derive_auto_upgrade() {
    let _guards = lock_and_deny_processes();

    let (_dir, root, ws_path, art_path, cargo_home) = gate_dirs("gate6-");
    write_files(
        &root,
        &[
            (
                "ext_pm/Cargo.toml",
                "[package]\nname = \"ext_pm\"\nversion = \"0.1.0\"\n[lib]\nproc-macro = true\n",
            ),
            (
                "ext_pm/src/lib.rs",
                "#[proc_macro_derive(ExtTag, attributes(ext_attr))]\npub fn derive_ext() {}\n",
            ),
            (
                "ws/Cargo.toml",
                "[workspace]\n[package]\nname = \"gate6\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\next_pm = { path = \"../ext_pm\" }\nfake_facade = { version = \"=1.0.0\", features = [\"derive\"] }\n",
            ),
            (
                "ws/Cargo.lock",
                "version = 4\n[[package]]\nname = \"gate6\"\nversion = \"0.1.0\"\ndependencies = [\"ext_pm\", \"fake_facade\"]\n[[package]]\nname = \"ext_pm\"\nversion = \"0.1.0\"\n[[package]]\nname = \"fake_facade\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\ndependencies = [\"fake_proc_macro\"]\n[[package]]\nname = \"fake_proc_macro\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            ),
            ("ws/src/lib.rs", "pub fn v() -> u32 { 1 }\n"),
            (
                "cargo-home/registry/src/index.crates.io-test/fake_facade-1.0.0/Cargo.toml",
                "[package]\nname = \"fake_facade\"\nversion = \"1.0.0\"\n[features]\nderive = [\"dep:fake_proc_macro\"]\n[dependencies]\nfake_proc_macro = { version = \"=1.0.0\", optional = true }\n",
            ),
            (
                "cargo-home/registry/src/index.crates.io-test/fake_facade-1.0.0/src/lib.rs",
                "#[cfg(feature = \"derive\")]\npub use fake_proc_macro::FakeDerive;\n",
            ),
        ],
    );

    let (runtime, ws, expected, plan_calls, _hook) =
        setup_gate_runtime(&art_path, &ws_path, &cargo_home);

    assert_auto_built(&runtime, &ws, &ws_path).await;
    assert_eq!(plan_calls.load(Ordering::SeqCst), 1);
    let sidecar_bytes = std::fs::read(sidecar_path_for(&expected)).unwrap();
    let sidecar = PlanSidecar::from_json_bytes(&sidecar_bytes).unwrap();
    assert!(sidecar.external_plan_inputs_unwitnessed);
    assert!(sidecar.uncached_registry_derives.contains("fake_facade"));
    assert!(
        sidecar
            .derive_cache_probes
            .contains("fake_proc_macro@1.0.0")
    );

    // 1. Body-only `.rs` edit under external_plan_inputs_unwitnessed == true:
    //    0 disk writes, 0 plan_and_walk_static calls, succeeds under ReadOnly lease!
    let inputs_before = std::fs::read(&expected).unwrap();
    write_files(&ws_path, &[("src/lib.rs", "pub fn v() -> u32 { 42 }\n")]);
    let art_fs = ArtifactRoot::open(&art_path).unwrap().handle();
    for lease in [RefreshLease::ReadOnly, RefreshLease::Acquire(&art_fs)] {
        runtime
            .build_input_policy()
            .resolve_with_lease(&ws, &art_path, lease)
            .expect("body-only edit must succeed under ReadOnly and Acquire");
    }
    assert_eq!(plan_calls.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&expected).unwrap(), inputs_before);
    assert_eq!(
        std::fs::read(sidecar_path_for(&expected)).unwrap(),
        sidecar_bytes
    );

    // 2. Unpack two-hop companion fake_proc_macro-1.0.0 -> PlanDrift -> auto-upgrade clears gap!
    write_files(
        &cargo_home.join("registry/src/index.crates.io-test/fake_proc_macro-1.0.0"),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"fake_proc_macro\"\nversion = \"1.0.0\"\n[lib]\nproc-macro = true\n",
            ),
            (
                "src/lib.rs",
                "#[proc_macro_derive(FakeDerive, attributes(fake_h))]\npub fn derive_f() {}\n",
            ),
        ],
    );
    assert_plan_drift(&runtime, &ws, &art_path);
    assert_auto_built(&runtime, &ws, &ws_path).await;
    assert_eq!(plan_calls.load(Ordering::SeqCst), 2);
    let upgraded =
        PlanSidecar::from_json_bytes(&std::fs::read(sidecar_path_for(&expected)).unwrap()).unwrap();
    assert!(upgraded.uncached_registry_derives.is_empty());
}
