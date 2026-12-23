use std::fs;

use rmc_tools_params_request::{
    DEFAULT_WORKSPACE_READ_MAX_BYTES, WorkspaceAction, WorkspaceEntryType, WorkspaceParams,
    WorkspacePrepareTarget, WorkspaceReadRange, WorkspaceResetScope, WorkspaceSearchMode,
    WorkspaceStatusView, WorkspaceUtf8Policy,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;

fn empty_surface(_include_details: bool) -> Result<RuntimeToolSurfaceStatus, McpError> {
    Ok(RuntimeToolSurfaceStatus::new(
        String::new(),
        Vec::new(),
        Vec::new(),
    ))
}

fn result_json(result: &CallToolResult) -> Value {
    let total_bytes: usize = result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.len()))
        .sum();
    let text = result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.as_str())
        .expect("text content");
    let json: Value = serde_json::from_str(text).expect("valid JSON response");
    assert_eq!(
        json["token_cost"].as_u64(),
        Some(total_bytes.div_ceil(4) as u64),
        "token_cost must equal ceil(total_text_bytes / 4) ({total_bytes} B): {json}"
    );
    json
}

fn explicit_unit_inputs_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(temp.path()).unwrap();
    let ws = base.join("ws");
    let artifacts = base.join("artifacts");
    let units_path = base.join("units.json");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir(&artifacts).unwrap();
    let source = "pub fn prepared_fn() -> u32 { 7 }\n";
    fs::write(ws.join("src/lib.rs"), source).unwrap();
    let source_hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    let inputs = json!({
        "schema": 1,
        "producer": {
            "producer": "workspace-prepare-fixture-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
        "units": [{
            "id": "prep-lib",
            "package_id": "prep-fixture@1",
            "package_name": "prep_fixture",
            "crate_name": "prep_fixture",
            "target_name": "prep_fixture",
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
            "sources": {"src/lib.rs": source_hash},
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
    fs::write(&units_path, serde_json::to_vec(&inputs).unwrap()).unwrap();
    (temp, ws, artifacts, units_path)
}

/// Exercises all 7 unified `workspace` actions (`files`, `read`, `search`, `instructions`,
/// `status`, `prepare`, `reset`) plus the 6 bug-fix contracts through the unified dispatcher.
#[tokio::test]
async fn unified_workspace_tool_covers_files_read_search_instructions_status_and_reset() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join("target/debug")).unwrap();
    fs::create_dir_all(ws.join(".skeleton")).unwrap();
    fs::write(ws.join("AGENTS.md"), "root instructions\n").unwrap();
    fs::write(ws.join("src/AGENTS.md"), "src instructions\n").unwrap();
    fs::write(ws.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(ws.join("target/debug/hidden.rs"), "hidden\n").unwrap();
    fs::write(ws.join(".skeleton/gen.rs"), "gen\n").unwrap();
    let canonical = fs::canonicalize(&ws).unwrap().display().to_string();
    let runtime = crate::test_support::test_runtime();

    // 1. files (compact default paths_block + opt-in full entries[]) + Bug #3 (excluded starting path)
    let run_ws = |payload: Value| {
        let runtime = &runtime;
        async move {
            let params: WorkspaceParams = serde_json::from_value(payload).expect("ws params");
            workspace(params, runtime, empty_surface)
                .await
                .expect("workspace action")
        }
    };
    let ws_str = ws.display().to_string();

    let files_result = run_ws(json!({
        "workspace": ws_str,
        "action": "files",
        "path": "src",
        "entry_type": "file",
        "extensions": ["rs"],
        "max_depth": 1,
        "limit": 50
    }))
    .await;
    assert_eq!(files_result.content.len(), 2);
    let files = result_json(&files_result);
    assert_eq!(files["total"], 1);
    assert_eq!(files["max_depth"], 1);
    assert_eq!(files["paths_block"], 1);
    assert!(
        files.get("entries").is_none() && files.get("workspace").is_none(),
        "{files}"
    );
    assert_eq!(
        files_result.content[1].as_text().unwrap().text,
        "src/lib.rs"
    );
    assert!(files.get("excluded_directories").is_none(), "{files}");

    let root_dirs_result = run_ws(json!({
        "workspace": ws_str,
        "action": "files",
        "entry_type": "directory",
        "max_depth": 1,
        "limit": 50
    }))
    .await;
    let root_dirs = result_json(&root_dirs_result);
    assert_eq!(root_dirs["total"], 1);
    assert_eq!(root_dirs["total_exact"], true);
    assert_eq!(root_dirs["paths_block"], 1);
    assert_eq!(root_dirs_result.content[1].as_text().unwrap().text, "src/");
    assert_eq!(
        root_dirs["excluded_directories"],
        json!([".skeleton", "target"])
    );

    let root_dirs_full = result_json(
        &run_ws(json!({
            "workspace": ws_str,
            "action": "files",
            "entry_type": "directory",
            "max_depth": 1,
            "view": "full"
        }))
        .await,
    );
    assert_eq!(root_dirs_full["entries"][0]["path"], "src");
    assert_eq!(root_dirs_full["entries"][0]["type"], "directory");

    for excluded in ["target", ".skeleton"] {
        let excluded_params: WorkspaceParams = serde_json::from_value(json!({
            "workspace": ws_str,
            "action": "files",
            "path": excluded,
            "limit": 50
        }))
        .expect("excluded files params");
        let excluded_err = workspace(excluded_params, &runtime, empty_surface)
            .await
            .expect_err("excluded starting path must fail");
        assert_eq!(
            excluded_err
                .data
                .as_ref()
                .and_then(|d| d.pointer("/error/kind"))
                .and_then(Value::as_str),
            Some("excluded_path")
        );
    }

    // 2. read (compact default + view=full opt-in + line numbers + raw opt-out + empty file)
    let read_result = run_ws(json!({
        "workspace": ws_str,
        "action": "read",
        "path": "src/lib.rs"
    }))
    .await;
    assert_eq!(read_result.content.len(), 2);
    let read = result_json(&read_result);
    assert_eq!(read["content_block"], 1);
    assert_eq!(read["total_lines"], 1);
    assert!(
        read.get("sha256").is_none()
            && read.get("workspace").is_none()
            && read.get("range_clamped_to_eof").is_none(),
        "{read}"
    );
    assert_eq!(
        read_result.content[1].as_text().unwrap().text,
        "// src/lib.rs:1-1\n1: pub fn answer() -> u32 { 42 }\n"
    );

    let read_full = result_json(
        &run_ws(json!({
            "workspace": ws_str,
            "action": "read",
            "path": "src/lib.rs",
            "view": "full"
        }))
        .await,
    );
    assert_eq!(read_full["max_bytes"], DEFAULT_WORKSPACE_READ_MAX_BYTES);
    assert_eq!(read_full["range_clamped_to_eof"], false);
    assert_eq!(read_full["hash_scope"], "returned_range");
    let raw_src = b"pub fn answer() -> u32 { 42 }\n";
    let expected_sha: String = Sha256::digest(raw_src)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(read_full["returned_bytes"], raw_src.len());
    assert_eq!(read_full["sha256"], expected_sha);

    let read_raw_result = run_ws(json!({
        "workspace": ws_str,
        "action": "read",
        "path": "src/lib.rs",
        "line_numbers": false,
        "view": "full"
    }))
    .await;
    let read_raw = result_json(&read_raw_result);
    assert_eq!(read_raw["line_numbers"], false);
    assert_eq!(read_raw["returned_bytes"], raw_src.len());
    assert_eq!(read_raw["sha256"], expected_sha);
    assert_eq!(
        read_raw_result.content[1].as_text().unwrap().text,
        "// src/lib.rs:1-1\npub fn answer() -> u32 { 42 }\n"
    );

    fs::write(ws.join("src/empty.rs"), "").unwrap();
    let empty_read_result = run_ws(json!({
        "workspace": ws_str,
        "action": "read",
        "path": "src/empty.rs"
    }))
    .await;
    assert_eq!(empty_read_result.content.len(), 1);
    let empty_read = result_json(&empty_read_result);
    assert_eq!(empty_read["content"], "");
    assert_eq!(empty_read["total_lines"], 0);
    assert!(empty_read.get("range_clamped_to_eof").is_none());
    fs::remove_file(ws.join("src/empty.rs")).unwrap();

    // 3. search
    let search = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Search {
                workspace: ws.display().to_string(),
                path: None,
                query: "answer".to_string(),
                mode: WorkspaceSearchMode::Literal,
                case_sensitive: true,
                extensions: vec!["rs".to_string()],
                path_contains: None,
                offset: 0,
                limit: 50,
                preview_bytes: 160,
                max_files: 100,
                max_total_bytes: 1024 * 1024,
                max_file_bytes: 1024 * 1024,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("search action"),
    );
    assert_eq!(search["returned"], 1);
    assert_eq!(search["matches"][0]["path"], "src/lib.rs");

    // 4. instructions + Bug #2 (optional target_path resolves root AGENTS.md)
    let root_instructions_result = workspace(
        WorkspaceParams(WorkspaceAction::Instructions {
            workspace: ws.display().to_string(),
            target_path: None,
        }),
        &runtime,
        empty_surface,
    )
    .await
    .expect("root instructions action");
    assert_eq!(root_instructions_result.content.len(), 2);
    let root_instructions = result_json(&root_instructions_result);
    assert_eq!(root_instructions["target_path"], "");
    assert_eq!(root_instructions["target_exists"], true);
    assert_eq!(root_instructions["target_type"], "directory");
    assert_eq!(root_instructions["effective_order"], json!(["AGENTS.md"]));
    assert_eq!(root_instructions["instructions"][0]["content_block"], 1);
    assert_eq!(
        root_instructions_result.content[1].as_text().unwrap().text,
        "// AGENTS.md\nroot instructions\n"
    );
    let nested_instructions_params: WorkspaceParams = serde_json::from_value(json!({
        "workspace": ws.display().to_string(),
        "action": "instructions",
        "target_path": "src/lib.rs"
    }))
    .expect("nested instructions params");
    let nested = workspace(nested_instructions_params, &runtime, empty_surface)
        .await
        .expect("nested instructions action");
    assert_eq!(nested.content.len(), 3);
    result_json(&nested);

    // 5. status + Bug #5 (non-canonical alias canonicalized before freshness/health/enforcement)
    runtime.edit_sessions().mark_pending(&ws);
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let mut custom_opts = rmc_graph_build::BuildOptions::legacy_cargo();
    custom_opts.fact_scope = rmc_graph_build::NativeFactScope::WorkspaceAndDependencies;
    runtime.set_build_options(&admitted, custom_opts);

    let aliased = ws.join(".").join("src").join("..");
    let status = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Status {
                workspace: Some(aliased.display().to_string()),
                view: WorkspaceStatusView::Compact,
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("status action on aliased workspace path"),
    );
    assert_eq!(status["workspace"], canonical);
    assert_eq!(status["workspace_freshness"]["workspace"], canonical);
    assert_eq!(status["workspace_freshness"]["has_pending_edits"], true);
    assert_eq!(status["health"]["snapshot_state"], "missing");
    assert_eq!(status["enforcement"]["compile_required"], false);

    // 6. reset + Bug #6 (clears edit sessions AND cached workspace_build_options)
    let reset = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Reset {
                workspace: Some(ws.display().to_string()),
                scope: Some(WorkspaceResetScope::Workspace),
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("reset action"),
    );
    assert_eq!(reset["edit_sessions_cleared"], 1);
    assert_eq!(reset["build_options_cleared"], 1);
    assert!(!runtime.edit_sessions().has_pending_edits(&ws));
    assert_eq!(
        runtime.build_options_for(&admitted).unwrap().fact_scope,
        rmc_graph_build::NativeFactScope::WorkspaceOnly
    );
}

#[tokio::test]
async fn workspace_prepare_builds_hypergraph_and_indexes_bm25_with_explicit_unit_inputs() {
    let (_temp, ws, artifacts, units_path) = explicit_unit_inputs_fixture();

    let artifact_root = rmc_runtime::ArtifactRoot::open(&artifacts).unwrap();
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        artifact_root,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units_path)),
    )
    .unwrap();

    let prepared = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Prepare {
                workspace: ws.display().to_string(),
                target: WorkspacePrepareTarget::All,
                force_rebuild: Some(true),
                native_fact_scope: None,
                embed_items: Some(false),
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("workspace(action=prepare)"),
    );
    assert!(
        prepared["graph_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{prepared}"
    );
    assert!(
        prepared["node_count"].as_u64().is_some_and(|n| n > 0),
        "{prepared}"
    );
    assert_eq!(prepared["hypergraph"]["status"], "ready", "{prepared}");
    assert_eq!(prepared["bm25"]["outcome"], "indexed", "{prepared}");
    assert_eq!(prepared["bm25"]["files"]["rust"], 1, "{prepared}");

    // Follow-up status reports both hypergraph and BM25 fresh.
    let status = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Status {
                workspace: Some(ws.display().to_string()),
                view: WorkspaceStatusView::Compact,
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("status after prepare"),
    );
    assert_eq!(status["health"]["snapshot_state"], "fresh", "{status}");
    assert_eq!(status["health"]["bm25_state"], "fresh", "{status}");
    assert_eq!(
        status["workspace_freshness"]["read_freshness"], "fresh",
        "{status}"
    );
}

#[tokio::test]
async fn workspace_prepare_indexes_bm25_even_when_graph_unit_inputs_are_missing() {
    let temp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(temp.path()).unwrap();
    let ws = base.join("ws");
    let ws_bm25_only = base.join("ws-bm25-only");
    let artifacts = base.join("artifacts");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws_bm25_only.join("src")).unwrap();
    fs::create_dir(&artifacts).unwrap();
    fs::write(ws.join("src/lib.rs"), "pub fn bm25_target() -> u32 { 1 }\n").unwrap();
    fs::write(
        ws_bm25_only.join("src/lib.rs"),
        "pub fn bm25_only_target() -> u32 { 2 }\n",
    )
    .unwrap();

    let artifact_root = rmc_runtime::ArtifactRoot::open(&artifacts).unwrap();
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        artifact_root,
        rmc_runtime::BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();

    // Default target="all": hypergraph requires setup, yet BM25 still indexes independently.
    let all_prepared = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Prepare {
                workspace: ws.display().to_string(),
                target: WorkspacePrepareTarget::All,
                force_rebuild: None,
                native_fact_scope: None,
                embed_items: None,
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("prepare target=all without graph inputs"),
    );
    assert_eq!(all_prepared["status"], "requires_setup", "{all_prepared}");
    assert_eq!(
        all_prepared["hypergraph"]["status"], "requires_setup",
        "{all_prepared}"
    );
    assert_eq!(
        all_prepared["setup_action"], "capture_unit_inputs",
        "{all_prepared}"
    );
    assert_eq!(
        all_prepared["diagnostics"][0]["kind"], "requires_unit_inputs",
        "{all_prepared}"
    );
    assert_eq!(all_prepared["bm25"]["outcome"], "indexed", "{all_prepared}");
    assert_eq!(all_prepared["bm25"]["files"]["rust"], 1, "{all_prepared}");

    let status = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Status {
                workspace: Some(ws.display().to_string()),
                view: WorkspaceStatusView::Compact,
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("status after partial prepare"),
    );
    assert_eq!(status["health"]["snapshot_state"], "missing", "{status}");
    assert_eq!(status["health"]["bm25_state"], "fresh", "{status}");

    // Explicit target="bm25": succeeds directly without needing graph unit inputs.
    let bm25_only = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Prepare {
                workspace: ws_bm25_only.display().to_string(),
                target: WorkspacePrepareTarget::Bm25,
                force_rebuild: None,
                native_fact_scope: None,
                embed_items: None,
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("prepare target=bm25 without graph inputs"),
    );
    assert_eq!(bm25_only["status"], "ok", "{bm25_only}");
    assert_eq!(bm25_only["target"], "bm25", "{bm25_only}");
    assert!(bm25_only.get("graph_id").is_none(), "{bm25_only}");
    assert_eq!(bm25_only["bm25"]["outcome"], "indexed", "{bm25_only}");
}

#[tokio::test]
async fn workspace_prepare_preserves_graph_id_as_partial_when_bm25_fails_after_graph_publish() {
    let (_temp, ws, artifacts, units_path) = explicit_unit_inputs_fixture();

    let artifact_root = rmc_runtime::ArtifactRoot::open(&artifacts).unwrap();
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        artifact_root,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units_path)),
    )
    .unwrap();

    // Block only the Tantivy subroot by placing a regular file where the directory must live.
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let backend = rmc_runtime::defaults::automatic_embedding_backend();
    let paths = rmc_runtime::project_paths::ProjectPaths::from_workspace(&admitted, &backend);
    let blocked_tantivy = artifacts.join(paths.tantivy_rel.to_path_buf());
    if let Some(parent) = blocked_tantivy.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&blocked_tantivy, "block tantivy dir creation").unwrap();

    let prepared = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Prepare {
                workspace: ws.display().to_string(),
                target: WorkspacePrepareTarget::All,
                force_rebuild: Some(true),
                native_fact_scope: None,
                embed_items: Some(false),
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("prepare must not drop published graph_id behind an RPC error"),
    );
    assert_eq!(prepared["status"], "partial", "{prepared}");
    let graph_id = prepared["graph_id"]
        .as_str()
        .expect("graph_id preserved after publication");
    assert!(!graph_id.is_empty(), "{prepared}");
    assert_eq!(prepared["hypergraph"]["status"], "ready", "{prepared}");
    assert_eq!(prepared["bm25"]["status"], "failed", "{prepared}");
    assert!(
        prepared["bm25"]["error"]
            .as_str()
            .is_some_and(|e| !e.is_empty()),
        "{prepared}"
    );
    assert_eq!(
        prepared["diagnostics"][0]["kind"], "bm25_prepare_failed",
        "{prepared}"
    );

    // The published snapshot is live and readable on disk.
    let store = runtime.workspace_graph_store(&admitted).unwrap();
    let current = rmc_graph_store::open_current(&store)
        .expect("open_current")
        .expect("snapshot published");
    assert_eq!(current.graph_id(), graph_id);
}

#[tokio::test]
async fn workspace_status_reports_stale_read_freshness_when_source_changes_without_pending_edits() {
    let (_temp, ws, artifacts, units_path) = explicit_unit_inputs_fixture();

    let artifact_root = rmc_runtime::ArtifactRoot::open(&artifacts).unwrap();
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        artifact_root,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units_path)),
    )
    .unwrap();

    workspace(
        WorkspaceParams(WorkspaceAction::Prepare {
            workspace: ws.display().to_string(),
            target: WorkspacePrepareTarget::All,
            force_rebuild: Some(true),
            native_fact_scope: None,
            embed_items: Some(false),
            embedding_profile: None,
        }),
        &runtime,
        empty_surface,
    )
    .await
    .expect("initial prepare");

    let fresh_status = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Status {
                workspace: Some(ws.display().to_string()),
                view: WorkspaceStatusView::Compact,
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("fresh status"),
    );
    assert_eq!(
        fresh_status["health"]["snapshot_state"], "fresh",
        "{fresh_status}"
    );
    assert_eq!(
        fresh_status["workspace_freshness"]["read_freshness"], "fresh",
        "{fresh_status}"
    );
    assert_eq!(
        fresh_status["workspace_freshness"]["has_pending_edits"], false,
        "{fresh_status}"
    );

    // Edit one source file outside MCP: both health.snapshot_state and
    // workspace_freshness.read_freshness must agree on "stale" while pending edits stays false.
    fs::write(
        ws.join("src/lib.rs"),
        "pub fn prepared_fn() -> u32 { 99 }\n",
    )
    .unwrap();
    let stale_status = result_json(
        &workspace(
            WorkspaceParams(WorkspaceAction::Status {
                workspace: Some(ws.display().to_string()),
                view: WorkspaceStatusView::Compact,
                embedding_profile: None,
            }),
            &runtime,
            empty_surface,
        )
        .await
        .expect("stale status"),
    );
    assert_eq!(
        stale_status["health"]["snapshot_state"], "stale",
        "{stale_status}"
    );
    assert_eq!(
        stale_status["workspace_freshness"]["read_freshness"], "stale",
        "{stale_status}"
    );
    assert_eq!(
        stale_status["workspace_freshness"]["has_pending_edits"], false,
        "{stale_status}"
    );
    assert_eq!(
        stale_status["workspace_freshness"]["publication_pending"], false,
        "{stale_status}"
    );
    assert!(
        stale_status["workspace_freshness"]["read_caveat"]
            .as_str()
            .is_some_and(|c| c.contains("workspace(action=\"prepare\")")),
        "{stale_status}"
    );
}

#[tokio::test]
async fn workspace_status_isolates_malformed_rmc_toml_without_suppressing_status() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    fs::write(ws.join("rmc.toml"), "[[broken toml = [\n").unwrap();

    let runtime = crate::test_support::test_runtime();
    for view in [WorkspaceStatusView::Compact, WorkspaceStatusView::Full] {
        let status = result_json(
            &workspace(
                WorkspaceParams(WorkspaceAction::Status {
                    workspace: Some(ws.display().to_string()),
                    view,
                    embedding_profile: None,
                }),
                &runtime,
                empty_surface,
            )
            .await
            .expect("malformed rmc.toml must not suppress workspace status"),
        );
        assert!(status["sync"].is_object(), "{status}");
        assert!(status["health"].is_object(), "{status}");
        assert!(status["workspace_freshness"].is_object(), "{status}");
        assert!(status["tool_surface"].is_object(), "{status}");
        assert!(status.get("enforcement").is_none(), "{status}");
        assert!(
            status["enforcement_error"]
                .as_str()
                .is_some_and(|msg| msg.contains("Failed to load enforcement report")),
            "{status}"
        );
    }
}

#[tokio::test]
async fn workspace_actions_requiring_workspace_reject_empty_workspace() {
    let runtime = crate::test_support::test_runtime();
    for action in [
        WorkspaceAction::Files {
            workspace: String::new(),
            path: None,
            entry_type: WorkspaceEntryType::Any,
            extensions: Vec::new(),
            path_contains: None,
            max_depth: None,
            offset: 0,
            limit: 10,
            view: WorkspaceStatusView::Compact,
        },
        WorkspaceAction::Read {
            workspace: String::new(),
            path: "src/lib.rs".to_string(),
            range: Some(WorkspaceReadRange::Lines {
                start_line: 1,
                end_line: 1,
            }),
            max_bytes: DEFAULT_WORKSPACE_READ_MAX_BYTES,
            utf8: WorkspaceUtf8Policy::Strict,
            line_numbers: None,
            view: WorkspaceStatusView::Compact,
        },
        WorkspaceAction::Search {
            workspace: String::new(),
            path: None,
            query: "x".to_string(),
            mode: WorkspaceSearchMode::Literal,
            case_sensitive: true,
            extensions: Vec::new(),
            path_contains: None,
            offset: 0,
            limit: 10,
            preview_bytes: 160,
            max_files: 10,
            max_total_bytes: 1024,
            max_file_bytes: 1024,
        },
        WorkspaceAction::Instructions {
            workspace: String::new(),
            target_path: None,
        },
        WorkspaceAction::Prepare {
            workspace: String::new(),
            target: WorkspacePrepareTarget::All,
            force_rebuild: None,
            native_fact_scope: None,
            embed_items: None,
            embedding_profile: None,
        },
    ] {
        let error = workspace(WorkspaceParams(action), &runtime, empty_surface)
            .await
            .expect_err("workspace-requiring action with empty workspace must fail");
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|d| d.pointer("/error/kind"))
                .and_then(Value::as_str),
            Some("workspace_required")
        );
    }
}

#[tokio::test]
async fn prepare_all_embed_items_true_omits_bm25_ignored_embedding_profile() {
    let (_temp, ws, artifacts, _) = explicit_unit_inputs_fixture();
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_runtime::ArtifactRoot::open(&artifacts).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    for (target, embed_items, expect_ignored) in [
        ("all", true, false),
        ("all", false, true),
        ("bm25", true, true),
    ] {
        let params: WorkspaceParams = serde_json::from_value(json!({
            "workspace": ws.display().to_string(),
            "action": "prepare",
            "target": target,
            "embed_items": embed_items,
            "embedding_profile": "openrouter-voyage-code-4",
        }))
        .unwrap();
        let body = result_json(&workspace(params, &runtime, empty_surface).await.unwrap());
        assert_eq!(body["bm25"].get("ignored_params").is_some(), expect_ignored);
    }
}
