use super::*;
use crate::edit::act_edit;
use crate::edit_params::{ActEditParams, ActRecoverParams};

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, RuntimeState) {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/recovery-tool-tests");
    std::fs::create_dir_all(&target).unwrap();
    let directory = tempfile::tempdir_in(target).unwrap();
    let workspace = directory.path().join("workspace");
    let artifacts = directory.path().join("artifacts");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&artifacts).unwrap();
    std::fs::write(workspace.join("lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    let runtime =
        RuntimeState::standalone(rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap())
            .unwrap();
    (directory, workspace, runtime)
}

fn json(result: CallToolResult) -> Value {
    assert!(!result.is_error.unwrap_or(false));
    serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap()
}

#[test]
fn recovery_request_accepts_only_workspace_and_recover_action() {
    let schema = serde_json::to_value(schemars::schema_for!(ActRecoverParams)).unwrap();
    assert_eq!(schema["additionalProperties"], false);
    let required = schema["required"].as_array().unwrap();
    assert_eq!(required.len(), 2);
    assert!(required.contains(&serde_json::json!("workspace")));
    assert!(required.contains(&serde_json::json!("action")));
    assert_eq!(schema["properties"].as_object().unwrap().len(), 2);

    serde_json::from_value::<ActEditParams>(serde_json::json!({
        "workspace": "/workspace",
        "action": "recover"
    }))
    .unwrap();
    for field in ["op", "token", "force"] {
        let mut request = serde_json::json!({
            "workspace": "/workspace",
            "action": "recover"
        });
        request[field] = serde_json::json!({});
        assert!(serde_json::from_value::<ActEditParams>(request).is_err());
    }
    assert!(
        serde_json::from_value::<ActEditParams>(serde_json::json!({"action": "recover"})).is_err()
    );
}

#[tokio::test]
async fn recovery_tool_noop_reports_no_edit_and_no_graph_rebuild() {
    let (_directory, workspace, runtime) = fixture();
    let result = act_edit(
        &runtime,
        ActEditParams::recover(workspace.display().to_string()),
    )
    .await
    .unwrap();
    let result = json(result);
    assert_eq!(result["outcome"], "clean");
    assert_eq!(result["source_state"], "unchanged");
    assert_eq!(result["edit_applied"], false);
    assert_eq!(result["graph_refreshed"], false);
    assert!(result["graph_refresh_required"].is_boolean());
    assert!(result.get("policy").is_none());
    assert_eq!(
        std::fs::read_to_string(workspace.join("lib.rs")).unwrap(),
        "pub fn value() -> u32 { 1 }\n"
    );
}

#[test]
fn pending_recovery_guidance_names_native_act_recover() {
    let (_directory, workspace, runtime) = fixture();
    let result = workspace_operation_refusal(
        &runtime,
        &workspace.display().to_string(),
        &anyhow::Error::new(rmc_runtime::WorkspaceRecoveryRequired),
    )
    .unwrap();
    assert_eq!(result["outcome"], "refused");
    assert_eq!(result["code"], "recovery_required");
    assert_eq!(result["source_state"], "unchanged");
    assert_eq!(result["edit_applied"], false);
    assert_eq!(result["graph_refreshed"], false);
    assert!(result.get("policy").is_none());
    assert_eq!(
        result["setup_action"],
        serde_json::json!({
            "tool": "act",
            "arguments": {"workspace": workspace.display().to_string(), "action": "recover"},
        })
    );
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("act(action=\"recover\")")
    );
}

#[test]
fn writer_busy_result_is_typed_retryable_and_has_no_source_changes() {
    let (_directory, workspace, runtime) = fixture();
    let result = workspace_operation_refusal(
        &runtime,
        &workspace.display().to_string(),
        &anyhow::Error::new(rmc_runtime::WorkspaceSessionBusy),
    )
    .unwrap();
    assert_eq!(result["status"], "busy");
    assert_eq!(result["code"], "workspace_session_busy");
    assert_eq!(result["source_state"], "unchanged");
    assert_eq!(result["edit_applied"], false);
    assert_eq!(result["graph_refreshed"], false);
    assert_eq!(result["retryable"], true);
    assert!(
        workspace_operation_refusal(&runtime, "unused", &anyhow::anyhow!("unrelated failure"))
            .is_none()
    );
}
