//! Navigation/read-view tool parameter structs.

use rmc_graph_view::{ExportsKind, ViewOptions};

use crate::params::CrateTargetKind;

const KNOWN_TARGET_KINDS: [&str; 7] =
    ["lib", "bin", "example", "test", "bench", "build", "unknown"];

#[derive(Debug, schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ObserveParams {
    #[schemars(description = "Workspace root directory.")]
    pub workspace: String,
    #[schemars(description = "Typed observe read-view lens request.")]
    pub request: ObserveRequest,
}

impl<'de> serde::Deserialize<'de> for ObserveParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        use serde_json::{Map, Value};

        let mut top = Map::<String, Value>::deserialize(deserializer)?;

        for key in top.keys() {
            if !matches!(key.as_str(), "workspace" | "directory" | "request") {
                return Err(D::Error::unknown_field(key, &["workspace", "request"]));
            }
        }

        let top_workspace = top.remove("workspace");
        let top_directory = top.remove("directory");
        let top_root = match (top_workspace, top_directory) {
            (Some(_), Some(_)) => {
                return Err(D::Error::custom(
                    "duplicate workspace root: supply only top-level `workspace`, not both `workspace` and `directory`",
                ));
            }
            (Some(value), None) | (None, Some(value)) => {
                Some(String::deserialize(value).map_err(D::Error::custom)?)
            }
            (None, None) => None,
        };

        let mut request_value = top
            .remove("request")
            .ok_or_else(|| D::Error::missing_field("request"))?;

        // Server-side v2 compatibility: accept legacy `request.params.directory` ONLY when neither
        // top-level root key (`workspace` or `directory`) is present. Reject two roots even when
        // their values agree. Never accept nested `request.params.workspace`.
        let nested_directory = request_value
            .as_object_mut()
            .and_then(|req| req.get_mut("params"))
            .and_then(Value::as_object_mut)
            .and_then(|params| params.remove("directory"));

        let workspace = match (top_root, nested_directory) {
            (Some(top_ws), Some(nested_val)) => {
                if nested_val.as_str().is_some_and(|nested| nested != top_ws) {
                    return Err(D::Error::custom(
                        "conflicting workspace roots: top-level workspace and legacy `request.params.directory` disagree; supply only top-level `workspace`",
                    ));
                }
                return Err(D::Error::custom(
                    "duplicate workspace root: supply only top-level `workspace`, not also legacy `request.params.directory`",
                ));
            }
            (Some(top_ws), None) => top_ws,
            (None, Some(nested_val)) => {
                String::deserialize(nested_val).map_err(D::Error::custom)?
            }
            (None, None) => return Err(D::Error::missing_field("workspace")),
        };

        let request = ObserveRequest::deserialize(request_value).map_err(D::Error::custom)?;
        Ok(Self { workspace, request })
    }
}

impl ObserveParams {
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn directory(&self) -> &str {
        &self.workspace
    }
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(
    tag = "lens",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ObserveRequest {
    Goto(GotoParams),
    Zoom(ZoomParams),
    ShowBody(ShowBodyParams),
    ShowCallers(ShowCallersParams),
    FollowTrail(FollowTrailParams),
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct ReadViewOptionsParams {
    // On-point slice 6b (defect `10 I-4`): the schema gives the accepted kinds as an enum, the
    // values the server checks (an unknown kind is refused with the accepted list).
    #[schemars(
        description = "Map-pane crate target kinds (default lib, bin): the pane lists the crates of the focus's edges with these kinds, and always the focus's own crate, whatever its kind.",
        with = "Option<Vec<crate::params::CrateTargetKind>>"
    )]
    #[serde(default)]
    pub include_target_kinds: Option<Vec<String>>,
    #[schemars(description = "Prior map-pane key for reuse.")]
    #[serde(default)]
    pub known_map_pane_key: Option<String>,
    #[schemars(
        description = "Response preset. Omitted: the default view — up to 10 neighbors (no siblings), 10 trail rows, 12 callers and 12 callees, 25 exports, the whole body, no map pane. overview: the same lists, with a body cut at 32 lines and a cursor to the rest. inspect: 12 neighbors (with siblings), 12 trail rows, 24 call sites, 50 exports, and the map pane. debug: every list whole (with siblings), the map pane, call trees, coverage detail, and the tools' internal accounting (typed call sites, proof flags, salience counters). The aliases minimal, compact and full mean overview, inspect and debug. No preset shows node ids: `ids` and `debug` do. A cut list says how to get the rest (`hint`, or `next_step`)."
    )]
    #[serde(default)]
    pub detail: Option<ReadViewDetailParam>,
    #[schemars(
        description = "Include the map pane (default false; true for detail=inspect and detail=debug, not for debug: true). An included pane carries its reuse `key`, the crate `target_kinds` it lists, and how many crates those kinds hid (`crates_hidden_by_target_kind`)."
    )]
    #[serde(default)]
    pub include_map_pane: Option<bool>,
    #[schemars(
        description = "Include module exports (default true on goto/zoom; opt-in on follow_trail unless this, exports_limit, or detail=inspect|debug is set)."
    )]
    #[serde(default)]
    pub include_exports: Option<bool>,
    #[schemars(
        description = "Max module exports serialized (default 25 on goto/zoom, inspect 50, debug all; at most 512, a larger value is clamped with a request_notice). follow_trail omits exports unless this, include_exports=true, or detail=inspect|debug is set; a cut list gives `exports_page.hint`."
    )]
    #[serde(default)]
    pub exports_limit: Option<usize>,
    #[schemars(
        description = "Max neighbor slots of each kind (default 10, inspect 12, debug all; at most 512, a larger value is clamped with a request_notice). show_body, show_callers and follow_trail list neighbors only when this or include_siblings=true is set (or with detail=inspect|debug). Neighbors come by kind, each kind with up to this many rows: the parent, the children (modules, then items), the enum variants and the struct fields (in source order), the impls of a trait, the re-exports, and (with include_siblings=true or detail=inspect|debug) the siblings."
    )]
    #[serde(default)]
    pub neighbor_limit: Option<usize>,
    #[schemars(
        description = "Include sibling items in neighbors (default false; true on detail=inspect|debug; explicit false wins)."
    )]
    #[serde(default)]
    pub include_siblings: Option<bool>,
    #[schemars(
        description = "Max trail slots of an unpaged follow_trail (default 10, at most 512); a cut trail gives `trail_page.next_step`, the paged request for the rest. With offset and no limit it sets the page size (a request_notice says so)."
    )]
    #[serde(default)]
    pub trail_limit: Option<usize>,
    #[schemars(
        description = "Max callers and max callees of an unpaged show_callers (default 12, at most 512); a cut list gives `callers_page.next_step` (or `callees_page.next_step`), the paged request for the rest. With list (or offset) and no limit it sets the page size (a request_notice says so)."
    )]
    #[serde(default)]
    pub callsite_limit: Option<usize>,
    #[schemars(
        description = "Include recursive caller/callee trees for depth > 1. Trees are never paged: with list and no offset/limit the trees are answered (list is not applied, with a request_notice); with offset or limit it is refused."
    )]
    #[serde(default)]
    pub include_call_trees: Option<bool>,
    #[schemars(
        description = "Max source lines of an unpaged body (at most 2000; a larger value is clamped, with a request_notice). show_body gives a cursor to the lines after the cut. On zoom in to a function, it attaches the body."
    )]
    #[serde(default)]
    pub body_line_limit: Option<u32>,
    #[schemars(
        description = "Coverage detail: the whole `coverage` block, the focal node's own semantic_facts and callgraph.semantic_coverage.gaps (default false; true for detail=debug; an explicit false wins over every preset). The claims of the focus's whole file and each claim's census come with detail=debug or debug: true. Without it `coverage` and `callgraph.semantic_coverage` summarize state and gap_count."
    )]
    #[serde(default)]
    pub include_coverage: Option<bool>,
    #[schemars(
        description = "Include test code in callers, map_pane metrics, and the callers, references and importers trails (default false)."
    )]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(
        description = "Include example/bench code in callers, map_pane metrics, and the callers, references and importers trails (default false)."
    )]
    #[serde(default)]
    pub include_examples: Option<bool>,
    #[schemars(
        description = "Node-id style: hidden (default, also with detail=debug), short (8-hex), or full (64-hex)."
    )]
    #[serde(default)]
    pub ids: Option<ReadViewIdStyleParam>,
    #[schemars(
        description = "`debug: true` (not `detail: debug`): full 64-hex node ids, and the internal accounting of `detail: debug` (default false)."
    )]
    #[serde(default)]
    pub debug: Option<bool>,
}

/// Explicit user-facing observe detail presets. Deliberately carries NO
/// `Default`: an omitted `detail` is `None` and maps to the overview-level
/// defaults. The Rust variant names retain the original implementation terms
/// to avoid churn; the primary wire/schema names are `overview`, `inspect`,
/// and `debug`. `minimal`, `compact`, and `full` remain deserialize-only
/// compatibility aliases.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
pub enum ReadViewDetailParam {
    #[serde(rename = "debug", alias = "full")]
    #[schemars(rename = "debug")]
    Full,
    #[serde(rename = "inspect", alias = "compact")]
    #[schemars(rename = "inspect")]
    Compact,
    #[serde(rename = "overview", alias = "minimal")]
    #[schemars(rename = "overview")]
    Minimal,
}

/// User-facing raw node-id rendering style for read-view responses.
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
pub enum ReadViewIdStyleParam {
    #[default]
    Hidden,
    Short,
    Full,
}

impl ReadViewOptionsParams {
    pub fn to_view_options(&self) -> Result<ViewOptions, String> {
        let include_target_kinds = self
            .include_target_kinds
            .as_ref()
            .map(|kinds| {
                kinds
                    .iter()
                    .map(|kind| kind.to_ascii_lowercase())
                    .collect::<Vec<_>>()
            })
            .map(|normalized| {
                let invalid = normalized
                    .iter()
                    .filter(|kind| !KNOWN_TARGET_KINDS.contains(&kind.as_str()))
                    .cloned()
                    .collect::<Vec<_>>();
                if !invalid.is_empty() {
                    return Err(format!("unknown target kind(s): {}", invalid.join(", ")));
                }
                Ok(normalized)
            })
            .transpose()?;

        Ok(
            ViewOptions::new(include_target_kinds, self.known_map_pane_key.clone()).with_roles(
                self.include_tests.unwrap_or(false),
                self.include_examples.unwrap_or(false),
            ),
        )
    }
}

#[derive(
    Debug, Default, Clone, serde::Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq, Eq,
)]
#[serde(deny_unknown_fields)]
pub struct NavigationTargetParams {
    #[schemars(description = "Qualified item/module/crate name (exclusive with file/node_id).")]
    #[serde(default)]
    pub qualified_name: Option<String>,
    #[schemars(description = "Workspace-relative file path (optional byte_start/byte_end).")]
    #[serde(default)]
    pub file: Option<String>,
    #[schemars(description = "Byte start for file-span target (requires file and byte_end).")]
    #[serde(default)]
    pub byte_start: Option<u32>,
    #[schemars(description = "Byte end for file-span target (requires file and byte_start).")]
    #[serde(default)]
    pub byte_end: Option<u32>,
    #[schemars(
        description = "1-based first line of a file target (with file). Alone with line_end it targets the innermost item of those lines; with byte_start/byte_end the lines must be the lines of that span, so a location of any response (file, line_start, line_end, byte_start, byte_end) can be sent back as it is."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_start: Option<u32>,
    #[schemars(description = "1-based last line of a file target (default: line_start).")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_end: Option<u32>,
    #[schemars(
        description = "64-hex node id or unique >=8-hex prefix (exclusive with name/file)."
    )]
    #[serde(default)]
    pub node_id: Option<String>,
}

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
pub enum ExportsKindParam {
    /// All exports visible from the module (declared items + re-exports).
    #[default]
    All,
    /// Only the module's own `pub use` lines (consumer-independent). On-point slice 6b (defect
    /// `10 I-6`): named `pub_use`, so the filter does not share the word `declared` with the row
    /// value `binding_kind: declared` (an item the module defines); `declared` is still accepted.
    #[serde(rename = "pub_use", alias = "declared")]
    Declared,
    /// Only re-exported bindings visible to the consumer.
    Reexports,
}

impl ExportsKindParam {
    #[must_use]
    pub fn to_exports_kind(self) -> ExportsKind {
        match self {
            Self::All => ExportsKind::All,
            Self::Declared => ExportsKind::Declared,
            Self::Reexports => ExportsKind::Reexports,
        }
    }
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GotoParams {
    #[serde(flatten)]
    pub target: NavigationTargetParams,
    #[schemars(
        description = "Context token budget: the most `token_cost` (compact JSON bytes / 4) of the response. It never trims or shrinks the view: the finished response is checked, and a response above the budget is refused with its size (`view too large: N tokens`); a budget of N returns it."
    )]
    #[serde(default)]
    pub budget: Option<usize>,
    #[schemars(
        description = "After a source edit, answer at once from the last published snapshot while the background rebuild runs, instead of waiting up to RMC_AUTO_BUILD_TIMEOUT_SECS (25 s) for it (default false). Every answer read from a snapshot older than the workspace carries a `stale_answer` diagnostic with the changed files and the rebuild state; `show_body` of a changed file is refused (`body_file_changed`)."
    )]
    #[serde(default)]
    pub allow_stale_snapshot: Option<bool>,
    #[schemars(
        description = "Consumer module/crate for export visibility (rejected with pub_use)."
    )]
    #[serde(default)]
    pub exports_consumer: Option<String>,
    #[schemars(
        description = "Export filter: all (default), pub_use (alias: declared), or reexports."
    )]
    #[serde(default)]
    pub exports_kind: Option<ExportsKindParam>,
    #[serde(flatten)]
    pub view_options: ReadViewOptionsParams,
}

#[derive(Debug, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ZoomDirectionParam {
    In,
    Out,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ZoomParams {
    #[schemars(description = "Zoom direction: in or out.")]
    pub direction: ZoomDirectionParam,
    #[serde(flatten)]
    pub target: NavigationTargetParams,
    #[schemars(
        description = "Context token budget: the most `token_cost` (compact JSON bytes / 4) of the response. It never trims or shrinks the view: the finished response is checked, and a response above the budget is refused with its size (`view too large: N tokens`); a budget of N returns it."
    )]
    #[serde(default)]
    pub budget: Option<usize>,
    #[schemars(
        description = "After a source edit, answer at once from the last published snapshot while the background rebuild runs, instead of waiting up to RMC_AUTO_BUILD_TIMEOUT_SECS (25 s) for it (default false). Every answer read from a snapshot older than the workspace carries a `stale_answer` diagnostic with the changed files and the rebuild state; `show_body` of a changed file is refused (`body_file_changed`)."
    )]
    #[serde(default)]
    pub allow_stale_snapshot: Option<bool>,
    #[serde(flatten)]
    pub view_options: ReadViewOptionsParams,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowBodyParams {
    #[serde(flatten)]
    pub target: NavigationTargetParams,
    #[schemars(
        description = "Context token budget: the most `token_cost` (compact JSON bytes / 4) of the response. It never trims or shrinks the view: the finished response is checked, and a response above the budget is refused with its size (`view too large: N tokens`); a budget of N returns it."
    )]
    #[serde(default)]
    pub budget: Option<usize>,
    #[schemars(
        description = "After a source edit, answer at once from the last published snapshot while the background rebuild runs, instead of waiting up to RMC_AUTO_BUILD_TIMEOUT_SECS (25 s) for it (default false). Every answer read from a snapshot older than the workspace carries a `stale_answer` diagnostic with the changed files and the rebuild state; `show_body` of a changed file is refused (`body_file_changed`)."
    )]
    #[serde(default)]
    pub allow_stale_snapshot: Option<bool>,
    #[schemars(
        description = "Opaque continuation cursor from a prior show_body response (a paged one, or a body cut by its line limit). Send it alone: it keeps the target and the page size; a target, line_offset, line_limit, or body_line_limit next to it is refused (cursor_conflict). A cursor of another lens is refused with the lens that made it."
    )]
    #[serde(default)]
    pub cursor: Option<String>,
    #[schemars(
        description = "Zero-based line offset within body (enables paging, default 0); an offset at or past the last line is refused with the valid range."
    )]
    #[serde(default)]
    pub line_offset: Option<u32>,
    #[schemars(
        description = "Paged line count (default 128, max 512, 64 KiB cap; exclusive with body_line_limit)."
    )]
    #[serde(default)]
    pub line_limit: Option<u32>,
    #[serde(flatten)]
    pub view_options: ReadViewOptionsParams,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowCallersParams {
    #[serde(flatten)]
    pub target: NavigationTargetParams,
    #[schemars(
        description = "Caller/callee expansion depth (default 1, 1 to 8, >1 requires include_call_trees=true). 1 lists direct callers and callees; each level above 1 adds a call-tree level when include_call_trees is true. 0 is refused; >8 is clamped to 8 with a request_notice."
    )]
    #[serde(default)]
    pub depth: Option<u32>,
    #[schemars(
        description = "Context token budget: the most `token_cost` (compact JSON bytes / 4) of the response. It never trims or shrinks the view: the finished response is checked, and a response above the budget is refused with its size (`view too large: N tokens`); a budget of N returns it."
    )]
    #[serde(default)]
    pub budget: Option<usize>,
    #[schemars(
        description = "After a source edit, answer at once from the last published snapshot while the background rebuild runs, instead of waiting up to RMC_AUTO_BUILD_TIMEOUT_SECS (25 s) for it (default false). Every answer read from a snapshot older than the workspace carries a `stale_answer` diagnostic with the changed files and the rebuild state; `show_body` of a changed file is refused (`body_file_changed`)."
    )]
    #[serde(default)]
    pub allow_stale_snapshot: Option<bool>,
    #[schemars(
        description = "Opaque continuation cursor from a prior paged show_callers response. Send it alone: it keeps the target, list, depth, limit, every filter (caller_crate, include_references, caller_target_kinds, callee_target_kinds, include_tests, include_examples) and the view options (detail, include_map_pane, include_target_kinds, include_exports, exports_limit, neighbor_limit, include_siblings, include_coverage, ids, debug) of the first page; any of them, offset, callsite_limit, or include_call_trees next to it is refused (cursor_conflict). budget, allow_stale_snapshot and known_map_pane_key may go with it."
    )]
    #[serde(default)]
    pub cursor: Option<String>,
    #[schemars(
        description = "Call list to page: callers or callees (default callers when offset or limit is sent, with a request_notice)."
    )]
    #[serde(default)]
    pub list: Option<CallListParam>,
    #[schemars(description = "Zero-based item offset (enables paging).")]
    #[serde(default)]
    pub offset: Option<u32>,
    #[schemars(description = "Paged item count (default 50, max 512, 64 KiB cap).")]
    #[serde(default)]
    pub limit: Option<u32>,
    #[schemars(
        description = "Caller Cargo target-kind allowlist, matched against each caller's home kinds: the kinds of its production copies (lib, bin, example, ...), or test when the caller exists only in test builds (cfg(test) code, test targets). So [\"test\"] selects test-only callers and [\"lib\"] library callers; a row still lists every kind it is compiled in."
    )]
    #[serde(default)]
    pub caller_target_kinds: Option<Vec<CrateTargetKind>>,
    #[schemars(description = "Callee Cargo target-kind allowlist.")]
    #[serde(default)]
    pub callee_target_kinds: Option<Vec<CrateTargetKind>>,
    #[schemars(
        description = "Caller owning crate name filter (a crate name, not a package name); an unknown name is refused with the crate names it can mean."
    )]
    #[serde(default)]
    pub caller_crate: Option<String>,
    #[schemars(description = "Include non-call references (default false).")]
    #[serde(default)]
    pub include_references: Option<bool>,
    #[serde(flatten)]
    pub view_options: ReadViewOptionsParams,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CallListParam {
    Callers,
    Callees,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TrailKindParam {
    ReExportChain,
    Callers,
    Callees,
    References,
    Importers,
    Dependencies,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum TrailStepParam {
    #[schemars(description = "Jump to a new target.")]
    Goto {
        #[serde(flatten)]
        target: NavigationTargetParams,
    },
    #[schemars(description = "Zoom in one scale.")]
    ZoomIn,
    #[schemars(description = "Zoom out one scale.")]
    ZoomOut,
    #[schemars(description = "Attach source body.")]
    ShowBody,
    #[schemars(
        description = "Attach callers/callees at depth (1 to 8, >1 requires include_call_trees=true). 0 is refused; >8 is clamped to 8; each level above 1 adds a call-tree level using this step's or the request's include_call_trees."
    )]
    ShowCallers {
        depth: u32,
        #[schemars(
            description = "Render this step's call trees (defaults to request's include_call_trees)."
        )]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        include_call_trees: Option<bool>,
    },
    #[schemars(description = "Walk a graph hyperedge.")]
    FollowTrail {
        kind: TrailKindParam,
        #[schemars(description = "Roll up references per consumer module (references kind only).")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_by_module: Option<bool>,
    },
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FollowTrailParams {
    #[serde(flatten)]
    pub target: NavigationTargetParams,
    #[schemars(
        description = "Ordered navigation/trail steps from the starting target. Every step's result is kept: the response's `steps` has one record per view, and `result_at` says where its result is: `response` (the top-level body, callgraph or trail, which no later step replaced), `step` (in the record: a later step of its kind replaced it, or a goto or zoom left its view), or `count_only` (the neighbors of a view a later goto or zoom left). A goto or zoom starts a new view, which keeps nothing of the one before. The status covers every returned result. The callers, references and importers trails apply the role filter (include_tests, include_examples)."
    )]
    #[serde(default)]
    pub steps: Vec<TrailStepParam>,
    #[schemars(
        description = "Context token budget: the most `token_cost` (compact JSON bytes / 4) of the response. It never trims or shrinks the view: the finished response is checked, and a response above the budget is refused with its size (`view too large: N tokens`); a budget of N returns it."
    )]
    #[serde(default)]
    pub budget: Option<usize>,
    #[schemars(
        description = "After a source edit, answer at once from the last published snapshot while the background rebuild runs, instead of waiting up to RMC_AUTO_BUILD_TIMEOUT_SECS (25 s) for it (default false). Every answer read from a snapshot older than the workspace carries a `stale_answer` diagnostic with the changed files and the rebuild state; `show_body` of a changed file is refused (`body_file_changed`)."
    )]
    #[serde(default)]
    pub allow_stale_snapshot: Option<bool>,
    #[schemars(
        description = "Opaque continuation cursor from a prior paged follow_trail response. Send it alone: it keeps the target, steps, limit, include_tests, include_examples and the view options (detail, include_map_pane, include_target_kinds, include_exports, exports_limit, neighbor_limit, include_siblings, include_coverage, ids, debug) of the first page; any of them, offset, or trail_limit next to it is refused (cursor_conflict). budget, allow_stale_snapshot and known_map_pane_key may go with it."
    )]
    #[serde(default)]
    pub cursor: Option<String>,
    #[schemars(description = "Zero-based item offset (enables paging).")]
    #[serde(default)]
    pub offset: Option<u32>,
    #[schemars(description = "Paged item count (default 50, max 512, 64 KiB cap).")]
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(flatten)]
    pub view_options: ReadViewOptionsParams,
}

#[cfg(test)]
#[path = "../tests/navigate_params_tests.rs"]
mod tests;
