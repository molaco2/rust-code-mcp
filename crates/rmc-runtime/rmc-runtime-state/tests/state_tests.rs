// rmc-boundary: legacy-cargo
use crate::state::test_support::*;
use crate::state::*;

#[test]
fn runtime_routes_one_host_artifact_root_to_graph_storage() {
    let temp = tempfile::tempdir().unwrap();
    let artifact_path = temp.path().join("artifacts-a");
    let isolated_artifact_path = temp.path().join("artifacts-b");
    let workspace_path = temp.path().join("workspace");
    std::fs::create_dir_all(&artifact_path).unwrap();
    std::fs::create_dir_all(&isolated_artifact_path).unwrap();
    std::fs::create_dir_all(&workspace_path).unwrap();
    let runtime =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifact_path).unwrap()).unwrap();
    let isolated =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&isolated_artifact_path).unwrap())
            .unwrap();
    let workspace = runtime.admit_workspace(&workspace_path).unwrap();
    let store = runtime.workspace_graph_store(&workspace).unwrap();
    let workspace_id = rmc_graph_model::NodeId::from_components(&["runtime-artifact-root"]);
    let model = rmc_graph_model::ExtractionModel {
        workspace_root: workspace_path.clone(),
        workspace_hash: rmc_graph_model::workspace_hash(&workspace_path),
        workspace_id,
        nodes: std::collections::BTreeMap::from([(workspace_id, workspace_node(workspace_id))]),
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: Vec::new(),
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    rmc_graph_store::persist_complete_synthetic_model(&store, "runtime-artifact-root", &model)
        .unwrap();
    let snapshot = rmc_graph_store::open_current(&store).unwrap().unwrap();
    assert_eq!(snapshot.fingerprint(), "runtime-artifact-root");
    let isolated_workspace = isolated.admit_workspace(&workspace_path).unwrap();
    let isolated_store = isolated.workspace_graph_store(&isolated_workspace).unwrap();
    assert!(
        rmc_graph_store::open_current(&isolated_store)
            .unwrap()
            .is_none()
    );
    assert!(!isolated_artifact_path.join("graphs").exists());

    drop(snapshot);
    drop(store);
    drop(runtime);
    let restarted =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifact_path).unwrap()).unwrap();
    let restarted_workspace = restarted.admit_workspace(&workspace_path).unwrap();
    let restarted_store = restarted
        .workspace_graph_store(&restarted_workspace)
        .unwrap();
    assert_eq!(
        rmc_graph_store::open_current(&restarted_store)
            .unwrap()
            .unwrap()
            .fingerprint(),
        "runtime-artifact-root"
    );
}

#[test]
fn enforcement_report_reflects_config() {
    // PR-20: the report faithfully projects a populated config — flags copied, quality caps
    // carried through, allowlist reduced to a count.
    let config = EnforcementConfig {
        compile_required: true,
        test_required: false,
        quality: rmc_config::config::QualityThresholds {
            advisory: QualityLimits {
                max_visibility_deltas: Some(3),
                ..QualityLimits::default()
            },
            hard: QualityLimits {
                max_cascade: Some("module_tree".to_string()),
                ..QualityLimits::default()
            },
        },
        body_preflight: rmc_config::config::BodyPreflightConfig::default(),
        allowlist: rmc_config::config::BoundaryAllowlist {
            entries: vec![
                rmc_config::config::BoundaryAllowlistEntry {
                    origin: None,
                    boundary: Some("src/legacy.rs".to_string()),
                    prefix: false,
                },
                rmc_config::config::BoundaryAllowlistEntry {
                    origin: Some("visibility".to_string()),
                    boundary: Some("crate::legacy::item".to_string()),
                    prefix: false,
                },
            ],
        },
    };

    let report = EnforcementReport::from_config(&config);

    assert!(report.compile_required);
    assert!(!report.test_required);
    assert_eq!(report.quality_advisory, config.quality.advisory);
    assert_eq!(report.quality_hard, config.quality.hard);
    assert_eq!(report.allowlist_entry_count, 2);
}

#[test]
fn runtime_status_has_no_host_rss_read() {
    let status = serde_json::to_value(current_process_status()).expect("serialize status");
    assert_eq!(status, serde_json::json!({"pid": std::process::id()}));
}
