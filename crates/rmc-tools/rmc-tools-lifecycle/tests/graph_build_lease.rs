// rmc-boundary: test-tooling
//! Legacy graph preparation must not resolve Cargo.lock while an edit writer owns the profile.

use std::path::Path;

use rmc_runtime::{RuntimeState, WORKSPACE_SESSION_BUSY, try_hold_workspace_edit_lease};
use rmc_tools_lifecycle::graph_core_build::build_hypergraph;
use rmc_tools_lifecycle::params::BuildHypergraphParams;
use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};

#[tokio::test]
async fn legacy_graph_build_refuses_writer_lease_before_cargo_resolution() -> anyhow::Result<()> {
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/graph-build-lease");
    std::fs::create_dir_all(&target)?;
    let directory = tempfile::tempdir_in(target)?;
    let workspace_path = directory.path().join("workspace");
    let artifact_path = directory.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifact_path)?;
    std::fs::write(
        workspace_path.join("Cargo.toml"),
        "[package]\nname=\"lease_fixture\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
    )?;
    let source = b"pub fn value() -> u32 { 1 }\n";
    std::fs::write(workspace_path.join("src/lib.rs"), source)?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let runtime = RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifact_path)?)?;
    let _held = try_hold_workspace_edit_lease(runtime.artifact_root(), &workspace)?;
    let result = build_hypergraph(
        BuildHypergraphParams {
            directory: workspace_path.display().to_string(),
            native_fact_scope: None,
            force_rebuild: Some(true),
            embed_items: Some(false),
            embedding_profile: None,
        },
        &runtime,
    )
    .await
    .expect("writer contention is a normal tool result");
    assert_ne!(result.is_error, Some(true));
    assert_eq!(result.content.len(), 1);
    let response: serde_json::Value = serde_json::from_str(
        &result.content[0]
            .as_text()
            .expect("structured result text")
            .text,
    )?;
    assert_eq!(response["status"], "busy");
    assert_eq!(response["code"], "workspace_session_busy");
    assert_eq!(response["source_state"], "unchanged");
    assert_eq!(
        response["workspace_root"],
        workspace_path.display().to_string()
    );
    assert_eq!(response["retryable"], true);
    assert_eq!(response["message"], WORKSPACE_SESSION_BUSY);
    assert!(!workspace_path.join("Cargo.lock").exists());
    assert_eq!(std::fs::read(workspace_path.join("src/lib.rs"))?, source);
    let store = runtime.workspace_graph_store(&workspace)?;
    assert!(rmc_graph_store::current_graph_id(&store)?.is_none());
    Ok(())
}
