//! Parameters for the unified `workspace` tool and confined workspace reads/instructions.

use serde::de::Error as _;

use crate::indexing_params::NativeFactScopeParam;

/// The kind of entry returned by `workspace(action="files")`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceEntryType {
    #[default]
    Any,
    File,
    Directory,
}

/// List regular files and directories below a confined workspace path.
///
/// Excludes `.git`, `.jj`, `target`, `.skeleton`, `.rust-code-mcp`, `.rmc`,
/// `.rmc-cache`, `.rmc-index`, `.hypergraph`, and `.cache/rust-code-mcp*`
/// directories; `excluded_directories` lists skipped excluded dirs encountered
/// before traversal stops (exact when `total_exact: true`).
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceFilesParams {
    #[schemars(
        description = "Mandatory workspace root directory. The root itself and every requested descendant must not be a symlink."
    )]
    pub workspace: String,
    #[schemars(
        description = "Optional normalized workspace-relative starting path. Omit to list the workspace root; absolute paths, '.', '..', repeated separators, symlinks, and excluded directories (.git, .jj, target, .skeleton, .rust-code-mcp, .rmc, .rmc-cache, .rmc-index, .hypergraph, .cache/rust-code-mcp*) are rejected. `excluded_directories` lists skipped excluded dirs encountered before traversal stops (exact when `total_exact: true`)."
    )]
    #[serde(default)]
    pub path: Option<String>,
    #[schemars(description = "Entry type filter. Default: any (regular files and directories).")]
    #[serde(default)]
    pub entry_type: WorkspaceEntryType,
    #[schemars(
        description = "Optional case-insensitive file-extension allowlist, without leading dots (for example ['rs', 'toml']). Directories are unaffected."
    )]
    #[serde(default)]
    pub extensions: Vec<String>,
    #[schemars(
        description = "Optional literal substring required in the workspace-relative slash-separated path."
    )]
    #[serde(default)]
    pub path_contains: Option<String>,
    #[schemars(
        description = "Optional 1-based maximum traversal depth relative to `path` (`1` returns immediate children only; omit for full recursive listing; `0` is refused)."
    )]
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[schemars(
        description = "Zero-based offset into deterministic lexical path order. Default: 0."
    )]
    #[serde(default)]
    pub offset: usize,
    #[schemars(description = "Maximum entries returned. Default: 100; hard maximum: 1000.")]
    #[serde(default = "default_workspace_files_limit")]
    pub limit: usize,
    #[schemars(
        description = "Detail level: compact (default, plain-text paths_block lines) or full (legacy entries[] JSON objects)."
    )]
    #[serde(default)]
    pub view: WorkspaceStatusView,
}

fn default_workspace_files_limit() -> usize {
    100
}

/// Default byte budget for `workspace(action="read")` (128 KiB).
pub const DEFAULT_WORKSPACE_READ_MAX_BYTES: usize = 131_072;

fn default_workspace_read_max_bytes() -> usize {
    DEFAULT_WORKSPACE_READ_MAX_BYTES
}

/// A mutually exclusive coordinate mode for `workspace(action="read")`.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceReadRange {
    /// One-based, inclusive line coordinates.
    Lines { start_line: usize, end_line: usize },
    /// Zero-based byte coordinates.
    Bytes { offset: u64, length: usize },
}

/// Policy used when returned bytes are not valid UTF-8.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceUtf8Policy {
    /// Refuse a range that is not valid UTF-8.
    #[default]
    Strict,
    /// Decode invalid sequences with Unicode replacement characters.
    Lossy,
}

/// Read one bounded range from a confined regular workspace file.
///
/// In `view="full"`, the returned `sha256` covers `returned_range` (`hash_scope: "returned_range"`).
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceReadParams {
    #[schemars(
        description = "Mandatory workspace root directory. The root itself and every requested descendant must not be a symlink."
    )]
    pub workspace: String,
    #[schemars(
        description = "Mandatory normalized workspace-relative regular-file path. Absolute paths, '.', '..', repeated separators, and symlinks are rejected."
    )]
    pub path: String,
    #[schemars(
        description = "Optional coordinate range: one-based inclusive lines, or zero-based byte offset/length. Omit to read lines 1..=200 (bounded by max_bytes)."
    )]
    #[serde(default)]
    pub range: Option<WorkspaceReadRange>,
    #[schemars(
        description = "Response byte budget. Default: 131072 (128 KiB); must be 1..=1048576 (1 MiB)."
    )]
    #[serde(default = "default_workspace_read_max_bytes")]
    pub max_bytes: usize,
    #[schemars(
        description = "UTF-8 policy for the returned range. Default: strict; lossy replaces invalid sequences."
    )]
    #[serde(default)]
    pub utf8: WorkspaceUtf8Policy,
    #[schemars(
        description = "Prefix each line with `N: ` in lines mode. Default: true; set false for raw text (ignored in bytes mode)."
    )]
    #[serde(default)]
    pub line_numbers: Option<bool>,
    #[schemars(
        description = "Detail level: compact (default, core metadata) or full (all 18 legacy metadata fields including sha256, device, and inode)."
    )]
    #[serde(default)]
    pub view: WorkspaceStatusView,
}

/// Pattern interpretation used by `workspace(action="search")`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSearchMode {
    /// Match the query as an exact literal string (regex metacharacters have no meaning).
    #[default]
    Literal,
    /// Match the query with the linear-time Rust `regex` engine.
    Regex,
}

/// Search regular UTF-8 files below a confined workspace path without an index.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSearchParams {
    #[schemars(
        description = "Mandatory workspace root directory. The root itself and every requested descendant must not be a symlink."
    )]
    pub workspace: String,
    #[schemars(
        description = "Optional normalized workspace-relative file or directory at which to start. Omit for the workspace root."
    )]
    #[serde(default)]
    pub path: Option<String>,
    #[schemars(
        description = "Non-empty literal or Rust regex pattern. Maximum encoded length: 4096 bytes."
    )]
    pub query: String,
    #[schemars(
        description = "Pattern interpretation: literal (default) or linear-time Rust regex."
    )]
    #[serde(default)]
    pub mode: WorkspaceSearchMode,
    #[schemars(description = "Whether matching is case-sensitive. Default: true.")]
    #[serde(default = "default_true")]
    pub case_sensitive: bool,
    #[schemars(
        description = "Optional case-insensitive file-extension allowlist without leading dots."
    )]
    #[serde(default)]
    pub extensions: Vec<String>,
    #[schemars(
        description = "Optional literal substring required in each workspace-relative slash-separated path."
    )]
    #[serde(default)]
    pub path_contains: Option<String>,
    #[schemars(
        description = "Zero-based match offset in deterministic path-then-byte order. Default: 0."
    )]
    #[serde(default)]
    pub offset: usize,
    #[schemars(description = "Maximum matches returned. Default: 25; hard maximum: 1000.")]
    #[serde(default = "default_workspace_search_limit")]
    pub limit: usize,
    #[schemars(
        description = "Maximum UTF-8 preview bytes per match. Default: 160; hard maximum: 1024."
    )]
    #[serde(default = "default_workspace_search_preview_bytes")]
    pub preview_bytes: usize,
    #[schemars(
        description = "Maximum candidate files inspected. Default: 1000; hard maximum: 10000."
    )]
    #[serde(default = "default_workspace_search_files")]
    pub max_files: usize,
    #[schemars(
        description = "Maximum aggregate bytes read. Default: 16777216 (16 MiB); hard maximum: 268435456 (256 MiB)."
    )]
    #[serde(default = "default_workspace_search_total_bytes")]
    pub max_total_bytes: u64,
    #[schemars(
        description = "Maximum size of any file read. Larger files are skipped. Default: 1048576 (1 MiB); hard maximum: 16777216 (16 MiB)."
    )]
    #[serde(default = "default_workspace_search_file_bytes")]
    pub max_file_bytes: u64,
}

/// Default match limit for `workspace(action="search")` (keeps default responses `<= 4,000` tokens).
pub const DEFAULT_WORKSPACE_SEARCH_LIMIT: usize = 25;

fn default_true() -> bool {
    true
}
fn default_workspace_search_limit() -> usize {
    DEFAULT_WORKSPACE_SEARCH_LIMIT
}
fn default_workspace_search_preview_bytes() -> usize {
    160
}
fn default_workspace_search_files() -> usize {
    1_000
}
fn default_workspace_search_total_bytes() -> u64 {
    16 * 1024 * 1024
}
fn default_workspace_search_file_bytes() -> u64 {
    1024 * 1024
}

/// Resolve the complete `AGENTS.md` instruction chain for a mutation or command target.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceInstructionsParams {
    #[schemars(
        description = "Mandatory workspace root directory. The root and every inspected descendant must not be a symlink."
    )]
    pub workspace: String,
    #[schemars(
        description = "Optional normalized workspace-relative target path. Omit to resolve root `AGENTS.md` for the workspace itself. When supplied, may name an existing regular file or directory, or a nonexistent final leaf whose existing ancestors are confined directories. Absolute paths, '.', '..', repeated separators, excluded trees, and symlinks are rejected."
    )]
    #[serde(default)]
    pub target_path: Option<String>,
}

/// Response detail level for `workspace` actions `files`, `read`, and `status`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatusView {
    /// Compact response (default): plain-text `paths_block` on `files`, core metadata on `read`, and bounded operational status on `status`.
    #[default]
    Compact,
    /// Full detail view retaining legacy `entries[]` on `files`, all 18 metadata fields on `read`, and full tool schemas on `status`.
    Full,
}

/// Cleanup scope for `workspace(action="reset")`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceResetScope {
    #[default]
    All,
    Workspace,
    SearchCacheOnly,
    SyncTrackingOnly,
}

/// Which artifact(s) `workspace(action="prepare")` should build or refresh.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspacePrepareTarget {
    /// Build or reuse the persisted hypergraph snapshot (with optional embeddings) and refresh BM25 search.
    #[default]
    All,
    /// Build or reuse only the persisted hypergraph snapshot (and optional embeddings).
    Hypergraph,
    /// Refresh only the BM25 keyword search index (does not require graph unit inputs).
    Bm25,
}

/// Discriminated sum of all 7 non-source-mutating `workspace` actions.
///
/// Each variant declares its own `workspace` requiredness (`String` for actions that require a
/// workspace root, `Option<String>` for `status` and `reset`) and denies unknown fields so the
/// published JSON Schema and runtime deserializer enforce identical constraints.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceAction {
    /// List confined regular files and directories without an index; excludes
    /// `.git`, `.jj`, `target`, `.skeleton`, `.rust-code-mcp`, `.rmc`,
    /// `.rmc-cache`, `.rmc-index`, `.hypergraph`, and `.cache/rust-code-mcp*`;
    /// `excluded_directories` lists skipped excluded dirs encountered before
    /// traversal stops (exact when `total_exact: true`).
    Files {
        #[schemars(description = "Workspace root directory (no symlinks).")]
        workspace: String,
        #[schemars(
            description = "Optional workspace-relative starting path (required for read). Rejects excluded dirs (.git, .jj, target, .skeleton, .rust-code-mcp, .rmc, .rmc-cache, .rmc-index, .hypergraph, .cache/rust-code-mcp*); for `files`, `excluded_directories` lists skipped excluded dirs encountered before traversal stops (exact when `total_exact: true`)."
        )]
        #[serde(default)]
        path: Option<String>,
        #[schemars(description = "Entry filter: any (default), file, or directory.")]
        #[serde(default)]
        entry_type: WorkspaceEntryType,
        #[schemars(description = "Case-insensitive extensions without dots.")]
        #[serde(default)]
        extensions: Vec<String>,
        #[schemars(description = "Required literal path substring.")]
        #[serde(default)]
        path_contains: Option<String>,
        #[schemars(
            description = "Optional 1-based max depth relative to path (1 = immediate children; omit for full traversal; 0 refused)."
        )]
        #[serde(default)]
        max_depth: Option<usize>,
        #[schemars(description = "Zero-based offset (default 0).")]
        #[serde(default)]
        offset: usize,
        #[schemars(description = "Max entries (default 100, max 1000).")]
        #[serde(default = "default_workspace_files_limit")]
        limit: usize,
        #[schemars(
            description = "Detail level: compact (default, plain-text paths_block) or full (legacy entries[])."
        )]
        #[serde(default)]
        view: WorkspaceStatusView,
    },
    /// Read one bounded line or byte range from a confined regular file (`view="full"` adds `sha256` over `returned_range`).
    Read {
        #[schemars(description = "Workspace root directory (no symlinks).")]
        workspace: String,
        #[schemars(description = "Normalized workspace-relative file path.")]
        path: String,
        #[schemars(
            description = "Optional 1-based inclusive line range or 0-based byte range. Omit to read lines 1..=200 (bounded by max_bytes)."
        )]
        #[serde(default)]
        range: Option<WorkspaceReadRange>,
        #[schemars(description = "Byte budget: default 131072 (128 KiB), max 1048576 (1 MiB).")]
        #[serde(default = "default_workspace_read_max_bytes")]
        max_bytes: usize,
        #[schemars(description = "UTF-8 policy: strict (default) or lossy.")]
        #[serde(default)]
        utf8: WorkspaceUtf8Policy,
        #[schemars(
            description = "Prefix each line with `N: ` in lines mode (default true; set false for raw text; ignored in bytes mode)."
        )]
        #[serde(default)]
        line_numbers: Option<bool>,
        #[schemars(
            description = "Detail level: compact (default, core metadata) or full (all 18 legacy fields)."
        )]
        #[serde(default)]
        view: WorkspaceStatusView,
    },
    /// Search regular UTF-8 files without an index.
    Search {
        #[schemars(description = "Workspace root directory (no symlinks).")]
        workspace: String,
        #[schemars(description = "Optional workspace-relative starting file or dir.")]
        #[serde(default)]
        path: Option<String>,
        #[schemars(description = "Non-empty literal or Rust regex (max 4096 bytes).")]
        query: String,
        #[schemars(description = "Match mode: literal (default) or regex.")]
        #[serde(default)]
        mode: WorkspaceSearchMode,
        #[schemars(description = "Case-sensitive matching (default true).")]
        #[serde(default = "default_true")]
        case_sensitive: bool,
        #[schemars(description = "Case-insensitive extensions without dots.")]
        #[serde(default)]
        extensions: Vec<String>,
        #[schemars(description = "Required literal path substring.")]
        #[serde(default)]
        path_contains: Option<String>,
        #[schemars(description = "Zero-based match offset (default 0).")]
        #[serde(default)]
        offset: usize,
        #[schemars(description = "Max matches (default 25, max 1000).")]
        #[serde(default = "default_workspace_search_limit")]
        limit: usize,
        #[schemars(description = "Max preview bytes per match (default 160, max 1024).")]
        #[serde(default = "default_workspace_search_preview_bytes")]
        preview_bytes: usize,
        #[schemars(description = "Max files inspected (default 1000, max 10000).")]
        #[serde(default = "default_workspace_search_files")]
        max_files: usize,
        #[schemars(description = "Max aggregate bytes read (default 16 MiB, max 256 MiB).")]
        #[serde(default = "default_workspace_search_total_bytes")]
        max_total_bytes: u64,
        #[schemars(description = "Max per-file size (default 1 MiB, max 16 MiB).")]
        #[serde(default = "default_workspace_search_file_bytes")]
        max_file_bytes: u64,
    },
    /// Resolve root-to-leaf `AGENTS.md` instruction chain.
    Instructions {
        #[schemars(description = "Workspace root directory (no symlinks).")]
        workspace: String,
        #[schemars(
            description = "Optional workspace-relative target path (omit for root AGENTS.md)."
        )]
        #[serde(default)]
        target_path: Option<String>,
    },
    /// Report operational runtime state, health, and optional workspace freshness/enforcement.
    Status {
        #[schemars(description = "Optional workspace root (omit for global runtime status).")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[schemars(description = "Detail level: compact (default) or full.")]
        #[serde(default)]
        view: WorkspaceStatusView,
        #[schemars(
            description = "Embedding profile for cached-coverage check (default local-cpu-small)."
        )]
        #[serde(default)]
        embedding_profile: Option<String>,
    },
    /// Build or reuse hypergraph snapshot and/or refresh BM25 search.
    Prepare {
        #[schemars(description = "Workspace root directory (no symlinks).")]
        workspace: String,
        #[schemars(description = "Artifacts to prepare: all (default), hypergraph, or bm25.")]
        #[serde(default)]
        target: WorkspacePrepareTarget,
        #[schemars(description = "Force rebuild/reindex even when fresh.")]
        #[serde(default)]
        force_rebuild: Option<bool>,
        #[schemars(
            description = "Native fact scope: workspace_only or workspace_and_dependencies."
        )]
        #[serde(default)]
        native_fact_scope: Option<NativeFactScopeParam>,
        #[schemars(description = "Warm item embeddings during build.")]
        #[serde(default)]
        embed_items: Option<bool>,
        #[schemars(description = "Embedding profile (default local-cpu-small).")]
        #[serde(default)]
        embedding_profile: Option<String>,
    },
    /// Clear in-memory caches, sync tracking, edit sessions, build options, and recovery state.
    Reset {
        #[schemars(
            description = "Optional workspace root (required when scope is workspace; if both workspace and scope are omitted, resets all workspaces)."
        )]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[schemars(
            description = "Cleanup scope: all, workspace, search_cache_only, or sync_tracking_only (default: workspace if workspace is supplied, else all workspaces)."
        )]
        #[serde(default)]
        scope: Option<WorkspaceResetScope>,
    },
}

/// Request parameters for the unified non-source-mutating `workspace` MCP tool.
///
/// Wraps [`WorkspaceAction`] transparently so:
/// - the published JSON Schema is a flat `"type": "object"` with top-level `properties`,
///   `required: ["action"]`, and `additionalProperties: false` (no top-level `oneOf` / `if`/`then`,
///   ensuring compatibility with strict MCP hosts and LLM APIs),
/// - runtime deserialization enforces exact per-action `required` and `deny_unknown_fields` rules
///   via [`WorkspaceAction`], and
/// - unknown fields on `action = "prepare"` produce an error naming the server's unit-input
///   configuration (`--unit-inputs` / `RMC_UNIT_INPUTS`).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(transparent)]
pub struct WorkspaceParams(pub WorkspaceAction);

impl From<WorkspaceAction> for WorkspaceParams {
    fn from(action: WorkspaceAction) -> Self {
        Self(action)
    }
}

impl schemars::JsonSchema for WorkspaceParams {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("WorkspaceParams")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut raw = <WorkspaceAction as schemars::JsonSchema>::json_schema(generator);
        let mut properties = serde_json::Map::new();
        let mut action_names: Vec<String> = Vec::new();
        let mut field_actions: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();

        if let Some(root) = raw.as_object_mut()
            && let Some(branches) = root.remove("oneOf").and_then(|value| match value {
                serde_json::Value::Array(items) => Some(items),
                _ => None,
            })
        {
            for branch in branches {
                let Some(mut branch_obj) = branch.as_object().cloned() else {
                    continue;
                };
                let Some(branch_props) =
                    branch_obj
                        .remove("properties")
                        .and_then(|value| match value {
                            serde_json::Value::Object(map) => Some(map),
                            _ => None,
                        })
                else {
                    continue;
                };
                let action_name = branch_props
                    .get("action")
                    .and_then(|a| a.get("const"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                if let Some(name) = &action_name {
                    action_names.push(name.clone());
                }
                for (key, mut prop_schema) in branch_props {
                    if key == "action" {
                        continue;
                    }
                    if let Some(name) = &action_name {
                        field_actions
                            .entry(key.clone())
                            .or_default()
                            .push(name.clone());
                    }
                    if key == "workspace" {
                        // Top-level `workspace` is optional in the flat schema because `status`
                        // and `reset` allow omitting it; `WorkspaceAction` enforces requiredness
                        // for `files`, `read`, `search`, `instructions`, and `prepare`.
                        if let Some(obj) = prop_schema.as_object_mut() {
                            obj.insert("type".to_string(), serde_json::json!(["string", "null"]));
                            obj.insert("minLength".to_string(), serde_json::json!(1));
                            obj.insert(
                                "description".to_string(),
                                serde_json::json!(
                                    "Workspace root directory (no symlinks). Required for files, read, search, instructions, prepare; optional for status and reset (required when reset scope is workspace)."
                                ),
                            );
                        }
                        properties.insert(key, prop_schema);
                    } else if !properties.contains_key(&key) {
                        properties.insert(key, prop_schema);
                    }
                }
            }
        }

        // Annotate action-scoped fields with which actions accept them.
        for (key, actions) in &field_actions {
            if key == "workspace" {
                continue;
            }
            if let Some(prop_obj) = properties
                .get_mut(key)
                .and_then(serde_json::Value::as_object_mut)
            {
                let scope_note = format!("[actions: {}]", actions.join(", "));
                let updated = if key == "limit" && actions.len() > 1 {
                    prop_obj.remove("default");
                    format!(
                        "{scope_note} Max entries/matches (default 100 for files, 25 for search; max 1000)."
                    )
                } else if key == "view" && actions.len() > 1 {
                    format!(
                        "{scope_note} Detail level: compact (default) or full (files: entries[], read: all 18 metadata fields, status: full tool inventory)."
                    )
                } else {
                    let existing = prop_obj
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if existing.is_empty() {
                        scope_note
                    } else {
                        format!("{scope_note} {existing}")
                    }
                };
                prop_obj.insert("description".to_string(), serde_json::json!(updated));
            }
        }

        properties.insert(
            "action".to_string(),
            serde_json::json!({
                "type": "string",
                "enum": action_names,
                "description": "Workspace action: files, read, search, instructions, status, prepare, or reset."
            }),
        );

        let mut root_obj = serde_json::Map::new();
        root_obj.insert("type".to_string(), serde_json::json!("object"));
        root_obj.insert(
            "description".to_string(),
            serde_json::json!(
                "Unified non-source-mutating workspace tool. Select one `action` and supply only the parameters listed for that action."
            ),
        );
        root_obj.insert(
            "properties".to_string(),
            serde_json::Value::Object(properties),
        );
        root_obj.insert("required".to_string(), serde_json::json!(["action"]));
        root_obj.insert(
            "additionalProperties".to_string(),
            serde_json::Value::Bool(false),
        );
        schemars::Schema::from(root_obj)
    }
}

impl<'de> serde::Deserialize<'de> for WorkspaceParams {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let is_prepare = value
            .get("action")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|action| action == "prepare");
        let action = WorkspaceAction::deserialize(value).map_err(|error| {
            let text = error.to_string();
            D::Error::custom(if is_prepare && text.starts_with("unknown field") {
                format!(
                    "{text}. Unit inputs are not a request parameter: the server reads them from its own configuration (--unit-inputs PATH or RMC_UNIT_INPUTS, written by rmc-input-capture)"
                )
            } else {
                text
            })
        })?;
        Ok(Self(action))
    }
}

#[cfg(test)]
#[path = "../tests/workspace_params_tests.rs"]
mod tests;
