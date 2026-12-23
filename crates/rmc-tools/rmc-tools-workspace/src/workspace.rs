//! Confined, index-independent workspace listing, reading, search, and instructions.
//!
//! All public endpoints use [`WorkspaceResolver`]. It accepts only normalized
//! workspace-relative descendants, refuses symlinks and non-regular reads, and
//! never consults or mutates the search/index/graph caches.

use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use rmc_workspace_fs::{
    FileIdentity, FileKind as CapabilityFileKind, TraversalLimits, WalkControl, WorkspaceFs,
    WorkspaceRel, WorkspaceRoot,
};
use rmcp::{
    ErrorData as McpError,
    model::{CallToolResult, ContentBlock},
};
use serde::Serialize;
#[cfg(test)]
use sha2::{Digest, Sha256};

use crate::params::{WorkspaceEntryType, WorkspaceFilesParams, WorkspaceStatusView};
#[cfg(test)]
use crate::params::{
    WorkspaceInstructionsParams, WorkspaceReadParams, WorkspaceReadRange, WorkspaceSearchMode,
    WorkspaceSearchParams, WorkspaceUtf8Policy,
};

#[path = "workspace_reads.rs"]
mod reads;
#[path = "workspace_search.rs"]
mod search;
pub use reads::{DEFAULT_WORKSPACE_READ_LINES, workspace_instructions, workspace_read};
pub use search::workspace_search;
#[doc(hidden)]
pub use search::{count_rust_source_files_under, count_workspace_rust_source_files};

const FILES_LIMIT_MAX: usize = 1_000;
const READ_BYTES_MAX: usize = 1024 * 1024;
const READ_SCAN_BYTES_MAX: u64 = 16 * 1024 * 1024;
const SEARCH_QUERY_BYTES_MAX: usize = 4_096;
const SEARCH_LIMIT_MAX: usize = 1_000;
const SEARCH_PREVIEW_BYTES_MAX: usize = 1_024;
const SEARCH_FILES_MAX: usize = 10_000;
const SEARCH_TOTAL_BYTES_MAX: u64 = 256 * 1024 * 1024;
const SEARCH_FILE_BYTES_MAX: u64 = 16 * 1024 * 1024;
const INSTRUCTIONS_FILE_BYTES_MAX: u64 = 256 * 1024;
const INSTRUCTIONS_TOTAL_BYTES_MAX: u64 = 1024 * 1024;

const EXCLUDED_COMPONENTS: &[&str] = &[
    ".git",
    ".jj",
    "target",
    ".skeleton",
    ".rust-code-mcp",
    ".rmc",
    ".rmc-cache",
    ".rmc-index",
    ".hypergraph",
];

/// Shared confinement resolver for repository read tools.
pub struct WorkspaceResolver {
    workspace: WorkspaceFs,
    label: PathBuf,
    api_label: String,
}

impl WorkspaceResolver {
    pub fn new(workspace: &str) -> Result<Self, McpError> {
        if workspace.is_empty() {
            return Err(invalid("workspace_required", "workspace root is required"));
        }
        let supplied = Path::new(workspace);
        let root = WorkspaceRoot::open(supplied).map_err(|error| {
            invalid(
                "workspace_unavailable",
                format!("workspace root cannot be admitted: {error}"),
            )
        })?;
        let workspace = root.handle();
        let label = workspace.admitted_label().to_path_buf();
        let api_label = exact_api_path(&label)?;
        Ok(Self {
            workspace,
            label,
            api_label,
        })
    }

    pub fn root(&self) -> &Path {
        &self.label
    }

    pub fn workspace(&self) -> &WorkspaceFs {
        &self.workspace
    }

    fn api_root(&self) -> &str {
        &self.api_label
    }

    fn identity(&self, path: &WorkspaceRel) -> Result<FileIdentity, McpError> {
        if path.to_path_buf().as_os_str().is_empty() {
            self.workspace.open_dir(path).map(|dir| dir.identity())
        } else {
            self.workspace.stat(path)
        }
        .map_err(|error| invalid("path_unavailable", error.to_string()))
    }

    /// Resolve an optional starting path. `None` denotes the root itself.
    pub fn resolve_start(&self, relative: Option<&str>) -> Result<WorkspaceRel, McpError> {
        match relative {
            None => Ok(WorkspaceRel::root()),
            Some(relative) => self.resolve(relative),
        }
    }

    /// Resolve a normalized relative path and reject every symlink component.
    pub fn resolve(&self, relative: &str) -> Result<WorkspaceRel, McpError> {
        validate_relative_path(relative)?;
        let relative = WorkspaceRel::new(relative)
            .map_err(|error| invalid("path_not_normalized", error.to_string()))?;
        self.workspace
            .stat(&relative)
            .map_err(|error| invalid("path_unavailable", error.to_string()))?;
        Ok(relative)
    }

    /// Project one exact capability path into the slash-separated UTF-8 wire grammar.
    ///
    /// Windows separators are spelling variants of the same path. On every other platform a
    /// backslash is a literal filename byte and must be refused rather than rewritten.
    fn relative_api_path(&self, path: &WorkspaceRel) -> Result<String, McpError> {
        exact_api_path(&path.to_path_buf())
    }
}

fn exact_api_path(path: &Path) -> Result<String, McpError> {
    let value = path.to_str().ok_or_else(|| {
        invalid(
            "path_identity_unrepresentable",
            format!(
                "workspace path {path:?} is not valid UTF-8 and cannot be returned without \
                 changing its filesystem identity",
            ),
        )
    })?;
    if value.contains('\0') {
        return Err(invalid(
            "path_identity_unrepresentable",
            format!("workspace path {path:?} contains NUL and cannot be returned as an API path"),
        ));
    }
    #[cfg(windows)]
    {
        Ok(value.replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        if value.contains('\\') {
            return Err(invalid(
                "path_identity_unrepresentable",
                format!(
                    "workspace path {path:?} contains a literal backslash and cannot be returned \
                     as a slash-separated API path without changing its filesystem identity",
                ),
            ));
        }
        Ok(value.to_string())
    }
}

fn validate_relative_path(relative: &str) -> Result<(), McpError> {
    if relative.is_empty() || Path::new(relative).is_absolute() || relative.contains('\\') {
        return Err(invalid(
            "path_not_relative",
            "path must be a non-empty workspace-relative slash-separated path",
        ));
    }
    if relative.starts_with('/')
        || relative.ends_with('/')
        || relative.contains("//")
        || Path::new(relative)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(invalid(
            "path_not_normalized",
            "path must be normalized and must not contain '.', '..', or repeated separators",
        ));
    }
    Ok(())
}

fn invalid(kind: &'static str, message: impl Into<String>) -> McpError {
    let message = message.into();
    McpError::invalid_params(
        message.clone(),
        Some(serde_json::json!({
            "error": {
                "kind": kind,
                "message": message,
            }
        })),
    )
}

#[derive(Debug, Serialize)]
struct WorkspaceFileEntry {
    path: String,
    #[serde(rename = "type")]
    entry_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
struct WorkspaceFilesResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    start_path: String,
    total: usize,
    total_exact: bool,
    returned: usize,
    offset: usize,
    limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_depth: Option<usize>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    entries: Option<Vec<WorkspaceFileEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paths: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    excluded_directories: Vec<String>,
}

/// List confined regular files and directories without consulting an index.
pub async fn workspace_files(params: WorkspaceFilesParams) -> Result<CallToolResult, McpError> {
    tokio::task::spawn_blocking(move || workspace_files_sync(params))
        .await
        .map_err(|error| {
            McpError::internal_error(format!("workspace_files worker failed: {error}"), None)
        })?
}

fn workspace_files_sync(params: WorkspaceFilesParams) -> Result<CallToolResult, McpError> {
    if params.limit == 0 || params.limit > FILES_LIMIT_MAX {
        return Err(invalid(
            "invalid_limit",
            format!("limit must be in 1..={FILES_LIMIT_MAX}"),
        ));
    }
    if params.max_depth == Some(0) {
        return Err(invalid(
            "invalid_max_depth",
            "max_depth must be at least 1 (omit for unlimited depth)",
        ));
    }
    let extensions = normalize_extensions(&params.extensions)?;
    let resolver = WorkspaceResolver::new(&params.workspace)?;
    let start = resolver.resolve_start(params.path.as_deref())?;
    let start_relative = params.path.as_deref().unwrap_or_default();
    if !start_relative.is_empty() && is_excluded(start_relative) {
        return Err(invalid(
            "excluded_path",
            "starting path belongs to a default-excluded VCS, build, index, or generated cache tree",
        ));
    }
    let start_depth = path_depth(start_relative);
    let start_identity = resolver.identity(&start)?;
    let mut entries = Vec::with_capacity(params.limit);
    let mut excluded_directories = BTreeSet::new();
    let mut matched = 0usize;
    let stop_after = params.offset.saturating_add(params.limit).saturating_add(1);
    let mut exact = true;
    if start_identity.file_type() == CapabilityFileKind::Regular {
        let relative = resolver.relative_api_path(&start)?;
        if let Some(entry) = workspace_file_entry(
            &start,
            relative,
            start_identity,
            params.entry_type,
            &extensions,
            params.path_contains.as_deref(),
        ) {
            matched += 1;
            if matched > params.offset {
                entries.push(entry);
            }
        }
    } else {
        let mut path_error = None;
        resolver
            .workspace()
            .walk_bounded_skipping_symlinks(
                &start,
                TraversalLimits {
                    max_visited_entries: 10_000,
                    max_directories: 10_000,
                    max_depth: 64,
                    deadline: Duration::from_secs(5),
                },
                |path, identity| {
                    let relative = match resolver.relative_api_path(path) {
                        Ok(relative) => relative,
                        Err(error) => {
                            path_error = Some(error);
                            return Ok(WalkControl::Stop);
                        }
                    };
                    let rel_depth = path_depth(&relative).saturating_sub(start_depth);
                    if identity.file_type() == CapabilityFileKind::Directory
                        && is_excluded(&relative)
                    {
                        if params.max_depth.is_none_or(|max| rel_depth <= max) {
                            excluded_directories.insert(relative);
                        }
                        return Ok(WalkControl::SkipDirectory);
                    }
                    let skip_children = identity.file_type() == CapabilityFileKind::Directory
                        && params.max_depth.is_some_and(|max| rel_depth >= max);
                    if let Some(entry) = workspace_file_entry(
                        path,
                        relative,
                        identity,
                        params.entry_type,
                        &extensions,
                        params.path_contains.as_deref(),
                    ) {
                        matched += 1;
                        if matched > params.offset && entries.len() < params.limit {
                            entries.push(entry);
                        }
                        if matched >= stop_after {
                            exact = false;
                            return Ok(WalkControl::Stop);
                        }
                    }
                    if skip_children {
                        return Ok(WalkControl::SkipDirectory);
                    }
                    Ok(WalkControl::Continue)
                },
            )
            .map_err(|error| invalid("traversal_capped", error.to_string()))?;
        if let Some(error) = path_error {
            return Err(error);
        }
    }
    let returned = entries.len();
    let (workspace, entries, paths) = match params.view {
        WorkspaceStatusView::Compact => {
            let paths = (!entries.is_empty()).then(|| format_compact_paths(&entries));
            (None, None, paths)
        }
        WorkspaceStatusView::Full => (Some(resolver.api_root().to_string()), Some(entries), None),
    };
    let response = WorkspaceFilesResponse {
        workspace,
        start_path: params.path.unwrap_or_default(),
        total: matched,
        total_exact: exact,
        returned,
        offset: params.offset,
        limit: params.limit,
        max_depth: params.max_depth,
        truncated: !exact || params.offset.saturating_add(returned) < matched,
        entries,
        paths,
        excluded_directories: excluded_directories.into_iter().collect(),
    };
    json_result(&response)
}

fn format_compact_paths(entries: &[WorkspaceFileEntry]) -> String {
    let cap = entries.iter().map(|entry| entry.path.len() + 2).sum();
    let mut out = String::with_capacity(cap);
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&entry.path);
        if entry.entry_type == "directory" {
            out.push('/');
        }
    }
    out
}

fn path_depth(relative: &str) -> usize {
    if relative.is_empty() {
        0
    } else {
        relative.split('/').count()
    }
}

fn normalize_extensions(values: &[String]) -> Result<Vec<String>, McpError> {
    values
        .iter()
        .map(|value| {
            if value.is_empty()
                || value.starts_with('.')
                || value.contains('/')
                || value.contains('\\')
            {
                Err(invalid(
                    "invalid_extension",
                    "extensions must be non-empty names without dots or path separators",
                ))
            } else {
                Ok(value.to_ascii_lowercase())
            }
        })
        .collect()
}

fn is_excluded(relative: &str) -> bool {
    let components = relative.split('/').collect::<Vec<_>>();
    components
        .iter()
        .any(|component| EXCLUDED_COMPONENTS.contains(component))
        || components
            .windows(2)
            .any(|parts| parts[0] == ".cache" && parts[1].starts_with("rust-code-mcp"))
}

fn workspace_file_entry(
    path: &WorkspaceRel,
    relative: String,
    identity: FileIdentity,
    wanted: WorkspaceEntryType,
    extensions: &[String],
    path_contains: Option<&str>,
) -> Option<WorkspaceFileEntry> {
    if is_excluded(&relative)
        || path_contains.is_some_and(|needle| !relative.contains(needle))
        || (identity.file_type() == CapabilityFileKind::Regular
            && !extensions.is_empty()
            && !path
                .to_path_buf()
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_ascii_lowercase())
                .is_some_and(|extension| extensions.contains(&extension)))
    {
        return None;
    }
    let include = match wanted {
        WorkspaceEntryType::Any => true,
        WorkspaceEntryType::File => identity.file_type() == CapabilityFileKind::Regular,
        WorkspaceEntryType::Directory => identity.file_type() == CapabilityFileKind::Directory,
    };
    if include {
        Some(WorkspaceFileEntry {
            path: relative,
            entry_type: if identity.file_type() == CapabilityFileKind::Directory {
                "directory"
            } else {
                "file"
            },
            size_bytes: (identity.file_type() == CapabilityFileKind::Regular)
                .then_some(identity.size()),
        })
    } else {
        None
    }
}

fn json_result(value: &impl Serialize) -> Result<CallToolResult, McpError> {
    let body = serde_json::to_string(value)
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
}

#[cfg(test)]
#[path = "../tests/workspace_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../tests/workspace_tests.rs"]
mod tests;
