//! Fixtures shared by tests of more than one tool endpoint crate.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use rmc_graph_store::WorkspaceGraphStore;
use rmcp::model::CallToolResult;

pub fn test_artifact_root_path() -> &'static std::path::Path {
    static PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| tempfile::tempdir().unwrap().keep())
}

pub fn test_runtime() -> rmc_runtime::RuntimeState {
    let root = rmc_workspace_fs::ArtifactRoot::open(test_artifact_root_path()).unwrap();
    rmc_runtime::RuntimeState::standalone_legacy_cargo(root).unwrap()
}

pub static FASTEMBED_CACHE_ENV_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
pub static OPENROUTER_ENV_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

/// Acquire [`OPENROUTER_ENV_LOCK`] without cascading `PoisonError` if an earlier test panicked.
pub fn lock_openrouter_env() -> std::sync::MutexGuard<'static, ()> {
    OPENROUTER_ENV_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Hold [`OPENROUTER_ENV_LOCK`] while unsetting `OPENROUTER_API_KEY` and pointing
/// `RUST_CODE_MCP_OPENROUTER_BASE_URL` at an unreachable loopback port (`http://127.0.0.1:9`).
///
/// Fields drop in declaration order: env vars restore before the process lock releases.
pub struct OfflineOpenRouterGuard {
    _env: [EnvVarGuard; 2],
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl OfflineOpenRouterGuard {
    pub fn new() -> Self {
        let lock = lock_openrouter_env();
        let env = [
            EnvVarGuard::unset("OPENROUTER_API_KEY"),
            EnvVarGuard::set("RUST_CODE_MCP_OPENROUTER_BASE_URL", "http://127.0.0.1:9"),
        ];
        Self {
            _env: env,
            _lock: lock,
        }
    }
}

impl Default for OfflineOpenRouterGuard {
    fn default() -> Self {
        Self::new()
    }
}

pub fn graph_runtime() -> &'static rmc_runtime::RuntimeState {
    static RUNTIME: OnceLock<rmc_runtime::RuntimeState> = OnceLock::new();
    RUNTIME.get_or_init(test_runtime)
}

pub fn workspace_graph_store(root: &Path) -> WorkspaceGraphStore {
    let workspace = graph_runtime().admit_workspace(root).unwrap();
    graph_runtime().workspace_graph_store(&workspace).unwrap()
}

pub struct EnvVarGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    pub fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let old = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, old }
    }

    pub fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        unsafe {
            std::env::remove_var(key);
        }
        Self { key, old }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.old {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

pub fn write_minimal_cargo_workspace(root: &Path, package_name: &str, source: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "{package_name}"
version = "0.1.0"
edition = "2024"
"#,
        ),
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), source).unwrap();
}

pub fn first_text(result: &CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

/// Create a RAII temporary directory under `target/test-data/<tag>` (never `/tmp`).
pub fn test_tempdir(tag: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/test-data")
        .join(tag);
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(fs::canonicalize(&base).unwrap()).unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    (temp, root)
}

/// Open a standalone `RuntimeState` with `UnitInputs` policy rooted at `art`.
pub fn standalone_runtime(
    art: &Path,
    units: Option<std::path::PathBuf>,
) -> rmc_runtime::RuntimeState {
    fs::create_dir_all(art).unwrap();
    rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(art).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(units),
    )
    .unwrap()
    .with_profile_registry(crate::on_point_fixture::on_point_profile_registry())
}

/// Write a minimal single-lib `UnitInputs` JSON fixture pointing at `ws/src/lib.rs`.
pub fn write_single_unit_inputs(ws: &Path, units: &Path) {
    let hash = [0u8; 32];
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "codemap-auto-prep-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
        "units": [{
            "id": "cm-lib",
            "package_id": "cm_fixture@1",
            "package_name": "cm_fixture",
            "crate_name": "cm_fixture",
            "target_name": "cm_fixture",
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
    fs::write(units, serde_json::to_vec(&inputs).unwrap()).unwrap();
}

/// Build a minimal static-planned workspace and patch its `.plan.json` sidecar with `patch`.
pub async fn static_reduced_coverage_fixture(
    tag: &str,
    patch: impl FnOnce(&mut serde_json::Value),
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    rmc_runtime::RuntimeState,
) {
    let (temp, root) = test_tempdir(tag);
    let (ws_path, art_path) = (root.join("ws"), root.join("artifacts"));
    fs::create_dir_all(ws_path.join("src")).unwrap();
    fs::write(
        ws_path.join("Cargo.toml"),
        "[workspace]\n[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        ws_path.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws_path.join("src/lib.rs"), "pub fn alpha() -> u32 { 1 }\n").unwrap();
    let runtime = standalone_runtime(&art_path, None);
    let ws = runtime.admit_workspace(&ws_path).unwrap();
    let ready = runtime
        .ensure_graph_ready(&ws, &ws_path, false, None)
        .await
        .unwrap();
    assert!(matches!(ready, rmc_runtime::EnsureGraphReady::Ready { .. }));
    let expected = runtime
        .build_input_policy()
        .expected_path(&ws, &art_path)
        .unwrap();
    let sidecar = rmc_graph_build::unit_walk::sidecar_path_for(&expected);
    let mut sc: serde_json::Value = serde_json::from_slice(&fs::read(&sidecar).unwrap()).unwrap();
    patch(&mut sc);
    fs::write(&sidecar, serde_json::to_vec(&sc).unwrap()).unwrap();
    (temp, ws_path, runtime)
}
