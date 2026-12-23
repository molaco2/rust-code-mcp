//! Cross-family helpers shared by the graph endpoint families.
//!
//! Pagination, snapshot opening, error mapping, JSON serialization, and a
//! handful of small parsing/range helpers that more than one endpoint
//! family needs. Each family's own module (`core`, future surface/audits/
//! similarity/codemap modules) re-imports these via `use
//! crate::response::*;`.

use std::path::PathBuf;

use rmcp::{
    ErrorData as McpError,
    model::{CallToolResult, ContentBlock},
};
use serde::Serialize;

use crate::params::ListPaginationParams;
use rmc_graph_model::{ItemKind, NodeId, NodeKind};
use rmc_graph_query::model::OverlapScope;
use rmc_graph_store::{OpenedSnapshot, WorkspaceGraphStore, open_current};
use rmc_runtime::{ReadFreshness, RuntimeState, SetupReason, SetupRequired};

pub const DEFAULT_LIST_LIMIT: usize = 50;

#[derive(Debug, Clone, Copy)]
pub struct ListPage {
    pub offset: usize,
    pub limit: usize,
    pub summary: bool,
}

#[derive(Debug, Serialize, Clone, Copy, Default)]
pub struct ListMeta {
    pub total_match_count: usize,
    pub offset: usize,
    pub limit: usize,
    pub summary: bool,
    pub returned_match_count: usize,
    /// On-point slice 5 (defect `01 I-10`): a next page exists (set by the lists that can say
    /// so: `by_content`, `cluster`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
    /// On-point slice 5 (defects `01 I-10`, `03 I-5`): `total_match_count` counts only the
    /// matches that a bounded read reached; more can exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_is_lower_bound: Option<bool>,
    /// Track 6 (`15 I-13`): comparator-co-located deterministic sort order projected onto
    /// `WirePage::order_by`.
    #[serde(skip)]
    pub order_by: Option<&'static str>,
}

impl ListMeta {
    /// Set `has_more` from the page and the total: rows after this page, or a total that is only
    /// a lower bound. A zero-row page (such as a `limit: 0` count-only probe, or an offset past
    /// the end) cannot advance (`next == offset`), so it never sets `has_more = true`.
    pub fn with_has_more(mut self, total_is_lower_bound: bool) -> Self {
        let next = self.offset.saturating_add(self.returned_match_count);
        self.has_more = Some(
            self.returned_match_count > 0
                && (next < self.total_match_count || total_is_lower_bound),
        );
        if total_is_lower_bound {
            self.total_is_lower_bound = Some(true);
        }
        self
    }

    /// Record the verified sort order projected onto `WirePage::order_by`.
    pub fn with_order_by(mut self, order_by: &'static str) -> Self {
        self.order_by = Some(order_by);
        self
    }
}

/// Computation status for an expensive read. This is intentionally separate
/// from pagination: a fully-computed result may still return one output page,
/// while a capped computation may happen to fit in that page.
#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadWorkStatus {
    Full,
    Partial,
    Capped,
    Skipped,
    Refused,
}

/// Shared work accounting for canonical expensive reads. The computation status is sent as
/// `scan` (`full`, `partial`, `capped`, `skipped`, `refused`), so it does not look like a second
/// response status next to the envelope `status`.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ReadWorkReport {
    #[serde(rename = "scan")]
    pub status: ReadWorkStatus,
    pub estimate_only: bool,
    /// Unit used by every estimate, cap, and completed-work count in this
    /// report. Output items/pages are never a computation unit.
    pub scan_unit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_scan_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_candidate_pairs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_scan_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_scored_pairs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_emitted_edges: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scanned_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scored_pairs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emitted_edges: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

pub fn list_page(params: &ListPaginationParams) -> ListPage {
    ListPage {
        offset: params.offset.unwrap_or(0),
        limit: params.limit.unwrap_or(DEFAULT_LIST_LIMIT),
        summary: params.summary.unwrap_or(false),
    }
}

pub fn page_list<T>(items: Vec<T>, page: ListPage) -> (ListMeta, Vec<T>) {
    let total_match_count = items.len();
    let paged: Vec<T> = items
        .into_iter()
        .skip(page.offset)
        .take(page.limit)
        .collect();
    let meta = ListMeta {
        total_match_count,
        offset: page.offset,
        limit: page.limit,
        summary: page.summary,
        returned_match_count: paged.len(),
        ..ListMeta::default()
    };
    (meta, paged)
}

pub fn clear_locations_for_summary<T>(
    items: &mut [T],
    summary: bool,
    mut clear: impl FnMut(&mut T),
) {
    if summary {
        for item in items {
            clear(item);
        }
    }
}

/// Readiness state a graph-backed read refuses on. Both are EXPECTED runtime state,
/// never a malformed request, so both are answered with a normal tool result.
#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessStatus {
    RequiresSetup,
    Stale,
}

/// Actionable next step returned in readiness refusals and diagnostics.
///
/// MCP-callable steps serialize as `{"tool": "...", "arguments": {...}}` so a client can
/// forward them verbatim to `tools/call`; host-side CLI steps (not MCP tools) serialize as a
/// stable string token such as `"capture_unit_inputs"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SetupAction {
    ToolCall {
        tool: &'static str,
        arguments: serde_json::Value,
    },
    HostAction(&'static str),
}

impl SetupAction {
    pub fn workspace_prepare(workspace: &str) -> Self {
        Self::ToolCall {
            tool: "workspace",
            arguments: serde_json::json!({
                "workspace": workspace,
                "action": "prepare",
            }),
        }
    }

    pub fn workspace_prepare_bm25(workspace: &str, force_rebuild: bool) -> Self {
        let arguments = if force_rebuild {
            serde_json::json!({
                "workspace": workspace,
                "action": "prepare",
                "target": "bm25",
                "force_rebuild": true,
            })
        } else {
            serde_json::json!({
                "workspace": workspace,
                "action": "prepare",
                "target": "bm25",
            })
        };
        Self::ToolCall {
            tool: "workspace",
            arguments,
        }
    }

    pub fn workspace_prepare_embeddings(workspace: &str, profile: Option<&str>) -> Self {
        let arguments = match profile {
            Some(profile) => serde_json::json!({
                "workspace": workspace,
                "action": "prepare",
                "embed_items": true,
                "embedding_profile": profile,
            }),
            None => serde_json::json!({
                "workspace": workspace,
                "action": "prepare",
                "embed_items": true,
            }),
        };
        Self::ToolCall {
            tool: "workspace",
            arguments,
        }
    }

    pub fn host_action(action: &'static str) -> Self {
        Self::HostAction(action)
    }

    /// The prepare step that works for a request (on-point slice 2, proposal 8.5): a request that
    /// reads vectors (`embedding_profile` is its profile) gets `embed_items: true` and that
    /// profile, because a plain prepare gives it no vectors for new items, and a prepare without
    /// the profile would use the default local model. Any other request gets the plain prepare.
    pub fn workspace_prepare_for(workspace: &str, embedding_profile: Option<&str>) -> Self {
        match embedding_profile {
            Some(profile) => Self::workspace_prepare_embeddings(workspace, Some(profile)),
            None => Self::workspace_prepare(workspace),
        }
    }
}

/// The single structured cause carried by a [`ReadinessRefusal`]. Variant names mirror
/// the `discover` diagnostic family (`requires_hypergraph` / `stale_snapshot` /
/// `read_freshness_refusal`) so one client branch reads every surface.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadinessDiagnostic {
    RequiresHypergraph {
        setup_action: SetupAction,
        message: String,
    },
    StaleSnapshot {
        setup_action: SetupAction,
        /// Absent when the refusing seam knows the snapshot is stale but not which
        /// fingerprints disagree.
        #[serde(skip_serializing_if = "Option::is_none")]
        snapshot_fingerprint: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_fingerprint: Option<String>,
        message: &'static str,
    },
    ReadFreshnessRefusal {
        session_freshness: ReadFreshness,
        setup_action: SetupAction,
        message: &'static str,
    },
    /// The host-configured build inputs are missing or unusable (P11-D9): run the capture command, which writes the
    /// unit-input file at `expected_path`. `reason` is one of `missing_inputs`, `invalid_inputs`, `sources_changed`, or
    /// `inputs_recaptured` (the file holds a new capture: no capture is needed, `workspace(action="prepare")` is the next step).
    RequiresUnitInputs {
        capture_command: String,
        expected_path: String,
        reason: String,
        message: String,
        /// The capture step, its paths and the new files (on-point slice 4b); absent after a recapture.
        #[serde(skip_serializing_if = "Option::is_none")]
        capture: Option<CaptureStep>,
    },
    /// No snapshot exists yet, and its first build, which runs in the background, did not finish
    /// within the wait of this call (on-point slice 2). The build goes on and publishes; a later
    /// call, or `workspace(action="prepare")`, which waits for it, answers.
    AutoPrepareTimedOut {
        setup_action: SetupAction,
        timeout_secs: u64,
        message: String,
    },
    /// `show_body` on a stale snapshot whose body file itself changed (on-point slice 2): the
    /// graph span no longer fits the file, so the text is not shown. The body of an unchanged
    /// file is served, marked stale.
    BodyFileChanged {
        file: String,
        setup_action: SetupAction,
        message: String,
    },
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// The host step that writes the unit inputs (on-point slice 4b): the command line to run, its
/// `--workspace` and `--output` paths, the Cargo plan trigger when automatic source refresh could
/// not proceed (Phase 4), and any Rust source files of the workspace that the published snapshot
/// does not hold. The server never runs it: the default build links no capture code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaptureStep {
    /// The whole command line (`rmc-input-capture --workspace <W> --output <P>`).
    pub command: String,
    /// Its `--workspace` path.
    pub workspace: String,
    /// Its `--output` path: the unit-input file the server reads.
    pub output: String,
    /// The Cargo plan input or sidecar reason that blocked automatic process-free source refresh
    /// (e.g. `plan input changed: Cargo.toml`), when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_trigger: Option<String>,
    /// The new source files, sorted, at most [`rmc_runtime::DRIFT_FILE_CAP`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub new_files: Vec<String>,
    /// Every new source file, the listed ones too.
    #[serde(skip_serializing_if = "is_zero")]
    pub new_file_count: usize,
}

impl CaptureStep {
    /// The capture step of `setup`, with `new_files` of `new_file_count`; `None` when the file
    /// holds a new capture already (`inputs_recaptured`: `workspace(action="prepare")` is next).
    pub fn of(
        setup: &SetupRequired,
        new_files: Vec<String>,
        new_file_count: usize,
    ) -> Option<Self> {
        if matches!(setup.reason, SetupReason::InputsRecaptured(_)) {
            return None;
        }
        Some(Self {
            command: setup.capture_command(),
            workspace: setup.workspace.display().to_string(),
            output: setup.expected_path.display().to_string(),
            plan_trigger: setup.reason.plan_trigger().map(str::to_owned),
            new_files,
            new_file_count,
        })
    }
}

/// Retry guidance for a stale read, in structured fields instead of prose.
#[derive(Debug, Serialize)]
pub struct StaleRetry {
    /// Request option that serves the stale snapshot instead of refusing it.
    pub allow_stale_snapshot: bool,
    /// What that option still guarantees.
    pub scope: &'static str,
}

/// THE shared missing/stale answer for every graph-backed read (TM-01/TM-02).
///
/// A valid call made while the published graph is missing or stale is expected runtime
/// state, so it is answered with a normal tool result carrying `status`, `setup_action`,
/// and `workspace_root` — the shape `discover.workspace_overview` already returned —
/// instead of a transport-level `McpError`. RPC errors stay reserved for malformed
/// requests. `diagnostics` holds exactly one cause so a stale reason is serialized once.
#[derive(Debug, Serialize)]
pub struct ReadinessRefusal {
    pub status: ReadinessStatus,
    pub workspace_root: String,
    pub setup_action: SetupAction,
    pub diagnostics: Vec<ReadinessDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<StaleRetry>,
}

/// The setup result behind `error` when it is (or wraps) the runtime policy's [`SetupRequired`] or the graph build's
/// [`BuildSetupRequired`] backstop. Checked before any `format!` of the error, which would lose its type.
pub fn unit_inputs_refusal(
    runtime: &RuntimeState,
    workspace_root: &str,
    error: &anyhow::Error,
) -> Option<ReadinessRefusal> {
    if let Some(setup) = error.downcast_ref::<SetupRequired>() {
        return Some(ReadinessRefusal::requires_unit_inputs(
            workspace_root,
            setup,
        ));
    }
    // Typed changed inputs (a new source without a declared probe, a recaptured file): the same setup result.
    if error
        .downcast_ref::<rmc_graph_build::InputsChanged>()
        .is_some()
    {
        let workspace = runtime
            .admit_workspace(std::path::Path::new(workspace_root))
            .ok()?;
        return Some(ReadinessRefusal::requires_unit_inputs(
            workspace_root,
            &runtime.setup_of(&workspace, error)?,
        ));
    }
    let backstop = error.downcast_ref::<rmc_graph_build::BuildSetupRequired>()?;
    let workspace = runtime
        .admit_workspace(std::path::Path::new(&backstop.workspace))
        .ok()?;
    Some(ReadinessRefusal::requires_unit_inputs(
        workspace_root,
        &runtime.setup_required(&workspace, SetupReason::MissingInputs),
    ))
}

impl ReadinessRefusal {
    /// No snapshot has ever been published for this workspace.
    pub fn requires_hypergraph(workspace_root: impl Into<String>) -> Self {
        Self::requires_hypergraph_with_reason(workspace_root, None)
    }

    /// No usable snapshot is available for this workspace, forwarding the
    /// underlying readiness or auto-prepare error when present.
    pub fn requires_hypergraph_with_reason(
        workspace_root: impl Into<String>,
        reason: Option<&str>,
    ) -> Self {
        let workspace_root = workspace_root.into();
        let setup_action = SetupAction::workspace_prepare(&workspace_root);
        let message = reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "no hypergraph snapshot for this workspace".to_owned());
        Self {
            status: ReadinessStatus::RequiresSetup,
            workspace_root,
            setup_action: setup_action.clone(),
            diagnostics: vec![ReadinessDiagnostic::RequiresHypergraph {
                setup_action,
                message,
            }],
            retry: None,
        }
    }

    /// The build inputs the host configured are missing or unusable; the capture command writes them. A normal tool
    /// result, never an RPC error.
    pub fn requires_unit_inputs(workspace_root: impl Into<String>, setup: &SetupRequired) -> Self {
        Self::requires_unit_inputs_naming(workspace_root, setup, Vec::new(), 0)
    }

    /// [`Self::requires_unit_inputs`], naming the new source files that the capture must declare
    /// (on-point slice 4b; `new_file_count` counts them all).
    pub fn requires_unit_inputs_naming(
        workspace_root: impl Into<String>,
        setup: &SetupRequired,
        new_files: Vec<String>,
        new_file_count: usize,
    ) -> Self {
        let workspace_root = workspace_root.into();
        let setup_action = match setup.reason {
            SetupReason::InputsRecaptured(_) => SetupAction::workspace_prepare(&workspace_root),
            _ => SetupAction::host_action(setup.reason.next_step()),
        };
        Self {
            status: ReadinessStatus::RequiresSetup,
            workspace_root,
            setup_action,
            diagnostics: vec![ReadinessDiagnostic::RequiresUnitInputs {
                capture_command: setup.capture_command(),
                expected_path: setup.expected_path.display().to_string(),
                reason: setup.reason.code().to_owned(),
                message: setup.to_string(),
                capture: CaptureStep::of(setup, new_files, new_file_count),
            }],
            retry: None,
        }
    }

    /// A snapshot exists but its fingerprint no longer matches the workspace.
    pub fn stale_snapshot(
        workspace_root: impl Into<String>,
        snapshot_fingerprint: impl Into<String>,
        current_fingerprint: impl Into<String>,
    ) -> Self {
        Self::stale(
            workspace_root,
            Some(snapshot_fingerprint.into()),
            Some(current_fingerprint.into()),
        )
    }

    /// Stale snapshot reported by a seam that does not carry the disagreeing fingerprints.
    pub fn stale_snapshot_unfingerprinted(workspace_root: impl Into<String>) -> Self {
        Self::stale(workspace_root, None, None)
    }

    fn stale(
        workspace_root: impl Into<String>,
        snapshot_fingerprint: Option<String>,
        current_fingerprint: Option<String>,
    ) -> Self {
        let workspace_root = workspace_root.into();
        let setup_action = SetupAction::workspace_prepare(&workspace_root);
        Self {
            status: ReadinessStatus::Stale,
            workspace_root,
            setup_action: setup_action.clone(),
            diagnostics: vec![ReadinessDiagnostic::StaleSnapshot {
                setup_action,
                snapshot_fingerprint,
                current_fingerprint,
                message: "hypergraph snapshot is stale for this workspace",
            }],
            retry: Some(StaleRetry {
                allow_stale_snapshot: true,
                scope: "graph metadata only",
            }),
        }
    }

    /// The workspace has pending unrefreshed edits or an interrupted graph publication, so the
    /// last published graph must not be served until `workspace(action="prepare")` refreshes it.
    pub fn pending_or_interrupted(workspace_root: impl Into<String>) -> Self {
        let workspace_root = workspace_root.into();
        let setup_action = SetupAction::workspace_prepare(&workspace_root);
        Self {
            status: ReadinessStatus::RequiresSetup,
            workspace_root,
            setup_action: setup_action.clone(),
            diagnostics: vec![ReadinessDiagnostic::ReadFreshnessRefusal {
                session_freshness: ReadFreshness::PendingOrInterrupted,
                setup_action,
                message: "workspace has pending or interrupted edits not yet reflected in the published snapshot",
            }],
            retry: None,
        }
    }

    /// The body file of a `show_body` changed since the stale snapshot was built.
    pub fn body_file_changed(workspace_root: impl Into<String>, file: &str) -> Self {
        let workspace_root = workspace_root.into();
        let setup_action = SetupAction::workspace_prepare(&workspace_root);
        Self {
            status: ReadinessStatus::Stale,
            workspace_root,
            setup_action: setup_action.clone(),
            diagnostics: vec![ReadinessDiagnostic::BodyFileChanged {
                file: file.to_string(),
                setup_action,
                message: format!(
                    "the body file {file} changed since the published snapshot was built, so the graph span of this item no longer fits the file and its text is not shown. A source edit starts a background rebuild on the next graph call; call show_body again when it has finished, or run workspace(action=\"prepare\"), which rebuilds now. The bodies of unchanged files are served from the last snapshot, marked stale"
                ),
            }],
            retry: None,
        }
    }

    /// The same refusal with `setup_action` as its step, at the top and in its diagnostic (a
    /// semantic request names its profile and `embed_items`, on-point slice 2). A host action
    /// (the capture command) is kept.
    pub fn with_setup_action(mut self, setup_action: SetupAction) -> Self {
        if matches!(self.setup_action, SetupAction::HostAction(_)) {
            return self;
        }
        for diagnostic in &mut self.diagnostics {
            match diagnostic {
                ReadinessDiagnostic::RequiresHypergraph {
                    setup_action: step, ..
                }
                | ReadinessDiagnostic::StaleSnapshot {
                    setup_action: step, ..
                }
                | ReadinessDiagnostic::ReadFreshnessRefusal {
                    setup_action: step, ..
                }
                | ReadinessDiagnostic::AutoPrepareTimedOut {
                    setup_action: step, ..
                }
                | ReadinessDiagnostic::BodyFileChanged {
                    setup_action: step, ..
                } => *step = setup_action.clone(),
                ReadinessDiagnostic::RequiresUnitInputs { .. } => {}
            }
        }
        self.setup_action = setup_action;
        self
    }

    /// No snapshot yet, and its first build did not finish within this call's wait; the build
    /// keeps running in the background (on-point slice 2).
    pub fn auto_prepare_timed_out(
        workspace_root: impl Into<String>,
        timeout_secs: u64,
        message: impl Into<String>,
    ) -> Self {
        let workspace_root = workspace_root.into();
        let setup_action = SetupAction::workspace_prepare(&workspace_root);
        Self {
            status: ReadinessStatus::RequiresSetup,
            workspace_root,
            setup_action: setup_action.clone(),
            diagnostics: vec![ReadinessDiagnostic::AutoPrepareTimedOut {
                setup_action,
                timeout_secs,
                message: message.into(),
            }],
            retry: None,
        }
    }

    /// Serialize as the endpoint's primary (and only) JSON result block.
    pub fn into_tool_result(self) -> Result<CallToolResult, McpError> {
        json_result(&self)
    }

    /// Isolated envelope-v2 refusal payload for `discover` and `observe` (leaves
    /// [`Self::into_tool_result`] untouched for `build_codemap`, `simulate`, and `act`):
    /// emits `status: StatusFacts { answered: false, complete: false, exhaustive: false }`,
    /// `field: "workspace"`, and `fix` (in place of object `setup_action`) on each diagnostic.
    pub fn into_v2_tool_result(self) -> Result<CallToolResult, McpError> {
        let mut value = serde_json::to_value(&self)
            .map_err(|e| v2_internal_error("serialize")(anyhow::Error::from(e)))?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "status".to_owned(),
                crate::wire_shape::StatusFacts {
                    answered: false,
                    complete: false,
                    exhaustive: false,
                }
                .to_value(),
            );
            if let Some(serde_json::Value::Array(diagnostics)) = object.get_mut("diagnostics") {
                for diagnostic in diagnostics
                    .iter_mut()
                    .filter_map(serde_json::Value::as_object_mut)
                {
                    diagnostic
                        .entry("field".to_owned())
                        .or_insert_with(|| serde_json::Value::from("workspace"));
                    if let Some(step @ serde_json::Value::Object(_)) =
                        diagnostic.remove("setup_action")
                    {
                        diagnostic.entry("fix".to_owned()).or_insert(step);
                    }
                }
            }
        }
        finalize_read_v2_result(value, Vec::new(), None)
    }
}

/// Isolated envelope-v2 busy refusal payload for `discover` and `observe` (leaves
/// [`workspace_busy_refusal_result`] untouched for `build_codemap`, `simulate`, and `act`).
pub fn v2_workspace_busy_refusal_result(
    workspace_root: &str,
    message: &'static str,
) -> Result<CallToolResult, McpError> {
    finalize_read_v2_result(
        serde_json::json!({
            "status": crate::wire_shape::StatusFacts {
                answered: false,
                complete: false,
                exhaustive: false,
            },
            "code": "workspace_session_busy",
            "workspace_root": workspace_root,
            "source_state": "unchanged",
            "retryable": true,
            "message": message,
            "diagnostics": [{
                "kind": "workspace_session_busy",
                "field": "workspace",
                "message": message,
            }],
        }),
        Vec::new(),
        None,
    )
}

/// Isolated envelope-v2 recovery refusal payload for `discover` and `observe` (leaves
/// [`workspace_recovery_required_result`] untouched for `build_codemap`, `simulate`, and `act`).
pub fn v2_workspace_recovery_required_result(
    workspace_root: &str,
    message: &str,
) -> Result<CallToolResult, McpError> {
    finalize_read_v2_result(
        serde_json::json!({
            "status": crate::wire_shape::StatusFacts {
                answered: false,
                complete: false,
                exhaustive: false,
            },
            "outcome": "refused",
            "code": "recovery_required",
            "workspace_root": workspace_root,
            "source_state": "unchanged",
            "graph_refreshed": false,
            "message": message,
            "diagnostics": [{
                "kind": "recovery_required",
                "field": "workspace",
                "message": message,
            }],
        }),
        Vec::new(),
        None,
    )
}

/// Structured tool result when on-demand graph preparation finds a competing writer holding the
/// workspace OS lease.
pub fn workspace_busy_refusal_result(
    workspace_root: &str,
    message: &'static str,
) -> Result<CallToolResult, McpError> {
    json_result(&serde_json::json!({
        "status": "busy",
        "code": "workspace_session_busy",
        "workspace_root": workspace_root,
        "source_state": "unchanged",
        "retryable": true,
        "message": message,
        "diagnostics": [{
            "kind": "workspace_session_busy",
            "message": message,
        }],
    }))
}

/// Structured tool result when on-demand graph preparation detects an unrecovered `.rmc-journal`
/// transaction (in both default and `--features rust-edit` builds).
pub fn workspace_recovery_required_result(
    workspace_root: &str,
    message: &str,
) -> Result<CallToolResult, McpError> {
    json_result(&serde_json::json!({
        "status": "recovery_required",
        "outcome": "refused",
        "code": "recovery_required",
        "workspace_root": workspace_root,
        "source_state": "unchanged",
        "graph_refreshed": false,
        "message": message,
        "diagnostics": [{
            "kind": "recovery_required",
            "message": message,
        }],
    }))
}

/// Missing/stale refusal for a readiness-gated read, or `None` when the snapshot is fresh.
pub fn readiness_refusal(
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    workspace_root: &str,
) -> Option<ReadinessRefusal> {
    match &readiness.snapshot_state {
        rmc_runtime::readiness::SnapshotState::Fresh => None,
        rmc_runtime::readiness::SnapshotState::Missing => {
            Some(ReadinessRefusal::requires_hypergraph_with_reason(
                workspace_root,
                readiness.unavailable_reason(),
            ))
        }
        rmc_runtime::readiness::SnapshotState::Stale {
            current_fingerprint,
            snapshot_fingerprint,
        } => Some(ReadinessRefusal::stale_snapshot(
            workspace_root,
            snapshot_fingerprint,
            current_fingerprint,
        )),
    }
}

/// Outcome of admitting a workspace for a graph-backed read.
pub enum SnapshotAdmission {
    Ready(OpenedSnapshot),
    RequiresSetup(ReadinessRefusal),
}

pub fn admit_workspace_snapshot(
    runtime: &RuntimeState,
    directory: &str,
) -> Result<SnapshotAdmission, McpError> {
    let dir = PathBuf::from(directory);
    let workspace = runtime
        .admit_workspace(&dir)
        .map_err(internal_error("admit_workspace"))?;
    let graph_store = runtime
        .workspace_graph_store(&workspace)
        .map_err(internal_error("workspace_graph_store"))?;
    match open_current(&graph_store).map_err(internal_error("open_current"))? {
        Some(snapshot) => Ok(SnapshotAdmission::Ready(snapshot)),
        None => Ok(SnapshotAdmission::RequiresSetup(
            ReadinessRefusal::requires_hypergraph(directory),
        )),
    }
}

/// Open the published snapshot for a graph-backed read, or RETURN the shared
/// `requires_setup` tool result (TM-01). Expands inside any endpoint returning
/// `Result<CallToolResult, McpError>`.
#[macro_export]
macro_rules! graph_snapshot {
    ($runtime:expr, $directory:expr) => {
        match $crate::response::admit_workspace_snapshot($runtime, $directory)? {
            $crate::response::SnapshotAdmission::Ready(snapshot) => snapshot,
            $crate::response::SnapshotAdmission::RequiresSetup(refusal) => {
                return refusal.into_tool_result();
            }
        }
    };
}
pub use crate::graph_snapshot;

/// Post-publish snapshot open: `build_hypergraph` has just written `CURRENT`, so a missing
/// snapshot here is an internal fault, not a setup condition.
pub fn open_workspace_snapshot_for_store(
    graph_store: &WorkspaceGraphStore,
    directory_label: &str,
) -> Result<OpenedSnapshot, McpError> {
    open_current(graph_store)
        .map_err(internal_error("open_current"))?
        .ok_or_else(|| {
            McpError::internal_error(
                format!("no graph snapshot for {directory_label} after publishing one"),
                None,
            )
        })
}

pub fn resolve_required_node(
    snap: &OpenedSnapshot,
    qualified_name: &str,
    expect_kind: NodeKind,
) -> Result<NodeId, McpError> {
    let (id, node) =
        rmc_graph_query::resolve::resolve_qualified_name_with_node(snap, qualified_name)
            .map_err(internal_error("lookup_by_qualified_name"))?
            .ok_or_else(|| unresolved_name_error(snap, "request", qualified_name))?;
    if node.kind == expect_kind {
        return Ok(id);
    }
    // Transparent crate→root-module fallback: every Crate has a root Module
    // sharing its qualified_name, so when callers pass a crate name where a
    // module is expected (e.g., `consumer: "rust_code_mcp"`), promote the
    // lookup to that root module instead of failing.
    if expect_kind == NodeKind::Module && node.kind == NodeKind::Crate {
        if let Some(root_module_id) = snap
            .find_root_module_of(id)
            .map_err(internal_error("find_root_module_of"))?
        {
            return Ok(root_module_id);
        }
    }
    Err(McpError::invalid_params(
        format!(
            "`{qualified_name}` is a {:?}, expected {expect_kind:?}",
            node.kind
        ),
        None,
    ))
}

/// The JSON text of `value` as the one content block of a tool result. The text is compact: it
/// is the hand-off to the router, which writes every result by the one text rule
/// (`wire_text`, on-point output format) before it is sent.
pub fn json_result<T: Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let json = serde_json::to_string(value)
        .map_err(|e| McpError::internal_error(format!("serialize: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
}

/// Finalize a native envelope-v2 `discover` read: relocate macro-expansion call sites, annotate
/// `line_start`/`line_end`, drop non-node spans, and finalize once through
/// [`finalize_read_v2_result`] (single-pass null drop, envelope hoist, source-block extraction,
/// in-place `token_cost` convergence, and final MCP block assembly).
pub fn json_result_with_lines<T: Serialize>(
    value: &T,
    snap: Option<&OpenedSnapshot>,
) -> Result<CallToolResult, McpError> {
    let mut json = serde_json::to_value(value)
        .map_err(|e| v2_internal_error("serialize")(anyhow::Error::from(e)))?;
    if let Some(snap) = snap {
        crate::source_lines::ExpansionSites::new(snap).relocate(&mut json);
        crate::source_lines::LineLocator::new(snap).annotate(&mut json);
        crate::source_lines::drop_non_node_spans(&mut json);
    }
    finalize_read_v2_result(json, Vec::new(), None)
}

/// Converge the exact wire `token_cost` of a native envelope-v2 payload without `shape_payload`
/// or per-iteration clones (shared with `CompactStaleResponse`).
pub fn v2_envelope_token_cost(mut payload: serde_json::Value) -> usize {
    crate::wire_shape::drop_null_members(&mut payload);
    let mut envelope = crate::wire_shape::read_envelope(payload, Vec::new());
    let sources = crate::wire_text::extract_source_blocks(&mut envelope, 1);
    let sources_len: usize = sources.iter().map(String::len).sum();
    let mut cost = 0usize;
    for _ in 0..8 {
        if let Some(data) = envelope
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
        {
            data.insert("token_cost".to_owned(), serde_json::Value::from(cost));
        }
        let json_len = crate::wire_text::render_json(&envelope).len();
        let next = (json_len + sources_len).div_ceil(4);
        if next == cost {
            break;
        }
        cost = next;
    }
    cost
}

/// Attach the §1.6 read-side freshness caveat to a graph-read result when the workspace has pending
/// in-session edits, so observe/discover never silently hands a client a frozen graph as if it
/// matched disk (§3.5). [`ReadFreshness::Fresh`] returns the result unchanged; a pending state
/// appends one caveat content block. The classification is the registry-driven decision in
/// `rmc-runtime` ([`rmc_runtime::RuntimeState::read_freshness`]); this is the pure presentation seam
/// the router applies to each session-aware read.
pub fn with_session_freshness(
    freshness: ReadFreshness,
    mut result: CallToolResult,
) -> CallToolResult {
    let Some(caveat) = freshness.caveat() else {
        return result;
    };
    #[derive(Serialize)]
    struct FreshnessCaveat<'a> {
        session_freshness: ReadFreshness,
        caveat: &'a str,
    }
    let payload = serde_json::to_string(&FreshnessCaveat {
        session_freshness: freshness,
        caveat,
    })
    .unwrap_or_else(|_| caveat.to_string());
    result.content.push(ContentBlock::text(payload));
    result
}

pub fn internal_error(label: &'static str) -> impl Fn(anyhow::Error) -> McpError {
    move |e| McpError::internal_error(format!("{label}: {e:#}"), None)
}

/// Isolated envelope-v2 internal error constructor for `discover` and `observe` (leaves
/// [`internal_error`] untouched for `build_codemap`, `workspace`, `simulate`, and `act`).
pub fn v2_internal_error(label: &'static str) -> impl Fn(anyhow::Error) -> McpError {
    move |e| {
        McpError::internal_error(
            format!("{label}: {e:#}"),
            Some(serde_json::json!({
                "kind": "internal_error",
                "field": "request",
            })),
        )
    }
}

/// Single workspace-aware envelope-v2 finalizer for `discover` and `observe`:
/// 1. Drops null members and hoists into `wire_shape::read_envelope` once (with
///    `next_step.arguments.workspace` already populated by the tool).
/// 2. Extracts source-text blocks once (`wire_text::extract_source_blocks`) outside the loop.
/// 3. If `data.token_cost` is present, converges `token_cost` in place with zero payload or
///    envelope cloning and enforces optional `budget` (`view_too_large`).
/// 4. Assembles the final MCP `CallToolResult` content blocks (`render_json` + source blocks) once.
pub fn finalize_read_v2_result(
    mut payload: serde_json::Value,
    mut extra: Vec<serde_json::Value>,
    budget: Option<usize>,
) -> Result<CallToolResult, McpError> {
    crate::wire_shape::drop_null_members(&mut payload);
    for item in &mut extra {
        crate::wire_shape::drop_null_members(item);
    }
    let mut envelope = crate::wire_shape::read_envelope(payload, extra);
    let sources = crate::wire_text::extract_source_blocks(&mut envelope, 1);
    let sources_len: usize = sources.iter().map(String::len).sum();
    let has_token_cost = envelope
        .get("data")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|data| data.contains_key("token_cost"));

    let rendered_json = if has_token_cost {
        let mut cost = 0usize;
        let mut json_text = String::new();
        for _ in 0..8 {
            if let Some(data) = envelope
                .get_mut("data")
                .and_then(serde_json::Value::as_object_mut)
            {
                data.insert("token_cost".to_owned(), serde_json::Value::from(cost));
            }
            json_text = crate::wire_text::render_json(&envelope);
            let next = (json_text.len() + sources_len).div_ceil(4);
            if next == cost {
                break;
            }
            cost = next;
        }
        if let Some(limit) = budget
            && cost > limit
        {
            return Err(crate::wire_errors::request_error(
                "view_too_large",
                "request.params.budget",
            )
            .value(limit)
            .detail(format!(
                "view too large: {cost} tokens > budget {limit}; send budget {cost} or more"
            ))
            .into_error());
        }
        json_text
    } else {
        crate::wire_text::render_json(&envelope)
    };

    let mut content = Vec::with_capacity(1 + sources.len());
    content.push(ContentBlock::text(rendered_json));
    content.extend(sources.into_iter().map(ContentBlock::text));
    Ok(CallToolResult::success(content))
}

/// Isolated envelope-v2 `ReadError` mapper for `discover` and `observe` (leaves [`read_error`]
/// untouched for `build_codemap` and `lifecycle`).
pub fn v2_read_error(label: &str, error: rmc_runtime::ReadError) -> McpError {
    match error {
        rmc_runtime::ReadError::QueueFull { limit } => McpError::invalid_params(
            format!(
                "read admission queue is full ({limit} readers already wait); retry the read later"
            ),
            Some(serde_json::json!({
                "kind": READ_QUEUE_FULL_KIND,
                "field": "workspace",
                "retryable": true,
                "queue_limit": limit,
                "remediation": "retry the same request after a short delay",
            })),
        ),
        error @ rmc_runtime::ReadError::Join(_) => McpError::internal_error(
            format!("{label} task failed: {error}"),
            Some(serde_json::json!({
                "kind": "internal_error",
                "field": "request",
            })),
        ),
    }
}

/// Stable `data.kind` of the refusal for a full read-admission queue.
pub const READ_QUEUE_FULL_KIND: &str = "read_admission_queue_full";

/// Map a failed [`run_read`](rmc_runtime::WorkspaceLockGuard::run_read) to an MCP error. A full
/// admission queue is overload, not a fault: nothing ran, the guard was released, and the same call
/// can be retried, so it is a stable retryable refusal (`invalid_params` with a `kind`, like the
/// cursor refusals) and never an internal error. Join and panic errors stay internal.
pub fn read_error(label: &str, error: rmc_runtime::ReadError) -> McpError {
    match error {
        rmc_runtime::ReadError::QueueFull { limit } => McpError::invalid_params(
            format!(
                "read admission queue is full ({limit} readers already wait); retry the read later"
            ),
            Some(serde_json::json!({
                "kind": READ_QUEUE_FULL_KIND,
                "retryable": true,
                "queue_limit": limit,
                "remediation": "retry the same request after a short delay",
            })),
        ),
        error @ rmc_runtime::ReadError::Join(_) => {
            McpError::internal_error(format!("{label} task failed: {error}"), None)
        }
    }
}

/// The lower-case item kinds that every kind filter accepts, in the order the errors list them.
/// The aliases (`fn`, `type`, `variant`, `macro`, and the forms without `_`) are accepted too.
pub const ITEM_KIND_VALUES: [&str; 15] = [
    "function",
    "method",
    "assoc_function",
    "struct",
    "enum",
    "enum_variant",
    "union",
    "trait",
    "type_alias",
    "foreign_type",
    "const",
    "static",
    "assoc_const",
    "assoc_type",
    "macro_def",
];

/// Parse the user-supplied `item_kind` filter string into an `Option<ItemKind>`.
/// Case-insensitive. None → no filter. Unknown variants return an
/// `invalid_params` error that names `request.params.item_kind`.
pub fn parse_item_kind_filter(s: Option<&str>) -> Result<Option<ItemKind>, McpError> {
    parse_item_kind_field(s, "request.params.item_kind", &[])
}

/// [`parse_item_kind_filter`] for the request field `field` (on-point slice 1, proposal 7.7.3,
/// defect `08 I-1`): an unknown value is refused with the field's own path and every accepted
/// lower-case value, the values that only this field takes (`extra`, for example `module`)
/// first.
pub fn parse_item_kind_field(
    s: Option<&str>,
    field: &str,
    extra: &[&str],
) -> Result<Option<ItemKind>, McpError> {
    let Some(raw) = s else {
        return Ok(None);
    };
    let kind = match raw.to_ascii_lowercase().as_str() {
        "function" | "fn" => ItemKind::Function,
        "struct" => ItemKind::Struct,
        "enum" => ItemKind::Enum,
        "union" => ItemKind::Union,
        "trait" => ItemKind::Trait,
        "typealias" | "type_alias" | "type" => ItemKind::TypeAlias,
        "foreigntype" | "foreign_type" => ItemKind::ForeignType,
        "const" => ItemKind::Const,
        "static" => ItemKind::Static,
        "assocfunction" | "assocfn" | "assoc_function" => ItemKind::AssocFunction,
        "assocconst" | "assoc_const" => ItemKind::AssocConst,
        "assoctype" | "assoc_type" => ItemKind::AssocType,
        "method" => ItemKind::Method,
        "enumvariant" | "enum_variant" | "variant" => ItemKind::EnumVariant,
        "macrodef" | "macro_def" | "macro" => ItemKind::MacroDef,
        _ => return Err(unknown_item_kind_error(raw, field, extra)),
    };
    Ok(Some(kind))
}

/// The refusal of an unknown kind value in `field`.
pub fn unknown_item_kind_error(value: &str, field: &str, extra: &[&str]) -> McpError {
    let accepted = extra
        .iter()
        .copied()
        .chain(ITEM_KIND_VALUES)
        .collect::<Vec<_>>();
    McpError::invalid_params(
        format!(
            "unknown {field} value `{value}`; accepted values: {}",
            accepted.join(", ")
        ),
        Some(serde_json::json!({
            "kind": "unknown_value",
            "field": field,
            "value": value,
            "accepted": accepted,
        })),
    )
}

/// The refusal of a workspace path that cannot be opened (on-point slice 1, proposal 7.7.1,
/// defect `14 I-1`): one invalid-params error of `discover`, `observe`, and `build_codemap`,
/// before any freshness gate. It suggests no `prepare`, which cannot work on a missing path.
pub fn workspace_not_found(directory: &str, error: &anyhow::Error) -> McpError {
    McpError::invalid_params(
        format!(
            "workspace_not_found: the workspace `{directory}` cannot be opened ({error:#}); pass the absolute path of an existing workspace root in top-level `workspace`"
        ),
        Some(serde_json::json!({
            "kind": "workspace_not_found",
            "field": "workspace",
            "workspace": directory,
        })),
    )
}

/// The most crate names that a refusal lists.
const CRATE_CANDIDATE_LIMIT: usize = 20;

/// The workspace crate names that a misspelled crate name `input` can mean (on-point slice 1,
/// proposals 7.4.6 and 7.7.7): the name with `-` written as `_`; a crate whose package directory
/// is named `input` (the package `cli` builds the crate `coding_agent`); and a crate whose name
/// holds `input` or is held by it. When none fits, every crate name. Sorted, each name once, at
/// most [`CRATE_CANDIDATE_LIMIT`].
pub fn crate_name_candidates(snap: &OpenedSnapshot, input: &str) -> Result<Vec<String>, McpError> {
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut names = std::collections::BTreeMap::<String, Vec<String>>::new();
    let scan_error = |e: &dyn std::fmt::Display| {
        McpError::internal_error(format!("scan crate nodes: {e:#}"), None)
    };
    for entry in rtxn.nodes().map_err(|e| scan_error(&e))? {
        let (id, node) = entry.map_err(|e| scan_error(&e))?;
        if node.kind != NodeKind::Crate {
            continue;
        }
        let root_file = match snap
            .find_root_module_of(id)
            .map_err(internal_error("find_root_module_of"))?
        {
            Some(root) => rtxn
                .node(root)
                .map_err(internal_error("node"))?
                .and_then(|root| root.file),
            None => None,
        };
        let dirs = names.entry(node.qualified_name).or_default();
        if let Some(file) = root_file {
            dirs.push(file);
        }
    }
    let wanted = input.trim().to_ascii_lowercase();
    let underscored = wanted.replace('-', "_");
    let in_package_dir = |file: &str| {
        let mut parts = file.split('/').collect::<Vec<_>>();
        parts.pop();
        parts.iter().any(|part| {
            let part = part.to_ascii_lowercase();
            part != "src" && (part == wanted || part.replace('-', "_") == underscored)
        })
    };
    let mut fits = names
        .iter()
        .filter(|(name, files)| {
            let name = name.to_ascii_lowercase();
            name == underscored
                || files.iter().any(|file| in_package_dir(file))
                || (underscored.len() >= 3
                    && (name.contains(&underscored) || underscored.contains(&name)))
        })
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    if fits.is_empty() {
        fits = names.into_keys().collect();
    }
    fits.truncate(CRATE_CANDIDATE_LIMIT);
    Ok(fits)
}

/// `Ok` when a workspace crate is named `name`; else the refusal of [`unknown_crate_error`]
/// (on-point slice 1, proposal 7.4.6, defect `12 I-10`: an unknown `caller_crate` was a silent
/// empty list).
pub fn require_workspace_crate(
    snap: &OpenedSnapshot,
    field: &str,
    name: &str,
) -> Result<(), McpError> {
    let known = snap
        .lookup_all_by_qualified_name(name)
        .map_err(internal_error("lookup_all_by_qualified_name"))?
        .iter()
        .any(|(_, node)| node.kind == NodeKind::Crate);
    if known {
        Ok(())
    } else {
        Err(unknown_crate_error(snap, field, name))
    }
}

/// The most names that [`name_candidates`] gives.
const NAME_CANDIDATE_LIMIT: usize = 10;

/// The qualified names of the crates, modules, and items whose last path segment is the last
/// segment of `name` (on-point slice 1, proposal 7.7.5, defect `14 I-3`): what a bare or
/// misspelled path can mean. Sorted, each name once, at most [`NAME_CANDIDATE_LIMIT`]; the count
/// of all of them comes back too.
pub fn name_candidates(
    snap: &OpenedSnapshot,
    name: &str,
) -> Result<(Vec<String>, usize), McpError> {
    let leaf = name.rsplit("::").next().unwrap_or(name).trim();
    if leaf.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let suffix = format!("::{leaf}");
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let scan_error =
        |e: &dyn std::fmt::Display| McpError::internal_error(format!("scan nodes: {e:#}"), None);
    let mut names = std::collections::BTreeSet::new();
    for entry in rtxn.nodes().map_err(|e| scan_error(&e))? {
        let (_, node) = entry.map_err(|e| scan_error(&e))?;
        if matches!(
            node.kind,
            NodeKind::Crate | NodeKind::Module | NodeKind::Item
        ) && (node.qualified_name == leaf || node.qualified_name.ends_with(&suffix))
            && node.qualified_name != name
        {
            names.insert(node.qualified_name);
        }
    }
    if names.is_empty() {
        // On-point slice 6a (defect `08 I-5`): a misspelled leaf (`build_deff`) gets the names
        // of the same parent path whose leaf is one or two edits away, or that hold it.
        let (parent, _) = name.rsplit_once("::").unwrap_or(("", name));
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            format!("{parent}::")
        };
        let wanted = leaf.to_ascii_lowercase();
        for entry in rtxn.nodes().map_err(|e| scan_error(&e))? {
            let (_, node) = entry.map_err(|e| scan_error(&e))?;
            if !matches!(
                node.kind,
                NodeKind::Crate | NodeKind::Module | NodeKind::Item
            ) {
                continue;
            }
            let Some(rest) = node.qualified_name.strip_prefix(&prefix) else {
                continue;
            };
            if rest.contains("::") {
                continue;
            }
            let other = rest.to_ascii_lowercase();
            let close = edit_distance(&wanted, &other) <= 2
                || (wanted.len() >= 4 && (other.contains(&wanted) || wanted.contains(&other)));
            if close && node.qualified_name != name {
                names.insert(node.qualified_name);
            }
        }
    }
    let total = names.len();
    Ok((
        names.into_iter().take(NAME_CANDIDATE_LIMIT).collect(),
        total,
    ))
}

/// The Levenshtein distance of two short names.
fn edit_distance(a: &str, b: &str) -> usize {
    let b = b.chars().collect::<Vec<_>>();
    let mut row = (0..=b.len()).collect::<Vec<_>>();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous + usize::from(ca != *cb);
            previous = row[j + 1];
            row[j + 1] = substitution.min(row[j] + 1).min(row[j + 1] + 1);
        }
    }
    row[b.len()]
}

/// The refusal of a qualified name that names no node, in the request field `field`, with the
/// names it can mean ([`name_candidates`]; on-point slice 6a: one wording in both tools).
pub fn unresolved_name_error(snap: &OpenedSnapshot, field: &str, name: &str) -> McpError {
    let (candidates, total) = name_candidates(snap, name).unwrap_or_default();
    let mut error = crate::wire_errors::request_error("unresolved_name", field)
        .value(name.to_owned())
        .detail(format!("qualified name did not resolve: {name}"));
    if !candidates.is_empty() {
        error = error.candidates(candidates);
    }
    let mut error = error.into_error();
    if let Some(serde_json::Value::Object(data)) = error.data.as_mut() {
        data.insert("candidate_count".to_owned(), serde_json::Value::from(total));
    }
    if let Some(hint) = crate::unresolved_gap_hint::unresolved_declaration_gap_hint(snap, name) {
        hint.attach_to_error(&mut error);
    }
    error
}

/// The refusal of a crate name that no workspace crate has, in the request field `field`, with
/// the names it can mean ([`crate_name_candidates`]). A name written with `-` says that crate
/// names use `_`.
pub fn unknown_crate_error(snap: &OpenedSnapshot, field: &str, input: &str) -> McpError {
    let candidates = crate_name_candidates(snap, input).unwrap_or_default();
    let hyphen = if input.contains('-') {
        format!(
            "; crate names use `_` where the package name uses `-`: try `{}`",
            input.replace('-', "_")
        )
    } else {
        String::new()
    };
    McpError::invalid_params(
        format!(
            "unknown crate `{input}` in {field}{hyphen}; workspace crates that it can mean: {}",
            candidates.join(", ")
        ),
        Some(serde_json::json!({
            "kind": "unknown_crate",
            "field": field,
            "value": input,
            "candidates": candidates,
        })),
    )
}

pub fn parse_overlap_scope(input: Option<&str>) -> Result<OverlapScope, McpError> {
    match input.unwrap_or("all") {
        "all" => Ok(OverlapScope::All),
        "local" => Ok(OverlapScope::Local),
        "local_no_vendor" => Ok(OverlapScope::LocalNoVendor),
        // On-point slice 6a (defect `08 I-6`): the field is `source_scope`, not "scope".
        other => Err(crate::wire_errors::request_error(
            "unknown_value",
            "request.params.source_scope",
        )
        .value(other.to_owned())
        .accepted(["all", "local", "local_no_vendor"])
        .into_error()),
    }
}

/// Pure helper: returns true iff `[a_start, a_end]` and `[b_start, b_end]`
/// overlap as inclusive line ranges. Extracted for unit testing.
///
/// No production caller uses this — kept alive by its unit test as a small
/// reachable range-overlap primitive.
#[allow(dead_code)]
pub fn line_range_overlaps(a_start: u32, a_end: u32, b_start: u32, b_end: u32) -> bool {
    a_start <= b_end && a_end >= b_start
}

#[cfg(test)]
#[path = "../tests/response_tests.rs"]
mod tests;
