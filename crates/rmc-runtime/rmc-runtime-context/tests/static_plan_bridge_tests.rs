use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use rmc_graph_build::unit_inputs::{BUILD_SCRIPT_RECORD, SourceOwnership};
use rmc_workspace_fs::WorkspaceRoot;

use super::*;
use crate::build_inputs::{SetupReason, is_server_managed_capture};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvRestoreGuard {
    key: &'static str,
    previous: Option<OsString>,
}

fn write_env(key: &'static str, value: Option<&std::ffi::OsStr>) {
    // SAFETY: serialized by `ENV_LOCK` across all tests touching this env var.
    unsafe {
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
}

impl EnvRestoreGuard {
    fn set(key: &'static str, value: Option<&str>) -> Self {
        let previous = std::env::var_os(key);
        write_env(key, value.map(std::ffi::OsStr::new));
        Self { key, previous }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        write_env(self.key, self.previous.as_deref());
    }
}

fn test_tempdir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/test-data/static-plan-bridge");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(tag)
        .tempdir_in(std::fs::canonicalize(&base).unwrap())
        .unwrap()
}

fn minimal_inputs(ownership: SourceOwnership) -> UnitInputSet {
    let owner = match ownership {
        SourceOwnership::Std => "std",
        SourceOwnership::Dependency => "dependency",
        SourceOwnership::Workspace => "workspace",
        SourceOwnership::Generated => "generated",
    };
    let zero = [0u8; 32];
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema": 1,
        "producer": {"producer": "test", "compiler": "rustc-test", "bridge": "bridge-test"},
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "root", "path": "/ws", "ownership": owner}],
        "units": [{
            "id": "demo-lib", "package_id": "demo@0.1.0", "package_name": "demo",
            "crate_name": "demo", "target_name": "demo", "target_kind": "lib",
            "source_root": "root", "root": "src/lib.rs", "edition": "2024",
            "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
            "cfg": [], "cfg_completeness": "complete", "features": [],
            "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
            "sources": {"src/lib.rs": zero}, "discovery": [],
            "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}
        }],
        "declared_digest": null
    }))
    .unwrap();
    UnitInputSet::from_json(&bytes).unwrap()
}

#[test]
fn cold_start_server_managed_capture_allows_absent_dir_and_blocks_escapes() {
    let dir = test_tempdir("managed-");
    let art = dir.path().join("artifacts");
    std::fs::create_dir_all(&art).unwrap();

    let direct = art.join("unit-inputs/abc123.json");
    assert!(is_server_managed_capture(&direct, &art));
    for bad in [
        art.join("unit-inputs/nested/abc123.json"),
        art.join("unit-inputs/../escape.json"),
        dir.path().join("ext.json"),
    ] {
        assert!(!is_server_managed_capture(&bad, &art), "bad={bad:?}");
    }

    let art_link = dir.path().join("art-link");
    std::os::unix::fs::symlink(&art, &art_link).unwrap();
    assert!(!is_server_managed_capture(
        &art_link.join("unit-inputs/abc123.json"),
        &art_link
    ));

    let decoy = dir.path().join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();
    std::os::unix::fs::symlink(&decoy, art.join("unit-inputs")).unwrap();
    assert!(!is_server_managed_capture(&direct, &art));

    let art2 = dir.path().join("artifacts2");
    std::fs::create_dir_all(art2.join("unit-inputs")).unwrap();
    let target = art2.join("unit-inputs/sym.json");
    std::os::unix::fs::symlink(decoy.join("real.json"), &target).unwrap();
    assert!(!is_server_managed_capture(&target, &art2));
}

#[test]
fn static_plan_disabled_and_opt_in_guards() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    for (val, expected) in [
        (None, false),
        (Some("0"), false),
        (Some("1"), true),
        (Some("TRUE"), true),
    ] {
        let _guard = EnvRestoreGuard::set(STATIC_PLAN_DISABLE_ENV, val);
        assert_eq!(static_plan_disabled(), expected, "value={val:?}");
    }

    let clean = minimal_inputs(SourceOwnership::Workspace);
    assert_eq!(opt_in_capture_guard_reason(&clean), None);
    assert!(
        opt_in_capture_guard_reason(&minimal_inputs(SourceOwnership::Std))
            .unwrap()
            .contains("--rust-src")
    );

    let mut cases = [clean.clone(), clean.clone(), clean];
    cases[0].units[0]
        .generated
        .host_outputs
        .insert("k".into(), [1u8; 32]);
    cases[1].units[0].generated.sources.insert("gen.rs".into());
    cases[2].units[0]
        .semantic_options
        .insert(BUILD_SCRIPT_RECORD.into(), "1".into());
    for case in &cases {
        assert!(opt_in_capture_guard_reason(case).is_some());
    }
}

#[test]
fn reduced_coverage_failure_tag_and_plan_triggers() {
    assert!(ReducedCoverage::default().is_empty());
    assert_eq!(ReducedCoverage::default().diagnostic_message(), None);
    let cov = ReducedCoverage {
        uncached_registry_derives: (0..23).map(|i| format!("crate_{i:02}")).collect(),
        unproven_external_aliases: BTreeSet::from(["serde".into()]),
        missing_outside_manifests: BTreeMap::new(),
    };
    let msg = cov.diagnostic_message().unwrap();
    assert!(msg.contains("+3 more") && msg.contains("serde") && msg.contains("auto-upgrades"));
    let manifest = "/s/libghostty-vt/Cargo.toml";
    let missing = ReducedCoverage {
        missing_outside_manifests: BTreeMap::from([(manifest.into(), "libghostty-vt".into())]),
        ..ReducedCoverage::default()
    };
    let msg = missing.diagnostic_message().unwrap();
    assert!(msg.starts_with("reduced static-plan coverage: outside path dependency manifests"));
    assert!(
        msg.contains("libghostty-vt (/s/libghostty-vt/Cargo.toml)"),
        "{msg}"
    );
    assert!(!msg.contains("$CARGO_HOME"), "{msg}");

    let dir = test_tempdir("failure-tag-");
    let ws_path = dir.path().join("ws");
    std::fs::create_dir_all(ws_path.join(".cargo")).unwrap();
    std::fs::write(
        ws_path.join("Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let ws = WorkspaceRoot::open(&ws_path).unwrap().handle();
    let _hook = static_plan_test_hooks::install(
        &ws,
        static_plan_test_hooks::StaticPlanTestConfig {
            env: Some(BTreeMap::new()),
            ..Default::default()
        },
    );
    let base = cold_settings_failure_tag(&ws);
    static_plan_test_hooks::update(&ws, |c| {
        c.env = Some(BTreeMap::from([("RUSTFLAGS".into(), "--cfg demo".into())]));
    });
    assert_ne!(base, cold_settings_failure_tag(&ws));
    for (rel, body) in [
        ("Cargo.lock", "version = 4\n"),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.94.1\"\n"),
        (".cargo/config.toml", "[build]\njobs = 1\n"),
        ("rmc.toml", "schema = 1\n"),
    ] {
        let before = cold_settings_failure_tag(&ws);
        std::fs::write(ws_path.join(rel), body).unwrap();
        assert_ne!(before, cold_settings_failure_tag(&ws), "rel={rel}");
    }

    for detail in [
        "static plan refused: workspace root has no Cargo.lock",
        "effective planning settings changed",
        "effective settings check failed: invalid toml",
        "existing capture contains opt-in stdlib units; rerun rmc-input-capture --rust-src",
    ] {
        assert_eq!(
            SetupReason::SourcesChanged(detail.into()).plan_trigger(),
            Some(detail)
        );
    }
    for (msg, expected) in [
        ("unsupported plan sidecar schema 99; expected 2 or 3", true),
        ("plan sidecar digest does not match unit inputs", true),
        (
            "plan sidecar contains an inadmissible missing outside manifest path",
            true,
        ),
        ("plan input changed: Cargo.toml", false),
    ] {
        assert_eq!(is_sidecar_integrity_error(msg), expected, "msg={msg}");
    }
}

#[test]
fn missing_outside_manifest_stays_current_until_the_manifest_appears() {
    let dir = test_tempdir("missing-outside-");
    let (root, ws_path) = (dir.path().to_path_buf(), dir.path().join("ws"));
    let manifest = "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[dependencies]\nsib = { path = \"../sib\" }\n";
    let lock = "version = 4\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\ndependencies = [\"sib\"]\n[[package]]\nname = \"sib\"\nversion = \"0.1.0\"\n";
    for (rel, body) in [
        ("Cargo.toml", manifest),
        ("Cargo.lock", lock),
        ("src/lib.rs", ""),
    ] {
        std::fs::create_dir_all(ws_path.join(rel).parent().unwrap()).unwrap();
        std::fs::write(ws_path.join(rel), body).unwrap();
    }
    let ws = WorkspaceRoot::open(&ws_path).unwrap().handle();
    let host_scope = HostConfigScope {
        cargo_home: Some(None),
        ancestor_stop: Some(root.clone()),
    };
    let config = static_plan_test_hooks::StaticPlanTestConfig {
        options: StaticPlanOptions {
            host_scope,
            ..Default::default()
        },
        env: Some(BTreeMap::new()),
        ..Default::default()
    };
    let _hook = static_plan_test_hooks::install(&ws, config);
    let out = plan_static_for_workspace(&ws).unwrap();
    assert_eq!(out.sidecar.missing_outside_manifests.len(), 1);
    let expected = root.join("units.json");
    std::fs::write(&expected, &out.inputs_bytes).unwrap();
    let sidecar = rmc_graph_build::unit_walk::sidecar_path_for(&expected);
    std::fs::write(sidecar, &out.sidecar_bytes).unwrap();
    let setup = |reason| SetupRequired {
        workspace: ws_path.clone(),
        expected_path: expected.clone(),
        reason,
    };
    let validate = || {
        validate_sidecar_for_inputs_checked(&expected, &out.unit_inputs, out.digest, &ws, &setup)
    };
    assert!(matches!(validate(), SidecarValidation::Current { .. }));
    std::fs::create_dir_all(root.join("sib")).unwrap();
    std::fs::write(root.join("sib/Cargo.toml"), "[package]\nname = \"sib\"\n").unwrap();
    assert!(
        matches!(validate(), SidecarValidation::Drift { reason, .. } if reason.contains("now exists"))
    );
}
