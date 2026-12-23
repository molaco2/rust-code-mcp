// rmc-boundary: legacy-cargo
use crate::edit_sessions::hash_file;
use crate::state::test_support::*;
use crate::state::*;

#[path = "state_coordination_lifecycle_tests.rs"]
mod lifecycle;

#[test]
fn durable_publication_marker_is_reported_and_graph_reads_fail_closed() {
    let fixture = mutation_fixture();
    let workspace = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let store = fixture.runtime.workspace_graph_store(&workspace).unwrap();
    rmc_graph_store::test_mark_publication_pending(&store).unwrap();

    assert_eq!(
        fixture.runtime.read_freshness(&fixture.workspace),
        ReadFreshness::PendingOrInterrupted
    );
    let status = fixture.runtime.workspace_freshness(&fixture.workspace);
    assert!(status.publication_pending);
    assert_eq!(status.read_freshness, ReadFreshness::PendingOrInterrupted);
    assert!(rmc_graph_store::open_current(&store).is_err());

    rmc_graph_store::test_clear_publication_pending(&store).unwrap();
    assert!(
        !fixture
            .runtime
            .workspace_freshness(&fixture.workspace)
            .publication_pending
    );
    assert_eq!(
        fixture.runtime.read_freshness(&fixture.workspace),
        ReadFreshness::Fresh
    );
}

#[tokio::test]
async fn clear_runtime_drops_pending_edit_flag() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();

    let runtime = test_runtime();
    runtime.edit_sessions().mark_pending(&workspace);
    assert!(runtime.edit_sessions().has_pending_edits(&workspace));

    let report = runtime
        .clear(RuntimeClearRequest {
            scope: RuntimeClearScope::Workspace,
            workspace: Some(workspace.clone()),
        })
        .await
        .unwrap();

    assert_eq!(report.edit_sessions_cleared, 1);
    assert!(
        !runtime.edit_sessions().has_pending_edits(&workspace),
        "clear_runtime must drop the workspace pending-edits flag"
    );
}

#[tokio::test]
async fn runtime_status_surfaces_pending_edit_workspaces() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();

    let runtime = test_runtime();
    runtime.edit_sessions().mark_pending(&workspace);

    let status = runtime.status().await;
    assert_eq!(status.edit_sessions.pending_count, 1);
    assert_eq!(
        status.edit_sessions.pending_workspaces,
        vec![
            std::fs::canonicalize(&workspace)
                .unwrap()
                .display()
                .to_string()
        ]
    );
}

#[test]
fn enforcement_report_defaults_to_nothing_required_without_config() {
    // PR-20: a workspace with no `rmc.toml` reports the all-off policy — nothing required, empty
    // quality limits, no allowlist entries — so default behavior is unchanged.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();

    let runtime = test_runtime();
    let report = runtime.enforcement_report(&workspace).unwrap();

    assert!(!report.compile_required);
    assert!(!report.test_required);
    assert_eq!(report.quality_advisory, QualityLimits::default());
    assert_eq!(report.quality_hard, QualityLimits::default());
    assert_eq!(report.allowlist_entry_count, 0);

    // Serializes with the documented keys (the tool-wire surface).
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["compile_required"], false);
    assert_eq!(json["test_required"], false);
    assert_eq!(json["allowlist_entry_count"], 0);
    assert!(json["quality_advisory"].is_object());
    assert!(json["quality_hard"].is_object());
}

#[test]
fn enforcement_report_errors_for_nonexistent_workspace() {
    // PR-20 follow-up: a missing workspace path is a caller/config error, not an all-off default.
    // The all-off default is reserved for an existing workspace with no `rmc.toml`.
    let temp = tempfile::tempdir().unwrap();
    let missing_workspace = temp.path().join("missing-workspace");

    let runtime = test_runtime();
    let error = runtime
        .enforcement_report(&missing_workspace)
        .expect_err("nonexistent workspace must be rejected");

    assert!(
        format!("{error:#}").contains("root_unavailable"),
        "{error:#}"
    );
}

#[tokio::test]
async fn runtime_status_omits_removed_verification_readiness() {
    let runtime = test_runtime();
    let status = runtime.status().await;
    let json = serde_json::to_value(&status).unwrap();

    assert!(
        json.get("policy").is_none(),
        "removed RMC_MODE policy remained: {json}"
    );
    assert!(json["sync"].is_object());
    assert!(json["edit_sessions"].is_object());
    assert_eq!(json["edit_sessions"]["pending_count"], 0);
    assert!(json["edit_sessions"].get("pending").is_none(), "{json}");
    assert!(
        json["edit_sessions"].get("pending_workspaces").is_none(),
        "{json}"
    );
    assert!(json["background_sync"].is_object());
    assert!(json["process"].is_object());
    assert!(
        json.get("verification").is_none(),
        "removed readiness remained: {json}"
    );
}

#[test]
fn build_graph_snapshot_refuses_unrecovered_artifact_journal() {
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/runtime-journal-probe-tests");
    std::fs::create_dir_all(&target).unwrap();
    let temp = tempfile::tempdir_in(target).unwrap();
    let workspace_path = temp.path().join("ws");
    let artifact_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src")).unwrap();
    std::fs::create_dir(&artifact_path).unwrap();
    std::fs::write(
        workspace_path.join("Cargo.toml"),
        "[package]\nname=\"journal_probe_fixture\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();

    let runtime =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifact_path).unwrap()).unwrap();
    let workspace = runtime.admit_workspace(&workspace_path).unwrap();
    let journal_dir = artifact_path.join(rmc_graph_store::artifact_journal_workspace_dir(
        workspace.identity(),
    ));
    std::fs::create_dir_all(&journal_dir).unwrap();
    std::fs::write(journal_dir.join("intent"), b"pending transaction intent\n").unwrap();

    let error = runtime
        .build_graph_snapshot(&workspace, BuildOptions::legacy_cargo())
        .expect_err("graph publication must refuse an unrecovered .rmc-journal");
    assert!(
        error.downcast_ref::<WorkspaceRecoveryRequired>().is_some(),
        "expected WorkspaceRecoveryRequired, got: {error:#}"
    );
    let store = runtime.workspace_graph_store(&workspace).unwrap();
    assert!(
        rmc_graph_store::current_graph_id(&store).unwrap().is_none(),
        "refused build must not publish CURRENT"
    );
}

#[test]
fn build_graph_snapshot_refuses_when_external_writer_holds_lease() {
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/runtime-journal-probe-tests");
    std::fs::create_dir_all(&target).unwrap();
    let temp = tempfile::tempdir_in(target).unwrap();
    let workspace_path = temp.path().join("ws");
    let artifact_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src")).unwrap();
    std::fs::create_dir(&artifact_path).unwrap();
    std::fs::write(
        workspace_path.join("Cargo.toml"),
        "[package]\nname=\"lease_probe_fixture\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();

    let runtime =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifact_path).unwrap()).unwrap();
    let workspace = runtime.admit_workspace(&workspace_path).unwrap();
    let _external_lease =
        rmc_graph_store::WorkspaceEditLease::acquire(runtime.artifact_root(), &workspace).unwrap();

    let error = runtime
        .build_graph_snapshot(&workspace, BuildOptions::legacy_cargo())
        .expect_err("direct build_graph_snapshot must refuse when another writer holds the lease");
    assert!(
        error
            .downcast_ref::<rmc_graph_store::WorkspaceSessionBusy>()
            .is_some(),
        "expected WorkspaceSessionBusy, got: {error:#}"
    );
    let store = runtime.workspace_graph_store(&workspace).unwrap();
    assert!(
        rmc_graph_store::current_graph_id(&store).unwrap().is_none(),
        "refused build must not publish CURRENT"
    );
}

#[test]
fn build_graph_snapshot_with_lease_rejects_mismatched_workspace_lease() {
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/runtime-journal-probe-tests");
    std::fs::create_dir_all(&target).unwrap();
    let temp = tempfile::tempdir_in(target).unwrap();
    let ws_a = temp.path().join("ws-a");
    let ws_b = temp.path().join("ws-b");
    let artifact_path = temp.path().join("artifacts");
    std::fs::create_dir_all(ws_a.join("src")).unwrap();
    std::fs::create_dir_all(ws_b.join("src")).unwrap();
    std::fs::create_dir(&artifact_path).unwrap();
    std::fs::write(
        ws_a.join("Cargo.toml"),
        "[package]\nname=\"lease_mismatch_a\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
    )
    .unwrap();
    std::fs::write(ws_a.join("src/lib.rs"), "pub fn a() -> u32 { 1 }\n").unwrap();

    let runtime =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifact_path).unwrap()).unwrap();
    let workspace_a = runtime.admit_workspace(&ws_a).unwrap();
    let workspace_b = runtime.admit_workspace(&ws_b).unwrap();
    let lease_b =
        rmc_graph_store::WorkspaceEditLease::acquire(runtime.artifact_root(), &workspace_b)
            .unwrap();

    let error = runtime
        .build_graph_snapshot_with_lease(&workspace_a, &lease_b, BuildOptions::legacy_cargo())
        .expect_err("mismatched workspace lease must be rejected");
    assert!(
        format!("{error:#}").contains("workspace edit lease does not match"),
        "{error:#}"
    );
    let store = runtime.workspace_graph_store(&workspace_a).unwrap();
    assert!(
        rmc_graph_store::current_graph_id(&store).unwrap().is_none(),
        "refused build must not publish CURRENT"
    );
}

#[tokio::test]
async fn runtime_workspace_freshness_reports_pending_and_serializes_keys() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let canonical = std::fs::canonicalize(&workspace)
        .unwrap()
        .display()
        .to_string();

    let runtime = test_runtime();

    // Clean workspace → fresh, not pending, no caveat.
    let fresh = runtime.workspace_freshness(&workspace);
    assert!(!fresh.has_pending_edits);
    assert_eq!(fresh.read_freshness, ReadFreshness::Fresh);
    assert!(fresh.read_caveat.is_none());
    assert_eq!(
        fresh.workspace, canonical,
        "the reported path is canonicalized"
    );

    // Marking pending → pending_or_interrupted, with a caveat.
    runtime.edit_sessions().mark_pending(&workspace);
    let pending = runtime.workspace_freshness(&workspace);
    assert!(pending.has_pending_edits);
    assert_eq!(pending.read_freshness, ReadFreshness::PendingOrInterrupted);
    assert!(
        pending.read_caveat.is_some(),
        "a pending state carries a read caveat"
    );

    // Serializes with the documented snake_case keys.
    let json = serde_json::to_value(&pending).unwrap();
    assert_eq!(json["workspace"], canonical);
    assert_eq!(json["has_pending_edits"], true);
    assert_eq!(json["read_freshness"], "pending_or_interrupted");
    assert!(json.get("has_warm_session").is_none());
    assert!(json["read_caveat"].is_string());
}

#[tokio::test]
async fn runtime_workspace_freshness_surfaces_out_of_band_edit_state() {
    // PR-16 wiring: `workspace_freshness` runs the on-demand PURE out-of-band detection and surfaces
    // the `externally_dirty` bool + `external_edit_epoch`. RA-free — the read-set is seeded directly
    // (as a real `simulate` would via `record_read_set`) and an external `std::fs::write` stands in
    // for a direct out-of-band edit. This direct-registry test advances the epoch with a later
    // `record_read_set`; status detection itself stays pure.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let file = workspace.join("src/a.rs");
    std::fs::write(&file, b"orig").unwrap();

    let runtime = test_runtime();

    // Seed a one-file read-set from CURRENT disk, exactly as a real `simulate` would.
    let seed = |path: &std::path::Path| {
        let mut base = std::collections::BTreeMap::new();
        base.insert("src/a.rs".to_string(), hash_file(path));
        base
    };

    // Nothing tracked yet → not externally dirty, epoch 0.
    let clean = runtime.workspace_freshness(&workspace);
    assert!(!clean.externally_dirty);
    assert_eq!(clean.external_edit_epoch, 0);

    // Record the read-set (system observation), then an OUT-OF-BAND write lands.
    runtime
        .edit_sessions()
        .record_read_set(&workspace, &seed(&file));
    std::fs::write(&file, b"externally changed").unwrap();

    // On-demand PURE detection via the status view → externally dirty, but the epoch is still 0
    // (not yet re-observed at a record boundary). Serializes with snake_case keys.
    let dirty = runtime.workspace_freshness(&workspace);
    assert!(
        dirty.externally_dirty,
        "the direct edit is detected as out-of-band"
    );
    assert_eq!(
        dirty.external_edit_epoch, 0,
        "detection is pure — the epoch is unchanged"
    );
    let json = serde_json::to_value(&dirty).unwrap();
    assert_eq!(json["externally_dirty"], true);
    assert_eq!(json["external_edit_epoch"], 0);

    // A later simulate re-observes the change → the epoch advances to 1 and the re-baseline clears.
    runtime
        .edit_sessions()
        .record_read_set(&workspace, &seed(&file));
    let observed = runtime.workspace_freshness(&workspace);
    assert_eq!(
        observed.external_edit_epoch, 1,
        "re-observation at a record boundary bumps the epoch"
    );
    assert!(
        !observed.externally_dirty,
        "the re-observation re-baselined to current disk"
    );
}

#[tokio::test]
async fn runtime_workspace_freshness_carries_external_dirty_files_and_remediation() {
    // PR-17: a dirty workspace's status carries the capped file summary + the shared remediation
    // sentence; a clean workspace omits both on the wire (skip_serializing_if). RA-free — the
    // read-set is seeded directly (as a real `simulate` would via `record_read_set`) and an
    // external `std::fs::write` stands in for a direct out-of-band edit.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let file = workspace.join("src/a.rs");
    std::fs::write(&file, b"orig").unwrap();

    let runtime = test_runtime();

    // Clean → both new fields absent from the serialized status.
    let clean = runtime.workspace_freshness(&workspace);
    assert!(clean.externally_dirty_files.is_empty());
    assert_eq!(clean.externally_dirty_file_count, 0);
    assert_eq!(clean.externally_dirty_files_cap, 0);
    assert!(!clean.externally_dirty_files_truncated);
    assert!(clean.external_edit_remediation.is_none());
    let clean_json = serde_json::to_value(&clean).unwrap();
    assert!(
        clean_json.get("externally_dirty_files").is_none(),
        "{clean_json}"
    );
    assert!(
        clean_json.get("externally_dirty_file_count").is_none(),
        "{clean_json}"
    );
    assert!(
        clean_json.get("externally_dirty_files_cap").is_none(),
        "{clean_json}"
    );
    assert!(
        clean_json.get("externally_dirty_files_truncated").is_none(),
        "{clean_json}"
    );
    assert!(
        clean_json.get("external_edit_remediation").is_none(),
        "{clean_json}"
    );

    // Seed the read-set (system observation), then an OUT-OF-BAND write lands.
    let mut base = std::collections::BTreeMap::new();
    base.insert("src/a.rs".to_string(), hash_file(&file));
    runtime.edit_sessions().record_read_set(&workspace, &base);
    std::fs::write(&file, b"externally changed").unwrap();

    // Dirty → the capped file summary lists the drift and the remediation sentence is present.
    let dirty = runtime.workspace_freshness(&workspace);
    assert!(dirty.externally_dirty);
    assert_eq!(dirty.externally_dirty_files, vec!["src/a.rs".to_string()]);
    assert_eq!(dirty.externally_dirty_file_count, 1);
    assert_eq!(dirty.externally_dirty_files_cap, 20);
    assert!(!dirty.externally_dirty_files_truncated);
    let remediation = dirty
        .external_edit_remediation
        .as_deref()
        .expect("dirty owes remediation");
    assert!(
        remediation.contains("edited directly on disk"),
        "{remediation}"
    );
    assert!(remediation.contains("src/a.rs"), "{remediation}");

    let dirty_json = serde_json::to_value(&dirty).unwrap();
    assert_eq!(
        dirty_json["externally_dirty_files"],
        serde_json::json!(["src/a.rs"])
    );
    assert_eq!(dirty_json["externally_dirty_file_count"], 1);
    assert_eq!(dirty_json["externally_dirty_files_cap"], 20);
    assert!(
        dirty_json.get("externally_dirty_files_truncated").is_none(),
        "{dirty_json}"
    );
    assert!(
        dirty_json["external_edit_remediation"].is_string(),
        "{dirty_json}"
    );
}

#[tokio::test]
async fn runtime_workspace_freshness_marks_external_dirty_file_sample_truncation() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let runtime = test_runtime();

    let mut base = std::collections::BTreeMap::new();
    let mut files = Vec::new();
    for i in 0..25 {
        let rel = format!("src/f{i:02}.rs");
        let abs = workspace.join(&rel);
        std::fs::write(&abs, format!("v0-{i}")).unwrap();
        base.insert(rel, hash_file(&abs));
        files.push(abs);
    }
    runtime.edit_sessions().record_read_set(&workspace, &base);
    for (i, file) in files.iter().enumerate() {
        std::fs::write(file, format!("v1-{i}")).unwrap();
    }

    let dirty = runtime.workspace_freshness(&workspace);
    assert!(dirty.externally_dirty);
    assert_eq!(dirty.externally_dirty_files.len(), 20);
    assert_eq!(dirty.externally_dirty_files[0], "src/f00.rs");
    assert_eq!(dirty.externally_dirty_files[19], "src/f19.rs");
    assert_eq!(dirty.externally_dirty_file_count, 25);
    assert_eq!(dirty.externally_dirty_files_cap, 20);
    assert!(dirty.externally_dirty_files_truncated);
    let remediation = dirty
        .external_edit_remediation
        .as_deref()
        .expect("remediation");
    assert!(
        remediation.contains("25 files were edited directly on disk"),
        "{remediation}"
    );
    assert!(remediation.contains("and 15 more"), "{remediation}");

    let json = serde_json::to_value(&dirty).unwrap();
    assert_eq!(
        json["externally_dirty_files"]
            .as_array()
            .expect("file sample")
            .len(),
        20
    );
    assert_eq!(json["externally_dirty_file_count"], 25);
    assert_eq!(json["externally_dirty_files_cap"], 20);
    assert_eq!(json["externally_dirty_files_truncated"], true);
}

/// Bug #5 regression: `workspace_freshness` canonicalizes non-canonical path aliases
/// (`.` / `..`) so status never drifts across equivalent spellings, while refusing to
/// follow a symlink root.
#[tokio::test]
async fn workspace_freshness_canonicalizes_non_canonical_path_aliases() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let file = workspace.join("src/a.rs");
    std::fs::write(&file, b"v0").unwrap();
    let canonical = std::fs::canonicalize(&workspace)
        .unwrap()
        .display()
        .to_string();

    let runtime = test_runtime();
    runtime.edit_sessions().mark_pending(&workspace);
    let mut base = std::collections::BTreeMap::new();
    base.insert("src/a.rs".to_string(), hash_file(&file));
    runtime.edit_sessions().record_read_set(&workspace, &base);
    std::fs::write(&file, b"v1").unwrap();

    let aliased = workspace.join(".").join("src").join("..");
    let status = runtime.workspace_freshness(&aliased);
    assert_eq!(
        status.workspace, canonical,
        "workspace_freshness must report canonical workspace path"
    );
    assert!(status.has_pending_edits);
    assert!(status.externally_dirty);
    assert_eq!(status.externally_dirty_files, vec!["src/a.rs".to_string()]);

    #[cfg(unix)]
    {
        let linked = temp.path().join("linked-ws");
        std::os::unix::fs::symlink(&workspace, &linked).unwrap();
        let symlink_status = runtime.workspace_freshness(&linked);
        assert_ne!(
            symlink_status.workspace, canonical,
            "symlink root must not be silently followed during status canonicalization"
        );
    }
}

/// Bug #6 regression: `RuntimeState::clear` clears `workspace_build_options` and
/// `workspace_recovery` for the targeted workspace (leaving siblings intact) and clears
/// both maps completely on a global `All` clear.
#[tokio::test]
async fn clear_clears_cached_build_options_and_recovery_state() {
    let temp = tempfile::tempdir().unwrap();
    let ws_a = temp.path().join("ws-a");
    let ws_b = temp.path().join("ws-b");
    std::fs::create_dir(&ws_a).unwrap();
    std::fs::create_dir(&ws_b).unwrap();

    let runtime = test_runtime();
    let admitted_a = runtime.admit_workspace(&ws_a).unwrap();
    let admitted_b = runtime.admit_workspace(&ws_b).unwrap();

    let mut custom_opts = BuildOptions::legacy_cargo();
    custom_opts.fact_scope = rmc_graph_build::NativeFactScope::WorkspaceAndDependencies;
    custom_opts.workers = 3;
    runtime.set_build_options(&admitted_a, custom_opts.clone());
    runtime.set_build_options(&admitted_b, custom_opts);
    {
        let mut recovery = runtime
            .workspace_recovery
            .lock()
            .expect("workspace recovery mutex poisoned");
        recovery.insert(admitted_a.identity(), WorkspaceRecovery::Recovered);
        recovery.insert(admitted_b.identity(), WorkspaceRecovery::Clean);
    }

    assert_eq!(
        runtime.build_options_for(&admitted_a).unwrap().fact_scope,
        rmc_graph_build::NativeFactScope::WorkspaceAndDependencies
    );
    assert_eq!(
        runtime.workspace_freshness(&ws_a).recovery,
        WorkspaceRecovery::Recovered
    );
    assert_eq!(
        serde_json::to_value(runtime.workspace_freshness(&ws_a)).unwrap()["recovery"],
        serde_json::json!({ "state": "recovered" })
    );

    let per_ws = runtime
        .clear(RuntimeClearRequest {
            scope: RuntimeClearScope::Workspace,
            workspace: Some(ws_a.clone()),
        })
        .await
        .unwrap();
    assert_eq!(per_ws.build_options_cleared, 1);
    assert_eq!(per_ws.recovery_states_cleared, 1);
    assert_eq!(
        runtime.build_options_for(&admitted_a).unwrap().fact_scope,
        rmc_graph_build::NativeFactScope::WorkspaceOnly
    );
    assert_eq!(
        runtime.workspace_freshness(&ws_a).recovery,
        WorkspaceRecovery::NotAttempted
    );
    assert!(
        serde_json::to_value(runtime.workspace_freshness(&ws_a))
            .unwrap()
            .get("recovery")
            .is_none()
    );
    // Sibling workspace state must remain intact.
    assert_eq!(
        runtime.build_options_for(&admitted_b).unwrap().fact_scope,
        rmc_graph_build::NativeFactScope::WorkspaceAndDependencies
    );
    assert_eq!(
        runtime.workspace_freshness(&ws_b).recovery,
        WorkspaceRecovery::Clean
    );

    let global = runtime
        .clear(RuntimeClearRequest {
            scope: RuntimeClearScope::All,
            workspace: None,
        })
        .await
        .unwrap();
    assert_eq!(global.build_options_cleared, 1);
    assert_eq!(global.recovery_states_cleared, 1);
    assert_eq!(
        runtime.build_options_for(&admitted_b).unwrap().fact_scope,
        rmc_graph_build::NativeFactScope::WorkspaceOnly
    );
    assert_eq!(
        runtime.workspace_freshness(&ws_b).recovery,
        WorkspaceRecovery::NotAttempted
    );
}

fn explicit_unit_inputs_fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let ws = base.join("ws");
    let artifacts = base.join("artifacts");
    let units_path = base.join("units.json");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir(&artifacts).unwrap();
    // Deliberately no Cargo.toml: any build must come from supplied unit inputs.
    let source = "pub fn value() -> u32 { 1 }\n";
    std::fs::write(ws.join("src/lib.rs"), source).unwrap();
    let hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "ensure-graph-ready-fixture-v1",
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
    (temp, ws, artifacts, units_path)
}

#[test]
fn interactive_auto_build_limits_parses_env_and_caps_workers() {
    assert_eq!(
        interactive_auto_build_limits_from_env(None).max_elapsed,
        std::time::Duration::from_secs(DEFAULT_AUTO_BUILD_TIMEOUT_SECS)
    );
    assert_eq!(
        interactive_auto_build_limits_from_env(Some("")).max_elapsed,
        std::time::Duration::from_secs(DEFAULT_AUTO_BUILD_TIMEOUT_SECS)
    );
    assert_eq!(
        interactive_auto_build_limits_from_env(Some("0")).max_elapsed,
        std::time::Duration::from_secs(DEFAULT_AUTO_BUILD_TIMEOUT_SECS)
    );
    assert_eq!(
        interactive_auto_build_limits_from_env(Some("not-a-number")).max_elapsed,
        std::time::Duration::from_secs(DEFAULT_AUTO_BUILD_TIMEOUT_SECS)
    );
    assert_eq!(
        interactive_auto_build_limits_from_env(Some("20")).max_elapsed,
        std::time::Duration::from_secs(20)
    );
    assert_eq!(
        interactive_auto_build_limits_from_env(Some(" 30 ")).max_elapsed,
        std::time::Duration::from_secs(30)
    );
    assert_eq!(
        interactive_auto_build_limits_from_env(Some("999999")).max_elapsed,
        std::time::Duration::from_secs(super::MAX_AUTO_BUILD_TIMEOUT_SECS)
    );
    let workers = interactive_auto_build_workers();
    assert!((1..=4).contains(&workers), "workers={workers}");
    assert_eq!(prepare_build_workers_for_parallelism(0), 1);
    assert_eq!(prepare_build_workers_for_parallelism(1), 1);
    assert_eq!(prepare_build_workers_for_parallelism(4), 4);
    assert_eq!(
        prepare_build_workers_for_parallelism(MAX_PREPARE_BUILD_WORKERS),
        MAX_PREPARE_BUILD_WORKERS
    );
    assert_eq!(
        prepare_build_workers_for_parallelism(MAX_PREPARE_BUILD_WORKERS + 24),
        MAX_PREPARE_BUILD_WORKERS
    );
    let batch_workers = prepare_build_workers();
    assert!(
        (1..=MAX_PREPARE_BUILD_WORKERS).contains(&batch_workers),
        "batch_workers={batch_workers}"
    );
}

#[tokio::test]
async fn ensure_graph_ready_auto_builds_process_free_and_recaptures_content_edits() {
    let (_temp, ws, artifacts, units_path) = explicit_unit_inputs_fixture();
    let runtime = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        BuildInputPolicy::UnitInputs(Some(units_path)),
    )
    .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let store = runtime.workspace_graph_store(&admitted).unwrap();

    // Process-wide guards cover the Tokio `spawn_blocking` build thread and Rayon workers.
    let store_guard = rmc_graph_store::fingerprint::deny_processes_globally_for_test();
    let planner_guard = rmc_graph_build::native::deny_processes_globally_for_test();

    // 1. Cold build runs process-free and downgrades to Shared with no gap.
    let first = runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .expect("cold ensure_graph_ready");
    let first_graph_id = match first {
        EnsureGraphReady::Ready {
            guard, auto_built, ..
        } => {
            assert!(auto_built, "cold build must publish snapshot");
            assert!(!guard.is_exclusive(), "returned guard must be Shared");
            let id = rmc_graph_store::open_current(&store)
                .unwrap()
                .expect("snapshot published")
                .graph_id()
                .to_string();
            drop(guard);
            id
        }
        _ => panic!("expected Ready(auto_built=true)"),
    };

    // Interactive auto-build must preserve the default multi-worker batch count
    // instead of resetting persisted workers back to `1` or leaking `1..=4`.
    assert_eq!(
        runtime.build_options_for(&admitted).unwrap().workers,
        prepare_build_workers(),
        "interactive auto-build must preserve default multi-worker batch count"
    );

    // 2. Warm repeat stays on Shared fast path without rebuilding.
    let second = runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .expect("warm ensure_graph_ready");
    assert!(matches!(
        second,
        EnsureGraphReady::Ready {
            auto_built: false,
            ..
        }
    ));
    drop(second);

    // Explicitly persisted batch workers must survive a subsequent auto-build intact.
    let mut explicit_batch = runtime.build_options_for(&admitted).unwrap();
    explicit_batch.workers = 3;
    runtime.set_build_options(&admitted, explicit_batch);

    // 3. Content edit to existing file recaptures process-free and publishes fresh snapshot.
    std::fs::write(ws.join("src/lib.rs"), "pub fn value() -> u32 { 2 }\n").unwrap();
    let third = runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .expect("recaptured ensure_graph_ready");
    match third {
        EnsureGraphReady::Ready {
            guard, auto_built, ..
        } => {
            assert!(auto_built, "stale content edit must auto-rebuild");
            let id = rmc_graph_store::open_current(&store)
                .unwrap()
                .expect("snapshot published")
                .graph_id()
                .to_string();
            assert_ne!(id, first_graph_id);
            drop(guard);
        }
        _ => panic!("expected Ready(auto_built=true) after content edit"),
    }
    assert_eq!(
        runtime.build_options_for(&admitted).unwrap().workers,
        3,
        "subsequent auto-build must preserve previously stored batch workers"
    );

    assert_eq!(store_guard.attempts(), 0, "store spawned a subprocess");
    assert_eq!(planner_guard.attempts(), 0, "planner spawned a subprocess");
}

#[tokio::test]
async fn ensure_graph_ready_returns_setup_required_on_missing_or_changed_unit_inputs() {
    // 1. Missing unit inputs returns SetupRequired naming rmc-input-capture with 0 subprocesses.
    let (_temp_missing, ws_missing, artifacts_missing, _) = explicit_unit_inputs_fixture();
    let unconfigured = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts_missing).unwrap(),
        BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let admitted_missing = unconfigured.admit_workspace(&ws_missing).unwrap();
    let store_guard = rmc_graph_store::fingerprint::deny_processes_globally_for_test();
    let planner_guard = rmc_graph_build::native::deny_processes_globally_for_test();
    match unconfigured
        .ensure_graph_ready(&admitted_missing, &ws_missing, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::SetupRequired { setup, .. } => {
            assert_eq!(setup.reason, SetupReason::MissingInputs);
            assert!(setup.capture_command().contains("rmc-input-capture"));
        }
        _ => panic!("expected SetupRequired(MissingInputs)"),
    }
    assert_eq!(store_guard.attempts(), 0);
    assert_eq!(planner_guard.attempts(), 0);

    // 2. Structural change (new undeclared module file) returns SetupRequired(SourcesChanged).
    let (_temp_changed, ws_changed, artifacts_changed, units_changed) =
        explicit_unit_inputs_fixture();
    let configured = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts_changed).unwrap(),
        BuildInputPolicy::UnitInputs(Some(units_changed)),
    )
    .unwrap();
    let admitted_changed = configured.admit_workspace(&ws_changed).unwrap();
    std::fs::write(
        ws_changed.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\npub mod added;\n",
    )
    .unwrap();
    std::fs::write(ws_changed.join("src/added.rs"), "pub fn extra() {}\n").unwrap();
    match configured
        .ensure_graph_ready(&admitted_changed, &ws_changed, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::SetupRequired { setup, .. } => {
            assert!(
                matches!(setup.reason, SetupReason::SourcesChanged(_)),
                "expected SourcesChanged, got {:?}",
                setup.reason
            );
            assert!(setup.capture_command().contains("rmc-input-capture"));
        }
        _ => panic!("expected SetupRequired(SourcesChanged) on undeclared module file"),
    }
}

#[tokio::test]
async fn ensure_graph_ready_refuses_pending_artifact_journal_without_publishing() {
    let (_temp, ws, artifacts, units_path) = explicit_unit_inputs_fixture();
    let runtime = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        BuildInputPolicy::UnitInputs(Some(units_path)),
    )
    .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let store = runtime.workspace_graph_store(&admitted).unwrap();

    // Plant an unrecovered `.rmc-journal` directory for this workspace identity.
    let journal_dir = artifacts.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        admitted.identity().device(),
        admitted.identity().inode()
    ));
    std::fs::create_dir_all(&journal_dir).unwrap();
    std::fs::write(journal_dir.join("journal"), "rmc-journal v3\n").unwrap();

    match runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::RecoveryRequired { message, .. } => {
            assert!(message.contains("recovery"), "{message}");
        }
        _ => panic!("pending .rmc-journal must refuse auto-build with RecoveryRequired"),
    }
    assert!(
        rmc_graph_store::open_current(&store).unwrap().is_none(),
        "must never publish a graph snapshot over an unrecovered journal"
    );
}

/// On-point slice 2 (changed on purpose; it was `..._aborts_on_interactive_timeout_without_publishing`,
/// which pinned the thrown-away build and the timeout cached for good): the wait of a call ends,
/// the build does not. It runs on with the batch budget and publishes, and nothing of the timeout
/// is remembered.
#[tokio::test]
async fn ensure_graph_ready_keeps_a_timed_out_build_running_and_publishes_it() {
    let (_temp, ws, artifacts, units_path) = explicit_unit_inputs_fixture();
    let runtime = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        BuildInputPolicy::UnitInputs(Some(units_path)),
    )
    .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let store = runtime.workspace_graph_store(&admitted).unwrap();

    let tiny_limits = rmc_graph_build::limits::NativeLimits {
        max_elapsed: std::time::Duration::from_nanos(1),
        ..rmc_graph_build::limits::DEFAULT_NATIVE_LIMITS
    };
    match runtime
        .ensure_graph_ready_with_custom_limits(
            runtime.workspace_locks(),
            &admitted,
            &ws,
            false,
            None,
            tiny_limits,
        )
        .await
        .unwrap()
    {
        EnsureGraphReady::TimedOut { message, .. } => {
            assert!(message.contains(AUTO_BUILD_TIMEOUT_ENV), "{message}");
            assert!(
                message.contains("workspace(action=\"prepare\")"),
                "{message}"
            );
            assert!(message.contains("background"), "{message}");
        }
        // The build may beat a 1 ns wait.
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!("expected TimedOut on an expired wait, got {other:?}"),
    }
    // The build was not thrown away: it publishes, and no failure is remembered.
    assert!(
        runtime
            .wait_for_background_build(&admitted, std::time::Duration::from_secs(60))
            .await
    );
    assert!(
        rmc_graph_store::open_current(&store).unwrap().is_some(),
        "the timed-out build published its snapshot"
    );
    assert!(!runtime.has_auto_build_failure(&admitted));
    match runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::Ready {
            guard,
            auto_built: false,
            ..
        } => assert!(
            !guard.is_exclusive(),
            "a fresh snapshot stays on the Shared path"
        ),
        other => panic!("expected the published snapshot, got {other:?}"),
    }

    // A source change after it builds again.
    std::fs::write(ws.join("src/lib.rs"), "pub fn value() -> u32 { 42 }\n").unwrap();
    match runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!("expected Ready(auto_built=true) after source change, got {other:?}"),
    }

    // An explicit `clear` cancels a running build; the next call builds again and publishes.
    let (_temp2, ws2, artifacts2, units2) = explicit_unit_inputs_fixture();
    let runtime2 = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts2).unwrap(),
        BuildInputPolicy::UnitInputs(Some(units2)),
    )
    .unwrap();
    let admitted2 = runtime2.admit_workspace(&ws2).unwrap();
    let store2 = runtime2.workspace_graph_store(&admitted2).unwrap();
    let _ = runtime2
        .ensure_graph_ready_with_custom_limits(
            runtime2.workspace_locks(),
            &admitted2,
            &ws2,
            false,
            None,
            tiny_limits,
        )
        .await
        .unwrap();
    runtime2
        .clear(RuntimeClearRequest {
            scope: RuntimeClearScope::Workspace,
            workspace: Some(ws2.clone()),
        })
        .await
        .unwrap();
    assert!(runtime2.running_background_build(&admitted2).is_none());
    assert!(matches!(
        runtime2
            .ensure_graph_ready(&admitted2, &ws2, false, None)
            .await
            .unwrap(),
        EnsureGraphReady::Ready { .. }
    ));
    assert!(rmc_graph_store::open_current(&store2).unwrap().is_some());
}

#[tokio::test]
async fn ensure_graph_ready_remembers_build_failed_expires_after_ttl_and_protects_mid_build_edits()
{
    // Part A: deterministic non-Deadline BuildFailed is remembered on the Shared fast path,
    // then self-heals automatically once the transient BuildFailed TTL elapses.
    let (_temp, ws, artifacts, units_path) = explicit_unit_inputs_fixture();
    let runtime = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        BuildInputPolicy::UnitInputs(Some(units_path)),
    )
    .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let store = runtime.workspace_graph_store(&admitted).unwrap();

    let failing_limits = rmc_graph_build::limits::NativeLimits {
        max_source_bytes: 1,
        ..rmc_graph_build::limits::DEFAULT_NATIVE_LIMITS
    };
    match runtime
        .ensure_graph_ready_with_custom_limits(
            runtime.workspace_locks(),
            &admitted,
            &ws,
            false,
            None,
            failing_limits,
        )
        .await
        .unwrap()
    {
        EnsureGraphReady::BuildFailed { .. } => {}
        other => panic!("expected BuildFailed on non-Deadline budget failure, got {other:?}"),
    }
    assert!(
        rmc_graph_store::open_current(&store).unwrap().is_none(),
        "failed auto-build must not publish a snapshot"
    );

    // Unchanged workspace short-circuits on Shared fast path with remembered BuildFailed.
    match runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::BuildFailed { guard, .. } => {
            assert!(
                !guard.is_exclusive(),
                "remembered BuildFailed must return a Shared guard without rebuilding"
            );
        }
        other => panic!("expected remembered BuildFailed on unchanged workspace, got {other:?}"),
    }
    assert!(rmc_graph_store::open_current(&store).unwrap().is_none());

    // Once the transient BuildFailed TTL expires, an unchanged workspace retries and succeeds.
    runtime.expire_auto_build_failure_for_test(&admitted);
    match runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => {
            panic!("expected Ready(auto_built=true) after BuildFailed TTL expiry, got {other:?}")
        }
    }

    // Part B: failure memory is keyed by the pre-build fingerprint, so a source edit arriving
    // while a build is failing never marks the new workspace state as failed.
    let (_temp2, ws2, artifacts2, units2) = explicit_unit_inputs_fixture();
    let runtime2 = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts2).unwrap(),
        BuildInputPolicy::UnitInputs(Some(units2)),
    )
    .unwrap();
    let admitted2 = runtime2.admit_workspace(&ws2).unwrap();
    let ws2_edit_path = ws2.join("src/lib.rs");
    super::before_auto_build_hooks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            admitted2.identity(),
            Box::new(move || {
                std::fs::write(&ws2_edit_path, "pub fn value() -> u32 { 99 }\n")
                    .expect("mid-build source edit");
            }),
        );
    match runtime2
        .ensure_graph_ready_with_custom_limits(
            runtime2.workspace_locks(),
            &admitted2,
            &ws2,
            false,
            None,
            failing_limits,
        )
        .await
        .unwrap()
    {
        EnsureGraphReady::BuildFailed { .. } => {}
        other => panic!("expected BuildFailed during mid-build edit test, got {other:?}"),
    }
    // Without touching files again or clearing failure memory, the next read must detect that
    // disk changed since the pre-build fingerprint and auto-build the edited state cleanly.
    match runtime2
        .ensure_graph_ready(&admitted2, &ws2, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::Ready {
            auto_built: true, ..
        } => {}
        other => panic!(
            "mid-build source edit must not be suppressed by pre-build failure fingerprint, got {other:?}"
        ),
    }
}

#[tokio::test]
async fn superseded_schema_probes_missing_and_surfaces_static_plan_refusal() {
    use super::{SnapshotProbe, probe_snapshot_freshness};
    let (_temp, ws, artifacts, _) = explicit_unit_inputs_fixture();
    let toml = "[package]\nname=\"s\"\nversion=\"0.1.0\"\nedition=\"2021\"\n";
    let lock = "version = 4\n\n[[package]]\nname = \"s\"\nversion = \"0.1.0\"\n";
    let tc = "[toolchain]\nchannel = \"nightly\"\n";
    std::fs::write(ws.join("Cargo.toml"), toml).unwrap();
    std::fs::write(ws.join("Cargo.lock"), lock).unwrap();
    std::fs::write(ws.join("rust-toolchain.toml"), tc).unwrap();
    let art = rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap();
    let policy = BuildInputPolicy::UnitInputs(None);
    let runtime = RuntimeState::standalone_with_input_policy(art, policy).unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let store = runtime.workspace_graph_store(&admitted).unwrap();
    let graph_id = rmc_graph_store::test_seed_legacy_v20_snapshot(&store).unwrap();
    let probe = || probe_snapshot_freshness(&runtime, &admitted, None).0;
    assert!(matches!(probe(), SnapshotProbe::Missing));
    let ready = runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap();
    assert!(
        matches!(ready, EnsureGraphReady::SetupRequired { ref setup, .. } if setup.to_string().contains("nightly")),
        "{ready:?}"
    );
    let manifest_path = artifacts.join(store.manifest(&graph_id).unwrap().to_path_buf());
    std::fs::write(manifest_path, r#"{"schema_version":999}"#).unwrap();
    assert!(matches!(probe(), SnapshotProbe::Unreadable));
}

#[tokio::test]
async fn ensure_graph_ready_carries_verified_probe_and_lazy_bm25_observation() {
    use crate::readiness::{
        Bm25State, ReadinessEvidence, SessionSource, SnapshotRead, assess_bm25_state,
    };

    let (_temp, ws, artifacts, inputs) = explicit_unit_inputs_fixture();
    let art = rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap();
    let runtime =
        RuntimeState::standalone_with_input_policy(art, BuildInputPolicy::UnitInputs(Some(inputs)))
            .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();

    // First call builds CURRENT; second call hits the fresh fast path and carries VerifiedSnapshotProbe.
    let first = runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap();
    assert!(matches!(
        first,
        EnsureGraphReady::Ready {
            auto_built: true,
            ..
        }
    ));
    drop(first);

    let (guard, verified) = match runtime
        .ensure_graph_ready(&admitted, &ws, false, None)
        .await
        .unwrap()
    {
        EnsureGraphReady::Ready {
            guard,
            auto_built: false,
            verified,
        } => (guard, verified),
        other => panic!("expected warm fresh Ready, got {other:?}"),
    };
    assert!(
        verified.is_some(),
        "warm fresh Ready must carry verified probe"
    );

    let before = rmc_graph_store::store_read_counts();
    let evidence = ReadinessEvidence::observe_with_probe(
        &runtime,
        &guard,
        SessionSource::Observe,
        None,
        verified,
    )
    .unwrap();
    let read = SnapshotRead::new(&guard, evidence).unwrap();
    let readiness = read.assess_without_embeddings();
    let after = rmc_graph_store::store_read_counts();
    assert_eq!(
        after - before,
        rmc_graph_store::StoreReadCounts {
            opens: 0,
            fingerprints: 0
        },
        "verified probe carry-through must perform 0 duplicate opens and 0 duplicate fingerprints"
    );
    assert!(readiness.is_fresh(), "{:?}", readiness.diagnostics);
    assert!(!read.evidence().has_bm25_observation());
    assert_eq!(assess_bm25_state(read.evidence()), Bm25State::Missing);

    // Lazily observing BM25 under the same guard populates the OnceLock cleanly.
    let paths = rmc_runtime_context::project_paths::ProjectPaths::from_workspace_bm25(
        guard.workspace_root(),
    );
    read.ensure_bm25_observed(&runtime, &paths).unwrap();
    assert!(read.evidence().has_bm25_observation());
    drop(read);
    drop(guard);

    // [HIGH-2] Probe created under an exclusive guard is accepted across atomic downgrade(),
    // while a probe from a prior dropped acquisition is rejected on a re-acquired guard.
    let exclusive = runtime
        .workspace_locks()
        .lock_exclusive_root(&admitted, &ws)
        .await;
    let (_, ex_verified) =
        super::probe_snapshot_freshness(&runtime, &admitted, Some(exclusive.acquisition_id()));
    let downgraded = exclusive.downgrade();
    let before = rmc_graph_store::store_read_counts();
    let ev = ReadinessEvidence::observe_with_probe(
        &runtime,
        &downgraded,
        SessionSource::Observe,
        None,
        ex_verified,
    )
    .unwrap();
    let _ = crate::readiness::assess_without_embeddings(&ev);
    assert_eq!(
        rmc_graph_store::store_read_counts() - before,
        rmc_graph_store::StoreReadCounts {
            opens: 0,
            fingerprints: 0
        },
        "atomic downgrade must preserve acquisition_id and accept VerifiedSnapshotProbe"
    );
    let (_, stale_probe) =
        super::probe_snapshot_freshness(&runtime, &admitted, Some(downgraded.acquisition_id()));
    drop(ev);
    drop(downgraded);

    let reacquired = runtime
        .workspace_locks()
        .lock_shared_root(&admitted, &ws)
        .await;
    let before = rmc_graph_store::store_read_counts();
    let ev = ReadinessEvidence::observe_with_probe(
        &runtime,
        &reacquired,
        SessionSource::Observe,
        None,
        stale_probe,
    )
    .unwrap();
    let _ = crate::readiness::assess_without_embeddings(&ev);
    assert_eq!(
        rmc_graph_store::store_read_counts() - before,
        rmc_graph_store::StoreReadCounts {
            opens: 1,
            fingerprints: 1
        },
        "drop + re-acquire must reject a stale VerifiedSnapshotProbe and re-observe"
    );
}
