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

#[tokio::test]
async fn workspace_prepare_and_status_reject_unknown_profile_before_graph_build()
-> anyhow::Result<()> {
    use rmc_tools_lifecycle::params::WorkspaceParams;
    use rmc_tools_lifecycle::runtime::RuntimeToolSurfaceStatus as Surf;
    use rmc_tools_lifecycle::workspace::workspace as run_workspace;
    use rmcp::model::ErrorCode;
    use serde_json::{Value, json};

    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let (ws_path, art_path) = (base.join("ws"), base.join("art"));
    std::fs::create_dir_all(ws_path.join("src"))?;
    std::fs::create_dir(&art_path)?;
    let manifest = "[package]\nname=\"m2\"\nversion=\"0.0.0\"\nedition=\"2021\"\n";
    std::fs::write(ws_path.join("Cargo.toml"), manifest)?;
    std::fs::write(ws_path.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n")?;
    let runtime = RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&art_path)?)?;
    let ws = ws_path.display().to_string();
    let call = |raw: Value| {
        let params: WorkspaceParams = serde_json::from_value(raw).unwrap();
        run_workspace(params, &runtime, |_| {
            Ok(Surf::new(String::new(), Vec::new(), Vec::new()))
        })
    };

    let st = call(json!({"action": "status", "embedding_profile": "bad"}))
        .await
        .unwrap_err();
    assert_eq!(st.code, ErrorCode::INVALID_PARAMS);
    for (tgt, emb) in [("hypergraph", false), ("hypergraph", true), ("all", false)] {
        let req = json!({"action": "prepare", "workspace": ws, "target": tgt, "embed_items": emb, "embedding_profile": "bad"});
        assert_eq!(call(req).await.unwrap_err().code, ErrorCode::INVALID_PARAMS);
    }
    let store = runtime.workspace_graph_store(&WorkspaceRoot::open(&ws_path)?.handle())?;
    assert!(rmc_graph_store::current_graph_id(&store)?.is_none());

    let bm25_req =
        json!({"action": "prepare", "workspace": ws, "target": "bm25", "embedding_profile": "bad"});
    let bm25 = call(bm25_req).await?;
    let body: Value = serde_json::from_str(&bm25.content[0].as_text().unwrap().text)?;
    assert_eq!(body["bm25"]["ignored_params"], json!(["embedding_profile"]));
    Ok(())
}
