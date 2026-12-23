//! Racy-window soundness, invalidation, and bounded LRU tests for `SidecarValidationCache`.

use super::*;
use rmc_graph_build::static_plan::plan_and_walk_static_with_env;
use rmc_workspace_fs::WorkspaceRoot;
use sha2::{Digest, Sha256};
use std::fs;
use std::time::{Duration, SystemTime};

struct Fixture {
    _dir: tempfile::TempDir,
    ws_path: PathBuf,
    cargo_home: PathBuf,
    ws: WorkspaceFs,
    expected: PathBuf,
    inputs: UnitInputSet,
    canonical_digest: [u8; 32],
    options: StaticPlanOptions,
    sidecar: PlanSidecar,
    raw_digest: [u8; 32],
}

fn write_settled(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
    let settled = SystemTime::now() - Duration::from_secs(10);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(settled)
        .unwrap();
}

fn build_fixture(tag: &str, with_registry: bool) -> Fixture {
    let base =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-data/sidecar-cache");
    fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix(tag)
        .tempdir_in(fs::canonicalize(&base).unwrap())
        .unwrap();
    let root = dir.path().to_path_buf();
    let ws_path = root.join("ws");
    let cargo_home = root.join("cargo-home");
    write_settled(
        &ws_path.join("Cargo.toml"),
        b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_settled(
        &ws_path.join("Cargo.lock"),
        b"version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write_settled(&ws_path.join("src/lib.rs"), b"pub fn demo() {}\n");
    write_settled(&ws_path.join("tests/smoke.rs"), b"#[test] fn ok() {}\n");
    if with_registry {
        fs::create_dir_all(cargo_home.join("registry/src/index.crates.io-test")).unwrap();
    }
    let ws = WorkspaceRoot::open(&ws_path).unwrap().handle();
    let options = StaticPlanOptions {
        host_scope: HostConfigScope {
            cargo_home: Some(Some(cargo_home.clone())),
            ancestor_stop: Some(root.clone()),
        },
        compiler_id_override: None,
        allow_registry_derive_catalog: with_registry,
    };
    let planned = plan_and_walk_static_with_env(&ws, &options, &BTreeMap::new()).unwrap();
    let expected = root.join("unit-inputs/demo.json");
    let raw_digest: [u8; 32] = Sha256::digest(&planned.sidecar_bytes).into();
    write_settled(&sidecar_path_for(&expected), &planned.sidecar_bytes);
    Fixture {
        _dir: dir,
        ws_path,
        cargo_home,
        ws,
        expected,
        inputs: planned.unit_inputs,
        canonical_digest: planned.digest,
        options,
        sidecar: planned.sidecar,
        raw_digest,
    }
}

impl Fixture {
    fn settings(&self, env: BTreeMap<String, String>) -> SettingsKey {
        SettingsKey::capture(self.options.clone(), env)
    }

    fn key<'a>(&'a self, settings: &'a SettingsKey) -> SidecarCacheKey<'a> {
        SidecarCacheKey {
            expected: &self.expected,
            workspace: &self.ws,
            canonical_digest: self.canonical_digest,
            settings,
        }
    }

    fn insert(&self, cache: &SidecarValidationCache, key: &SidecarCacheKey<'_>, now: i128) -> bool {
        cache.insert_at(key, &self.inputs, (&self.sidecar, self.raw_digest), now)
    }

    fn settled_now(&self) -> i128 {
        rmc_workspace_fs::now_ns() + RACY_WINDOW_NS * 10
    }
}

#[test]
fn settled_hit_and_file_sidecar_or_pending_invalidation() {
    let f = build_fixture("hit-file-", false);
    let cache = SidecarValidationCache::new(4);
    let settings = f.settings(BTreeMap::new());
    let key = f.key(&settings);
    let now = f.settled_now();

    assert!(f.insert(&cache, &key, now));
    assert_eq!(cache.len(), 1);
    assert_eq!(
        cache.get_at(&key, now),
        Some((f.sidecar.clone(), f.raw_digest))
    );

    // Editing a watched manifest invalidates and evicts immediately.
    write_settled(
        &f.ws_path.join("Cargo.toml"),
        b"[package]\nname = \"demo\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
    );
    assert!(cache.get_at(&key, now + 1).is_none());
    assert_eq!(cache.len(), 0);

    // Editing `.plan.json` invalidates and evicts immediately.
    assert!(f.insert(&cache, &key, now + 2));
    write_settled(&sidecar_path_for(&f.expected), b"{}");
    assert!(cache.get_at(&key, now + 3).is_none());
    assert_eq!(cache.len(), 0);

    // Appearing `.plan.json.next` invalidates and evicts immediately.
    write_settled(
        &sidecar_path_for(&f.expected),
        &f.sidecar.to_json_bytes().unwrap(),
    );
    assert!(f.insert(&cache, &key, now + 4));
    write_settled(&pending_sidecar_path_for(&f.expected), b"{}");
    assert!(cache.get_at(&key, now + 5).is_none());
    assert_eq!(cache.len(), 0);
}

#[test]
fn dir_presence_settings_config_and_registry_changes_invalidate() {
    let mut f = build_fixture("dir-set-", true);
    // Remove `rmc.toml` from sidecar map to verify unconditional watch when settings digest is set.
    f.sidecar.workspace_files.remove("rmc.toml");
    let manifest = f.ws_path.with_file_name("sib").join("Cargo.toml");
    let recorded = BTreeMap::from([(manifest.display().to_string(), "sib".into())]);
    f.sidecar.missing_outside_manifests = recorded;
    let cache = SidecarValidationCache::new(4);
    let s_a = f.settings(BTreeMap::new());
    let key_a = f.key(&s_a);
    let now = f.settled_now();

    assert!(f.insert(&cache, &key_a, now));
    fs::write(f.ws_path.join("tests/extra.rs"), b"#[test] fn extra() {}\n").unwrap();
    let t1 = rmc_workspace_fs::now_ns() + RACY_WINDOW_NS * 20;
    assert!(cache.get_at(&key_a, t1).is_none());
    assert_eq!(cache.len(), 0);

    assert!(f.insert(&cache, &key_a, t1));
    write_settled(&f.ws_path.join("src/main.rs"), b"fn main() {}\n");
    assert!(cache.get_at(&key_a, t1 + 1).is_none());
    fs::remove_file(f.ws_path.join("src/main.rs")).unwrap();

    assert!(f.insert(&cache, &key_a, t1 + 2));
    write_settled(&f.ws_path.join("rmc.toml"), b"[toolchain]\n");
    assert!(cache.get_at(&key_a, t1 + 3).is_none());
    fs::remove_file(f.ws_path.join("rmc.toml")).unwrap();

    assert!(f.insert(&cache, &key_a, t1 + 4));
    write_settled(&f.cargo_home.join("config.toml"), b"[build]\njobs = 1\n");
    assert!(cache.get_at(&key_a, t1 + 5).is_none());
    fs::remove_file(f.cargo_home.join("config.toml")).unwrap();

    assert!(f.insert(&cache, &key_a, t1 + 6));
    let s_b = f.settings(BTreeMap::from([("RUSTFLAGS".into(), "--cfg demo".into())]));
    assert!(cache.get_at(&f.key(&s_b), t1 + 7).is_none());
    assert_eq!(cache.len(), 0);

    assert!(f.insert(&cache, &key_a, t1 + 8));
    fs::create_dir_all(
        f.cargo_home
            .join("registry/src/index.crates.io-test/serde-1.0.0"),
    )
    .unwrap();
    let t2 = rmc_workspace_fs::now_ns() + RACY_WINDOW_NS * 30;
    assert!(cache.get_at(&key_a, t2).is_none());
    assert_eq!(cache.len(), 0);

    // A recorded absent outside manifest that appears invalidates a settled entry (G1, F1).
    assert!(f.insert(&cache, &key_a, t2 + 1));
    assert!(cache.get_at(&key_a, t2 + 2).is_some());
    write_settled(&manifest, b"[package]\nname = \"sib\"\n");
    assert!(cache.get_at(&key_a, t2 + 3).is_none());
}

#[test]
fn racy_window_future_mtime_zero_capacity_and_lru_eviction() {
    let f0 = build_fixture("lru-0-", false);
    let f1 = build_fixture("lru-1-", false);
    let f2 = build_fixture("lru-2-", false);
    let (s0, s1, s2) = (
        f0.settings(BTreeMap::new()),
        f1.settings(BTreeMap::new()),
        f2.settings(BTreeMap::new()),
    );
    let (k0, k1, k2) = (f0.key(&s0), f1.key(&s1), f2.key(&s2));

    let sidecar_id = stat_absolute(&sidecar_path_for(&f0.expected))
        .unwrap()
        .unwrap();
    let racy_now = sidecar_id.mtime_ns() + RACY_WINDOW_NS - 1;
    let cache = SidecarValidationCache::new(2);
    assert!(!f0.insert(&cache, &k0, racy_now));
    assert!(!f0.insert(&cache, &k0, sidecar_id.mtime_ns() - 1));
    assert!(!f0.insert(&SidecarValidationCache::new(0), &k0, f0.settled_now()));
    assert_eq!(cache.len(), 0);

    let now = f2.settled_now();
    assert!(f0.insert(&cache, &k0, now));
    assert!(cache.get_at(&k0, racy_now).is_none());
    assert_eq!(cache.len(), 0);

    assert!(f0.insert(&cache, &k0, now));
    assert!(f1.insert(&cache, &k1, now));
    assert!(cache.get_at(&k0, now).is_some());
    assert!(f2.insert(&cache, &k2, now));
    assert_eq!(cache.len(), 2);
    assert!(cache.get_at(&k1, now).is_none());
    assert!(cache.get_at(&k0, now).is_some());
    assert!(cache.get_at(&k2, now).is_some());
}
