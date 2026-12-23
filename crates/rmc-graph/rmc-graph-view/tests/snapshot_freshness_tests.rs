
use super::*;
use rmc_graph_store::compute_fingerprint;
use rmc_workspace_fs::WorkspaceRoot;

fn manifest(mode: &str, fingerprint: &str) -> GraphManifest {
    serde_json::from_value(serde_json::json!({
        "graph_id": "test-graph", "workspace_root": "/w", "workspace_hash": "h",
        "fingerprint": fingerprint, "schema_version": rmc_graph_store::SCHEMA_VERSION,
        "created_at_unix": 0, "node_count": 0, "binding_count": 0,
        "planning_mode": mode,
    }))
    .expect("test manifest")
}

#[test]
fn explicit_snapshot_without_a_catalog_refuses_instead_of_reporting_stale() {
    let td = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        td.path().join("Cargo.toml"),
        "[package]\nname=\"fresh\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
    )
    .expect("write manifest");
    std::fs::create_dir_all(td.path().join("src")).expect("create src");
    std::fs::write(td.path().join("src/lib.rs"), "pub fn fresh() {}\n").expect("write lib");
    let root = WorkspaceRoot::open(td.path()).expect("workspace root");
    // 05.34 regression: before the sweep this took the legacy path and returned
    // stale=true for every explicit snapshot instead of surfacing the problem.
    let error = snapshot_freshness_for(
        &root.handle(),
        "w",
        "any",
        &manifest("explicit_inputs", "any"),
    )
    .expect_err("explicit mode needs its catalog");
    assert!(
        format!("{error}").contains("admitted input catalog"),
        "{error}"
    );
}

#[test]
fn freshness_reports_stale_when_fingerprint_differs() {
    let td = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        td.path().join("Cargo.toml"),
        "[package]\nname=\"fresh\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
    )
    .expect("write manifest");
    std::fs::create_dir_all(td.path().join("src")).expect("create src");
    std::fs::write(td.path().join("src/lib.rs"), "pub fn fresh() {}\n").expect("write lib");

    let root = WorkspaceRoot::open(td.path()).expect("workspace root");
    let workspace = root.handle();
    let actual = compute_fingerprint(&workspace).expect("fingerprint");
    let legacy = manifest("legacy_cargo", &actual);
    let fresh = snapshot_freshness_for(
        &workspace,
        &td.path().display().to_string(),
        &actual,
        &legacy,
    )
    .expect("freshness");
    assert!(!fresh.stale);

    let stale = snapshot_freshness_for(
        &workspace,
        &td.path().display().to_string(),
        "not-current",
        &legacy,
    )
    .expect("freshness");
    assert!(stale.stale);
}
