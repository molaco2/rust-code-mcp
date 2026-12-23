use super::*;
use crate::workspace::workspace;
use rmc_tools_params_request::{
    WorkspaceAction, WorkspaceParams, WorkspaceResetScope, WorkspaceStatusView,
};
use rmcp::model::CallToolResult;

fn empty_tool_surface(_include_details: bool) -> Result<RuntimeToolSurfaceStatus, rmcp::ErrorData> {
    Ok(RuntimeToolSurfaceStatus::new(
        String::new(),
        Vec::new(),
        Vec::new(),
    ))
}

fn tool_surface_with_schema(
    _include_details: bool,
) -> Result<RuntimeToolSurfaceStatus, rmcp::ErrorData> {
    let tools = [
        "build_codemap",
        "discover",
        "observe",
        "tool_schema",
        "workspace",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    Ok(RuntimeToolSurfaceStatus::new(
        "canonical instructions".to_string(),
        tools,
        vec![RuntimeToolSurfaceEntry {
            name: "observe".to_string(),
            readiness: "ready".to_string(),
            registered: true,
            implemented: true,
            description: "observe description".to_string(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {"request": {"type": "object"}}
            })),
        }],
    ))
}

fn result_json(result: CallToolResult) -> Value {
    let text = result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.clone())
        .expect("runtime result text");
    serde_json::from_str(&text).expect("runtime result body is JSON")
}

#[tokio::test]
async fn workspace_reset_scope_workspace_requires_workspace_param() {
    let runtime = crate::test_support::test_runtime();

    let error = workspace(
        WorkspaceParams(WorkspaceAction::Reset {
            workspace: None,
            scope: Some(WorkspaceResetScope::Workspace),
        }),
        &runtime,
        empty_tool_surface,
    )
    .await
    .expect_err("workspace scope should require workspace");

    assert!(error.to_string().contains("workspace is required"));
}

#[tokio::test]
async fn workspace_status_includes_default_enforcement_for_existing_workspace_without_config() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir(&ws).unwrap();

    let runtime = crate::test_support::test_runtime();
    let result = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: Some(ws.display().to_string()),
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }),
        &runtime,
        empty_tool_surface,
    )
    .await
    .expect("existing workspace with no config should report defaults");
    let json = result_json(result);
    let enforcement = &json["enforcement"];

    assert_eq!(enforcement["compile_required"], false);
    assert_eq!(enforcement["test_required"], false);
    assert!(enforcement["quality_advisory"]["max_cascade"].is_null());
    assert!(enforcement["quality_advisory"]["max_visibility_deltas"].is_null());
    assert!(enforcement["quality_hard"]["max_cascade"].is_null());
    assert!(enforcement["quality_hard"]["max_complexity_deltas"].is_null());
    assert_eq!(enforcement["allowlist_entry_count"], 0);
}

#[tokio::test]
async fn workspace_status_reflects_workspace_enforcement_config() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir(&ws).unwrap();
    std::fs::write(
        ws.join("rmc.toml"),
        r#"
[enforcement]
compile_required = true
test_required = true

[[enforcement.allowlist]]
origin = "visibility"
boundary = "crate::legacy"
prefix = true

[enforcement.quality.advisory]
max_visibility_deltas = 2

[enforcement.quality.hard]
max_cascade = "module_tree"
"#,
    )
    .unwrap();

    let runtime = crate::test_support::test_runtime();
    let result = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: Some(ws.display().to_string()),
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }),
        &runtime,
        empty_tool_surface,
    )
    .await
    .expect("configured workspace should report policy");
    let json = result_json(result);
    let enforcement = &json["enforcement"];

    assert_eq!(enforcement["compile_required"], true);
    assert_eq!(enforcement["test_required"], true);
    assert_eq!(enforcement["quality_advisory"]["max_visibility_deltas"], 2);
    assert_eq!(enforcement["quality_hard"]["max_cascade"], "module_tree");
    assert_eq!(enforcement["allowlist_entry_count"], 1);
}

#[tokio::test]
async fn workspace_status_rejects_nonexistent_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let missing_workspace = temp.path().join("missing-workspace");

    let runtime = crate::test_support::test_runtime();
    let error = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: Some(missing_workspace.display().to_string()),
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }),
        &runtime,
        empty_tool_surface,
    )
    .await
    .expect_err("nonexistent workspace should be rejected");

    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(
        error.message.as_ref().contains("root_unavailable"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn workspace_status_without_workspace_omits_freshness_and_fits_budget() {
    let runtime = crate::test_support::test_runtime();
    let result = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: None,
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }),
        &runtime,
        empty_tool_surface,
    )
    .await
    .expect("global status should succeed");
    let json = result_json(result);

    assert!(
        json.get("workspace_freshness").is_none(),
        "no workspace named → per-workspace section omitted: {json}"
    );
    assert!(
        json.get("enforcement").is_none(),
        "no workspace named → enforcement section omitted: {json}"
    );
    assert!(json["sync"].is_object(), "{json}");
    assert!(json["edit_sessions"].is_object(), "{json}");
    assert!(json["process"].is_object(), "{json}");
    assert!(json["health"].is_object(), "{json}");
    assert!(
        json.get("verification").is_none(),
        "removed readiness remained: {json}"
    );
    assert_eq!(
        json["metadata"]["schema_version"],
        RUNTIME_STATUS_RESPONSE_VERSION
    );
    assert_eq!(
        json["metadata"]["tool_schema_version"],
        TOOL_SCHEMA_RESPONSE_VERSION
    );
    assert_eq!(
        json["metadata"]["canonical_action_surface_version"],
        CANONICAL_ACTION_SURFACE_VERSION
    );
    assert_eq!(
        json["metadata"]["canonical_envelope_version"],
        CANONICAL_ENVELOPE_VERSION
    );
    assert!(json["tool_surface"].get("agent_tools").is_none(), "{json}");
    assert!(!json.to_string().contains("input_schema"), "{json}");
    assert!(
        serde_json::to_vec(&json).unwrap().len() <= RUNTIME_STATUS_COMPACT_BYTE_BUDGET,
        "ordinary standalone compact status exceeded its declared byte budget"
    );
}

#[tokio::test]
async fn workspace_status_full_retains_inventory_descriptions_and_schemas() {
    let runtime = crate::test_support::test_runtime();
    let result = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: None,
            view: WorkspaceStatusView::Full,
            embedding_profile: None,
        }),
        &runtime,
        tool_surface_with_schema,
    )
    .await
    .expect("full status should succeed");
    let json = result_json(result);

    assert_eq!(
        json["tool_surface"]["instructions"],
        "canonical instructions"
    );
    assert_eq!(json["tool_surface"]["agent_tools"][0]["name"], "observe");
    assert_eq!(
        json["tool_surface"]["agent_tools"][0]["description"],
        "observe description"
    );
    assert!(
        json["tool_surface"]["agent_tools"][0]["input_schema"].is_object(),
        "{json}"
    );
}

#[tokio::test]
async fn workspace_status_with_workspace_reports_pending_freshness_and_health() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir(&ws).unwrap();

    let runtime = crate::test_support::test_runtime();
    runtime.edit_sessions().mark_pending(&ws);

    let result = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: Some(ws.display().to_string()),
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }),
        &runtime,
        empty_tool_surface,
    )
    .await
    .expect("status should succeed");
    let json = result_json(result);

    let canonical = std::fs::canonicalize(&ws).unwrap().display().to_string();
    assert_eq!(json["workspace"], canonical);
    let freshness = &json["workspace_freshness"];
    assert!(freshness.is_object(), "{json}");
    assert_eq!(freshness["has_pending_edits"], true);
    assert_eq!(freshness["read_freshness"], "pending_or_interrupted");
    assert!(freshness.get("has_warm_session").is_none());
    assert!(freshness["read_caveat"].is_string(), "{json}");
    assert_eq!(freshness["workspace"], canonical);
    assert_eq!(json["health"]["embedding_profile"], "local-cpu-small");
    assert_eq!(json["health"]["snapshot_state"], "missing");
    assert!(json["sync"].is_object());
}

#[tokio::test]
async fn workspace_status_clean_workspace_omits_external_dirty_summary() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir(&ws).unwrap();

    let runtime = crate::test_support::test_runtime();
    let result = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: Some(ws.display().to_string()),
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }),
        &runtime,
        empty_tool_surface,
    )
    .await
    .expect("status should succeed");
    let json = result_json(result);

    let freshness = &json["workspace_freshness"];
    assert_eq!(freshness["externally_dirty"], false);
    assert!(freshness.get("externally_dirty_files").is_none(), "{json}");
    assert!(
        freshness.get("externally_dirty_file_count").is_none(),
        "{json}"
    );
    assert!(
        freshness.get("externally_dirty_files_cap").is_none(),
        "{json}"
    );
    assert!(
        freshness.get("externally_dirty_files_truncated").is_none(),
        "{json}"
    );
    assert!(
        freshness.get("external_edit_remediation").is_none(),
        "{json}"
    );
    assert!(freshness.get("recovery").is_none(), "{json}");
    assert_eq!(json["edit_sessions"]["pending_count"], 0, "{json}");
    assert!(json["edit_sessions"].get("pending").is_none(), "{json}");
    assert!(
        json["edit_sessions"].get("pending_workspaces").is_none(),
        "{json}"
    );
}

#[tokio::test]
async fn workspace_status_compact_distinguishes_total_tools_canonical_verbs_and_mode() {
    let runtime = crate::test_support::test_runtime();
    let result = workspace(
        WorkspaceParams(WorkspaceAction::Status {
            workspace: None,
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }),
        &runtime,
        tool_surface_with_schema,
    )
    .await
    .expect("compact status should succeed");
    let json = result_json(result);

    let surface = &json["tool_surface"];
    assert_eq!(surface["total_registered_tools"], 5, "{json}");
    assert_eq!(surface["canonical_verb_count"], 1, "{json}");
    assert_eq!(surface["canonical_verbs"], serde_json::json!(["observe"]));
    assert_eq!(surface["write_tools_enabled"], cfg!(feature = "rust-edit"));
    assert_eq!(
        surface["mode"],
        if cfg!(feature = "rust-edit") {
            "read_write"
        } else {
            "read_only"
        }
    );
}
