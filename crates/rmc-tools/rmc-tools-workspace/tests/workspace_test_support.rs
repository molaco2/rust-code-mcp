use super::*;
use rmc_workspace_fs::WorkspaceRoot;

pub(super) async fn instructions(
    params: WorkspaceInstructionsParams,
) -> Result<CallToolResult, McpError> {
    let root = WorkspaceRoot::open(Path::new(&params.workspace))
        .map_err(|error| invalid("workspace_unavailable", error.to_string()))?;
    workspace_instructions(params, root.handle()).await
}

pub(super) fn root(temp: &tempfile::TempDir) -> String {
    temp.path().display().to_string()
}

pub(super) fn files_params(temp: &tempfile::TempDir) -> WorkspaceFilesParams {
    WorkspaceFilesParams {
        workspace: root(temp),
        path: None,
        entry_type: WorkspaceEntryType::Any,
        extensions: Vec::new(),
        path_contains: None,
        max_depth: None,
        offset: 0,
        limit: 100,
        view: WorkspaceStatusView::Compact,
    }
}

pub(super) fn search_params(temp: &tempfile::TempDir, query: &str) -> WorkspaceSearchParams {
    WorkspaceSearchParams {
        workspace: root(temp),
        path: None,
        query: query.to_string(),
        mode: WorkspaceSearchMode::Literal,
        case_sensitive: true,
        extensions: Vec::new(),
        path_contains: None,
        offset: 0,
        limit: 100,
        preview_bytes: 160,
        max_files: 1_000,
        max_total_bytes: 16 * 1024 * 1024,
        max_file_bytes: 1024 * 1024,
    }
}

pub(super) fn read_params(
    temp: &tempfile::TempDir,
    path: &str,
    range: Option<WorkspaceReadRange>,
    max_bytes: usize,
) -> WorkspaceReadParams {
    WorkspaceReadParams {
        workspace: root(temp),
        path: path.to_string(),
        range,
        max_bytes,
        utf8: WorkspaceUtf8Policy::Strict,
        line_numbers: None,
        view: WorkspaceStatusView::Compact,
    }
}

pub(super) fn read_params_full(
    temp: &tempfile::TempDir,
    path: &str,
    range: Option<WorkspaceReadRange>,
    max_bytes: usize,
) -> WorkspaceReadParams {
    let mut params = read_params(temp, path, range, max_bytes);
    params.view = WorkspaceStatusView::Full;
    params
}

pub(super) fn instructions_params(
    temp: &tempfile::TempDir,
    target_path: &str,
) -> WorkspaceInstructionsParams {
    WorkspaceInstructionsParams {
        workspace: root(temp),
        target_path: Some(target_path.to_string()),
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn result_json(result: &CallToolResult) -> serde_json::Value {
    let text = result.content[0].as_text().expect("text result");
    serde_json::from_str(&text.text).expect("JSON result")
}

pub(super) fn assert_error_kind(error: McpError, expected: &str) {
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert_eq!(
        error
            .data
            .as_ref()
            .and_then(|data| data.pointer("/error/kind"))
            .and_then(serde_json::Value::as_str),
        Some(expected),
    );
}

pub(super) fn assert_path_identity_unrepresentable(error: McpError) {
    assert_error_kind(error, "path_identity_unrepresentable");
}
