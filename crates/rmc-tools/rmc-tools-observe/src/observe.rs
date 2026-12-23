//! `observe` endpoint: canonical read-view navigation over a published graph snapshot.

use std::path::{Path, PathBuf};

use rmc_graph_view::{
    NavStep, NavigationTarget, Navigator, Span, TrailKind, ViewError, ViewOptions,
};
use rmc_runtime::readiness::{
    ReadinessEvidence, SessionEvidence, SessionSource, SnapshotRead, VerifiedSnapshotProbe,
};
use rmc_runtime::{EnsureGraphReady, ReadFreshness, RuntimeState, SetupRequired};
use rmcp::{ErrorData as McpError, model::CallToolResult};

use crate::params::{
    ExportsKindParam, GotoParams, NavigationTargetParams, ObserveParams, ObserveRequest,
    ReadViewOptionsParams, TrailKindParam, TrailStepParam, ZoomDirectionParam, ZoomParams,
};
use crate::response::{
    ReadinessRefusal, v2_internal_error, v2_workspace_busy_refusal_result,
    v2_workspace_recovery_required_result,
};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn native_call_coverage_for_test(
    snapshot: &rmc_graph_store::OpenedSnapshot,
    node: rmc_graph_model::NodeId,
) -> anyhow::Result<serde_json::Value> {
    render::native_call_coverage_for_test(snapshot, node)
}

/// Run one navigation step: a stale snapshot raised by the view layer RETURNS the canonical
/// stale result (TM-02); every other view failure stays a navigation error.
macro_rules! navigate {
    ($step:expr) => {
        match $step {
            Ok(view) => view,
            Err(error) => {
                return match stale_navigation_refusal(&error) {
                    Some(refusal) => refusal.into_v2_tool_result(),
                    None => Err(navigation_error(error)),
                };
            }
        }
    };
    // A step that resolves a target: a name that did not resolve gets the names it can mean.
    ($step:expr, $snap:expr) => {
        match $step {
            Ok(view) => view,
            Err(error) => {
                return match stale_navigation_refusal(&error) {
                    Some(refusal) => refusal.into_v2_tool_result(),
                    None => Err(navigation_error_in($snap, error)),
                };
            }
        }
    };
    ($step:expr, $snap:expr, $field_for:expr) => {
        match $step {
            Ok(view) => view,
            Err(error) => {
                return match stale_navigation_refusal(&error) {
                    Some(refusal) => refusal.into_v2_tool_result(),
                    None => {
                        let field: Option<String> = ($field_for)(&error);
                        Err(navigation_error_in_field($snap, error, field.as_deref()))
                    }
                };
            }
        }
    };
}

#[cfg(any(test, feature = "test-support"))]
use crate::params::{ShowBodyParams, ShowCallersParams};

#[path = "observe_body.rs"]
mod body;
#[path = "observe_lists.rs"]
mod lists;
use rmc_tools_observe_render as render;

use body::show_body;
#[cfg(any(test, feature = "test-support"))]
use body::{decode_body_cursor, graph_cursor_binding};
use lists::{follow_trail, show_callers};

use render::{RenderOptions, RenderedContextView};

const INTERNAL_NAVIGATION_BUDGET: usize = 80_000;

/// Dispatch the canonical `observe` read-view verb across its five lenses
/// (`goto`, `zoom`, `show_body`, `show_callers`, `follow_trail`).
pub async fn observe(
    params: ObserveParams,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    let workspace = params.workspace;
    match params.request {
        ObserveRequest::Goto(params) => goto(workspace, params, runtime).await,
        ObserveRequest::Zoom(params) => zoom(workspace, params, runtime).await,
        ObserveRequest::ShowBody(params) => show_body(workspace, params, runtime).await,
        ObserveRequest::ShowCallers(params) => show_callers(workspace, params, runtime).await,
        ObserveRequest::FollowTrail(params) => follow_trail(workspace, params, runtime).await,
    }
}

/// What an observe lens reads (P10 R6): the snapshot-bound read of this request and its one
/// published snapshot. Decoupled from Edit RAM and external-edit hooks.
struct ObserveRead<'r> {
    read: &'r SnapshotRead<'r>,
    snap: &'r rmc_graph_store::OpenedSnapshot,
    /// On-point slice 2 (proposal 8.1): the `stale_answer` marker when the snapshot is older than
    /// the workspace. Every answer of the lens carries it ([`ObserveRead::json_result`]).
    stale: Option<serde_json::Value>,
}

/// One observe request (P10 R6 + Slice 6b): admit the workspace, run `ensure_graph_ready`
/// (process-free under `UnitInputs`, journal-guarded in every build, interactive `WorkBudget`),
/// and on a blocking thread that owns the held shared guard open the response's one snapshot into
/// the request's evidence and run `lens`.
async fn observe_read<F>(
    runtime: &RuntimeState,
    directory: String,
    allow_stale: bool,
    lens: F,
) -> Result<CallToolResult, McpError>
where
    F: FnOnce(&ObserveRead<'_>) -> Result<CallToolResult, McpError> + Send + 'static,
{
    let dir_path = PathBuf::from(&directory);
    // On-point slice 1 (proposal 7.7.1, defect `14 I-1`): a path that cannot be opened is a
    // request error, not "pending or interrupted edits" with a `prepare` that cannot work.
    let workspace = runtime
        .admit_workspace(&dir_path)
        .map_err(|error| crate::response::workspace_not_found(&directory, &error))?;
    let ensured = runtime
        .ensure_graph_ready(&workspace, &dir_path, allow_stale, None)
        .await
        .map_err(v2_internal_error("ensure_graph_ready"))?;
    let (guard, verified, setup_refusal, build_failed) = match ensured {
        EnsureGraphReady::Ready {
            guard, verified, ..
        } => (guard, verified, None, None),
        EnsureGraphReady::PendingOrInterrupted { guard } => (guard, None, None, None),
        EnsureGraphReady::BuildFailed { guard, error } => {
            (guard, None, None, Some(format!("{error:#}")))
        }
        EnsureGraphReady::Busy { message, .. } => {
            return v2_workspace_busy_refusal_result(&directory, message);
        }
        EnsureGraphReady::RecoveryRequired { message, .. } => {
            return v2_workspace_recovery_required_result(&directory, &message);
        }
        EnsureGraphReady::TimedOut {
            timeout_secs,
            message,
            ..
        } => {
            return ReadinessRefusal::auto_prepare_timed_out(&directory, timeout_secs, message)
                .into_v2_tool_result();
        }
        EnsureGraphReady::SetupRequired { guard, setup } => (guard, None, Some(setup), None),
    };
    let runtime = runtime.clone();
    let (_guard, result) = guard
        .run_blocking(move |guard| {
            let session = runtime.observe_session(guard);
            observe_under_guard(
                &runtime,
                guard,
                &directory,
                session,
                verified,
                setup_refusal.as_ref(),
                build_failed.as_deref(),
                lens,
            )
        })
        .await
        .map_err(|error| {
            McpError::internal_error(
                format!("observe read task failed: {error}"),
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            )
        })?;
    result
}

#[allow(clippy::too_many_arguments)]
fn observe_under_guard<F>(
    runtime: &RuntimeState,
    guard: &rmc_runtime::WorkspaceLockGuard,
    directory: &str,
    session: SessionEvidence,
    verified: Option<VerifiedSnapshotProbe>,
    setup_refusal: Option<&SetupRequired>,
    build_failed: Option<&str>,
    lens: F,
) -> Result<CallToolResult, McpError>
where
    F: FnOnce(&ObserveRead<'_>) -> Result<CallToolResult, McpError>,
{
    if let Some(refusal) = pending_or_interrupted_refusal(session.freshness, Path::new(directory)) {
        return refusal.into_v2_tool_result();
    }
    let evidence = ReadinessEvidence::observe_with_probe(
        runtime,
        guard,
        SessionSource::Given(session),
        None,
        verified,
    )
    .map_err(v2_internal_error("workspace_graph_store"))?;
    let read = SnapshotRead::new(guard, evidence).map_err(v2_internal_error("snapshot_read"))?;
    let snap = match read.evidence().snapshot_result() {
        Ok(Some(snap)) => snap,
        Ok(None) => {
            if let Some(setup) = setup_refusal {
                return ReadinessRefusal::requires_unit_inputs(directory, setup)
                    .into_v2_tool_result();
            }
            let reason = build_failed.map(|error| {
                format!("no hypergraph snapshot for this workspace; auto-prepare failed: {error}")
            });
            return ReadinessRefusal::requires_hypergraph_with_reason(directory, reason.as_deref())
                .into_v2_tool_result();
        }
        Err(error) => {
            if let Some(setup) = setup_refusal {
                return ReadinessRefusal::requires_unit_inputs(directory, setup)
                    .into_v2_tool_result();
            }
            if let Some(build_error) = build_failed {
                let reason = format!("{error:#}; auto-prepare failed: {build_error}");
                return ReadinessRefusal::requires_hypergraph_with_reason(directory, Some(&reason))
                    .into_v2_tool_result();
            }
            return Err(McpError::internal_error(
                format!("open_current: {error:#}"),
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            ));
        }
    };
    if let Some(setup) = setup_refusal
        && !rmc_tools_common::stale_answer::answers_stale_until_captured(&setup.reason)
    {
        return ReadinessRefusal::requires_unit_inputs(directory, setup).into_v2_tool_result();
    }
    let stale = stale_marker(runtime, &read, snap, directory, setup_refusal);
    lens(&ObserveRead {
        read: &read,
        snap,
        stale,
    })
}

/// The `stale_answer` marker of a read whose snapshot is older than the workspace (on-point slice
/// 2). The gate answers from such a snapshot while a background rebuild runs; the marker names the
/// changed files and the rebuild. A fingerprint that cannot be computed is treated as stale.
fn stale_marker(
    runtime: &RuntimeState,
    read: &SnapshotRead<'_>,
    snap: &rmc_graph_store::OpenedSnapshot,
    directory: &str,
    setup: Option<&SetupRequired>,
) -> Option<serde_json::Value> {
    if read.session().freshness == ReadFreshness::PendingOrInterrupted {
        return None;
    }
    let effective_setup = setup.or_else(|| match read.evidence().input_state() {
        rmc_runtime::SnapshotInputState::NeedsSetup(setup) => Some(setup),
        _ => None,
    });
    let current = match read.evidence().fingerprint() {
        Some(Ok(current))
            if current == snap.fingerprint()
                && effective_setup.is_none()
                && matches!(
                    read.evidence().input_state(),
                    rmc_runtime::SnapshotInputState::Current
                ) =>
        {
            return None;
        }
        Some(Ok(current)) => current,
        Some(Err(_)) | None => "",
    };
    let marker = rmc_tools_common::stale_answer::StaleAnswer::of(runtime, snap, current, directory);
    let marker = match effective_setup {
        Some(setup) => {
            let (new_files, count) = rmc_tools_common::stale_answer::new_source_files(snap);
            marker.blocked_by(setup, new_files, count)
        }
        None => marker,
    };
    Some(marker.diagnostic())
}

impl ObserveRead<'_> {
    /// The refusal of a read over pending or interrupted edits. A stale snapshot is no refusal
    /// since on-point slice 2: the gate let it through because a background rebuild runs (or the
    /// last one failed), and the answer carries the `stale_answer` marker.
    fn readiness_refusal(&self) -> Result<Option<ReadinessRefusal>, McpError> {
        if self.read.session().freshness == ReadFreshness::PendingOrInterrupted {
            let workspace_root = self.snap.workspace_root().display().to_string();
            return Ok(Some(ReadinessRefusal::pending_or_interrupted(
                workspace_root,
            )));
        }
        Ok(None)
    }

    /// The tool result of a rendered view, with the stale marker of this read when there is one.
    fn json_result(
        &self,
        mut rendered: RenderedContextView,
        budget: Option<usize>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(marker) = &self.stale {
            rendered.push_diagnostic(marker.clone());
        }
        if let Some(coverage) = self.read.evidence().reduced_coverage()
            && let Some(message) = coverage.diagnostic_message()
        {
            rendered.push_diagnostic(reduced_coverage_diagnostic(coverage, message));
        }
        observe_json_result(rendered, budget, self.snap)
    }

    /// Stateless cursor bindings strictly over `(graph_id, snapshot_fingerprint)`.
    fn cursor_bindings(&self) -> body::CursorBindings {
        body::CursorBindings {
            graph: body::graph_cursor_binding(self.snap),
            graph_parts: body::graph_cursor_parts(self.snap),
        }
    }
}

const MAX_OBSERVE_COVERAGE_ITEMS: usize = 20;

fn reduced_coverage_diagnostic(
    coverage: &rmc_runtime::ReducedCoverage,
    message: String,
) -> serde_json::Value {
    let derives: Vec<&str> = coverage
        .uncached_registry_derives
        .iter()
        .take(MAX_OBSERVE_COVERAGE_ITEMS)
        .map(String::as_str)
        .collect();
    let aliases: Vec<&str> = coverage
        .unproven_external_aliases
        .iter()
        .take(MAX_OBSERVE_COVERAGE_ITEMS)
        .map(String::as_str)
        .collect();
    let manifests: Vec<serde_json::Value> = coverage
        .missing_outside_manifests
        .iter()
        .take(MAX_OBSERVE_COVERAGE_ITEMS)
        .map(|(manifest, name)| serde_json::json!({"name": name, "manifest": manifest}))
        .collect();
    let mut obj = serde_json::json!({
        "kind": "reduced_coverage",
        "uncached_registry_derives": derives,
        "unproven_external_aliases": aliases,
        "missing_outside_manifests": manifests,
        "message": message,
    });
    let map = obj.as_object_mut().expect("json object");
    if coverage.uncached_registry_derives.len() > MAX_OBSERVE_COVERAGE_ITEMS {
        map.insert(
            "uncached_registry_derives_total".into(),
            serde_json::json!(coverage.uncached_registry_derives.len()),
        );
    }
    if coverage.unproven_external_aliases.len() > MAX_OBSERVE_COVERAGE_ITEMS {
        map.insert(
            "unproven_external_aliases_total".into(),
            serde_json::json!(coverage.unproven_external_aliases.len()),
        );
    }
    if coverage.missing_outside_manifests.len() > MAX_OBSERVE_COVERAGE_ITEMS {
        map.insert(
            "missing_outside_manifests_total".into(),
            serde_json::json!(coverage.missing_outside_manifests.len()),
        );
    }
    obj
}

async fn goto(
    workspace: String,
    params: GotoParams,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    if params.exports_consumer.is_some()
        && matches!(params.exports_kind, Some(ExportsKindParam::Declared))
    {
        return Err(rmc_tools_common::wire_errors::conflicting_fields(
            "request.params.exports_consumer",
            &["request.params.exports_kind"],
            "exports_consumer cannot be combined with exports_kind: declared, whose re-exports are consumer-independent",
        ));
    }
    let exports_consumer_name = params.exports_consumer.clone();
    let render_options = RenderOptions::from_params(&params.view_options);
    let notices = RenderOptions::request_notices("goto", &params.view_options);
    let view_options = parse_view_options(&params.view_options)?
        .with_exports_consumer(params.exports_consumer)
        .with_exports_kind(
            params
                .exports_kind
                .map(ExportsKindParam::to_exports_kind)
                .unwrap_or_default(),
        );
    let target = navigation_target(params.target)?;
    let (allow_stale, budget) = (params.allow_stale_snapshot.unwrap_or(false), params.budget);
    observe_read(runtime, workspace, allow_stale, move |read| {
        if let Some(refusal) = read.readiness_refusal()? {
            return refusal.into_v2_tool_result();
        }
        let snap = read.snap;
        let view = navigate!(
            navigator(snap, budget, view_options.clone()).goto_target(target),
            snap,
            |error: &ViewError| match error {
                ViewError::Unresolved(name)
                    if exports_consumer_name.as_deref() == Some(name.as_str()) =>
                {
                    Some("request.params.exports_consumer".to_owned())
                }
                _ => None,
            }
        );
        let mut rendered =
            RenderedContextView::from_snapshot(&view, &view_options, &render_options, snap)?;
        rendered.set_lens_coverage("goto", render::view_coverage(snap, &view, None, None));
        if let Some(note) = uncovered_span_note(snap, &view) {
            rendered.push_diagnostic(note);
        }
        notices
            .into_iter()
            .for_each(|notice| rendered.push_diagnostic(notice));
        read.json_result(rendered, budget)
    })
    .await
}

/// On-point slice 5b (defect `09 I-14`): a file span that no item covers (a comment, a blank
/// line, a `use` line) lists no neighbour; the note names the module whose contents the file is,
/// and how to list the file's items.
fn uncovered_span_note(
    snap: &rmc_graph_store::OpenedSnapshot,
    view: &rmc_graph_view::ContextView,
) -> Option<serde_json::Value> {
    let rmc_graph_view::Location::File {
        file,
        span: Some(_),
    } = view.focus()
    else {
        return None;
    };
    if !view.neighbors().is_empty() {
        return None;
    }
    let txn = snap.read_txn().ok()?;
    let mut modules = Vec::new();
    for entry in txn.nodes().ok()? {
        let Ok((_, node)) = entry else { continue };
        let own = node.module_source_file.as_deref().or(node.file.as_deref());
        if node.kind == rmc_graph_model::NodeKind::Module
            && own == Some(file.as_str())
            && !modules.contains(&node.qualified_name)
        {
            modules.push(node.qualified_name);
        }
    }
    modules.sort();
    let module = modules.first()?;
    Some(serde_json::json!({
        "kind": "no_item_at_span",
        "module": rmc_tools_common::wire_shape::RoleNode::named(module),
        "message": format!(
            "goto: no item covers this span of {file}; the file is the module {module}. Send the file without byte_start and byte_end to list its items, or goto the module"
        ),
    }))
}

async fn zoom(
    workspace: String,
    params: ZoomParams,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    let render_options = RenderOptions::from_params(&params.view_options);
    let notices = RenderOptions::request_notices("zoom", &params.view_options);
    // On-point slice 1 (proposal 7.4.11, defect `11 I-7`): `body_line_limit` on a zoom in to a
    // body attaches the body text, cut at that limit; before, the focus moved and no text came.
    let attach_body = params.view_options.body_line_limit.is_some();
    let view_options = parse_view_options(&params.view_options)?;
    let target = navigation_target(params.target)?;
    let (allow_stale, budget, direction) = (
        params.allow_stale_snapshot.unwrap_or(false),
        params.budget,
        params.direction,
    );
    observe_read(runtime, workspace, allow_stale, move |read| {
        if let Some(refusal) = read.readiness_refusal()? {
            return refusal.into_v2_tool_result();
        }
        let snap = read.snap;
        let nav = navigator(snap, budget, view_options.clone());
        let start = navigate!(nav.resolve_target_location(target), snap);
        let (view, pick) = navigate!(match direction {
            ZoomDirectionParam::In => nav
                .zoom_in_location_with_pick(&start)
                .map(|(view, pick)| (view, Some(pick))),
            ZoomDirectionParam::Out => nav.zoom_out_location(&start).map(|view| (view, None)),
        });
        let lands_on_body = matches!(direction, ZoomDirectionParam::In)
            && matches!(view.focus(), rmc_graph_view::Location::Body { .. });
        let view = if attach_body && lands_on_body {
            navigate!(nav.show_body(&view))
        } else {
            view
        };
        let mut rendered =
            RenderedContextView::from_snapshot(&view, &view_options, &render_options, snap)?;
        if let Some(pick) = &pick {
            rendered.set_zoom_pick(pick, &render_options);
        }
        let mut claims = render::location_coverage(snap, &start, Some(0));
        claims.extend(render::view_coverage(snap, &view, None, Some(1)));
        rendered.set_lens_coverage("zoom", claims);
        if attach_body && !lands_on_body {
            rendered.push_diagnostic(serde_json::json!({
                "kind": "request_notice",
                "notice": "not_applied",
                "field": "request.params.body_line_limit",
                "message": "zoom: body_line_limit attaches a body only when a zoom in lands on a body (from a function or another item); this zoom did not",
            }));
        }
        notices
            .into_iter()
            .for_each(|notice| rendered.push_diagnostic(notice));
        read.json_result(rendered, budget)
    })
    .await
}

/// The navigator of a lens. The request `budget` is not its budget: the view does not depend on
/// the budget (the navigator only refuses a view), and the navigator counts tokens with its own
/// estimate, not the response text. So the one `budget` check is on the compact response text, in
/// [`observe_json_result`] (on-point slice 1, proposal 7.1.1, defect `0a 14-11`): a budget that
/// the view fits returns the view, and the refusal names the size that would fit. The navigator
/// keeps only the internal cap.
fn navigator<'a>(
    snap: &'a rmc_graph_store::OpenedSnapshot,
    _budget: Option<usize>,
    view_options: ViewOptions,
) -> Navigator<'a> {
    Navigator::new(snap)
        .with_view_options(view_options)
        .with_budget(INTERNAL_NAVIGATION_BUDGET)
}

/// The view options of a request (on-point slice 6a, defect `14 I-6`: an unknown map-pane
/// target kind names its field and the accepted kinds, as `caller_target_kinds` does).
fn parse_view_options(params: &ReadViewOptionsParams) -> Result<ViewOptions, McpError> {
    params.to_view_options().map_err(|message| {
        let value = message
            .strip_prefix("unknown target kind(s): ")
            .unwrap_or(&message)
            .to_owned();
        rmc_tools_common::wire_errors::request_error(
            "unknown_value",
            "request.params.include_target_kinds",
        )
        .value(value)
        .detail("unknown target kind")
        .accepted(rmc_tools_common::wire_errors::TARGET_KIND_VALUES)
        .into_error()
    })
}

/// The navigation target of a request (on-point slice 6a: one error shape and wording; a file
/// target takes `line_start`/`line_end`, alone or with its byte span).
fn navigation_target(params: NavigationTargetParams) -> Result<NavigationTarget, McpError> {
    use rmc_tools_common::wire_errors::{conflicting_fields, missing_field};
    const ONE_TARGET: &str = "a navigation target is one of qualified_name, node_id, or file";
    let lines = match (params.line_start, params.line_end) {
        (Some(start), end) => Some((start, end.unwrap_or(start))),
        (None, Some(_)) => {
            return Err(missing_field(
                "request.params.line_start",
                "line_end goes with line_start",
            ));
        }
        (None, None) => None,
    };
    if let Some(node_id) = params.node_id {
        for (present, other) in [
            (
                params.qualified_name.is_some(),
                "request.params.qualified_name",
            ),
            (params.file.is_some(), "request.params.file"),
        ] {
            if present {
                return Err(conflicting_fields(
                    "request.params.node_id",
                    &[other],
                    ONE_TARGET,
                ));
            }
        }
        if lines.is_some() {
            return Err(conflicting_fields(
                "request.params.line_start",
                &["request.params.node_id"],
                "lines take a file target",
            ));
        }
        // On-point slice 6b (defect `14 I-14`, the check order): the hex form of a node id needs
        // no graph, so it is checked before the snapshot opens, with the same error.
        // The text is the one `ViewError::NodeIdTarget` (`NodeIdTargetError::Invalid`) gives.
        if let Err(reason) = rmc_graph_model::NodeIdPrefix::parse(&node_id) {
            return Err(McpError::invalid_params(
                format!("node id `{node_id}` is not valid: {reason}"),
                Some(serde_json::json!({
                    "kind": "invalid_value",
                    "field": "request.params.node_id",
                })),
            ));
        }
        return Ok(NavigationTarget::NodeId(node_id));
    }
    match (params.qualified_name, params.file) {
        (Some(_), Some(_)) => Err(conflicting_fields(
            "request.params.qualified_name",
            &["request.params.file"],
            ONE_TARGET,
        )),
        (Some(_), None) if lines.is_some() => Err(conflicting_fields(
            "request.params.line_start",
            &["request.params.qualified_name"],
            "lines take a file target",
        )),
        (Some(qualified_name), None) => Ok(NavigationTarget::QualifiedName(qualified_name)),
        (None, Some(file)) => {
            let span = match (params.byte_start, params.byte_end) {
                // On-point slice 6b (defect `14 I-14`, the check order): an inverted span is
                // refused before the snapshot opens, with the same error.
                (Some(start), Some(end)) if start > end => {
                    return Err(rmc_tools_common::wire_errors::request_error(
                        "invalid_value",
                        "request.params.byte_start",
                    )
                    .value(start)
                    .detail(format!(
                        "invalid byte span: byte_start {start} is after byte_end {end}"
                    ))
                    .into_error());
                }
                (Some(start), Some(end)) => Some(Span::new(start, end)),
                (None, None) => None,
                (Some(_), None) => {
                    return Err(missing_field(
                        "request.params.byte_end",
                        "byte_start and byte_end go together",
                    ));
                }
                (None, Some(_)) => {
                    return Err(missing_field(
                        "request.params.byte_start",
                        "byte_start and byte_end go together",
                    ));
                }
            };
            Ok(match (lines, span) {
                (Some((line_start, line_end)), span) => NavigationTarget::FileLines {
                    file,
                    line_start,
                    line_end,
                    span,
                },
                (None, Some(span)) => NavigationTarget::FileSpan { file, span },
                (None, None) => NavigationTarget::FilePath(file),
            })
        }
        (None, None) => Err(missing_field(
            "request.params.qualified_name",
            "one navigation target is required: request.params.qualified_name, request.params.node_id, or request.params.file (with byte_start and byte_end, or line_start and line_end)",
        )),
    }
}

fn navigation_step(index: usize, params: TrailStepParam) -> Result<NavStep, McpError> {
    match params {
        TrailStepParam::Goto { target } => Ok(NavStep::Goto(navigation_target(target)?)),
        TrailStepParam::ZoomIn => Ok(NavStep::ZoomIn),
        TrailStepParam::ZoomOut => Ok(NavStep::ZoomOut),
        TrailStepParam::ShowBody => Ok(NavStep::ShowBody),
        TrailStepParam::ShowCallers { depth: 0, .. } => Err(depth_zero_error(
            &format!("request.params.steps[{index}].depth"),
            "a follow_trail show_callers step",
        )),
        TrailStepParam::ShowCallers { depth, .. } => Ok(NavStep::ShowCallers(depth)),
        TrailStepParam::FollowTrail {
            kind,
            group_by_module,
        } => {
            let grouped = group_by_module.unwrap_or(false);
            if grouped && kind != TrailKindParam::References {
                return Err(rmc_tools_common::wire_errors::option_not_applicable(
                    &format!("request.params.steps[{index}].group_by_module"),
                    "a follow_trail step of kind `references`",
                    "a step of another kind",
                ));
            }
            let kind = trail_kind(kind);
            if grouped {
                Ok(NavStep::FollowTrailGrouped {
                    kind,
                    group_by_module: true,
                })
            } else {
                Ok(NavStep::FollowTrail(kind))
            }
        }
    }
}

fn trail_kind(kind: TrailKindParam) -> TrailKind {
    match kind {
        TrailKindParam::ReExportChain => TrailKind::ReExportChain,
        TrailKindParam::Callers => TrailKind::Callers,
        TrailKindParam::Callees => TrailKind::Callees,
        TrailKindParam::References => TrailKind::References,
        TrailKindParam::Importers => TrailKind::Importers,
        TrailKindParam::Dependencies => TrailKind::Dependencies,
    }
}

/// The request error of a view that could not be built (on-point slice 6a, defects `14 I-14`,
/// `14 I-15`): each mistake with its kind, its field, and the move that works; no internal
/// prefix and no Rust debug text.
fn navigation_error(error: ViewError) -> McpError {
    navigation_error_for_field(error, None)
}

/// [`navigation_error`] with an explicit caller-supplied field path override (e.g.,
/// `request.params.steps[0].step`, `request.params.exports_consumer`,
/// `request.params.steps[1].qualified_name`).
fn navigation_error_for_field(error: ViewError, field_override: Option<&str>) -> McpError {
    use rmc_tools_common::wire_errors::request_error;
    let scale = |scale: &rmc_graph_view::ContextScale| {
        rmc_tools_common::wire_shape::snake_name(&format!("{scale:?}"))
    };
    match &error {
        ViewError::Unresolved(name) => request_error(
            "unresolved_name",
            field_override.unwrap_or("request.params.qualified_name"),
        )
        .value(name.clone())
        .detail(format!("qualified name did not resolve: {name}"))
        .into_error(),
        ViewError::NoZoomIn(from) => request_error(
            "invalid_scale_move",
            field_override.unwrap_or("request.params.direction"),
        )
        .value("in")
        .detail(format!(
            "cannot zoom in from {}: a {} view has no smaller scale; zoom out, or goto another target (in a follow_trail, the step `zoom_in`)",
            scale(from),
            scale(from)
        ))
        .into_error(),
        ViewError::NoZoomOut(from) => request_error(
            "invalid_scale_move",
            field_override.unwrap_or("request.params.direction"),
        )
        .value("out")
        .detail(format!(
            "cannot zoom out from {}: a {} view has no larger scale; zoom in, or goto another target (in a follow_trail, the step `zoom_out`)",
            scale(from),
            scale(from)
        ))
        .into_error(),
        ViewError::BodyAtWrongScale(at) => request_error(
            "wrong_node_kind",
            field_override.unwrap_or("request.params.qualified_name"),
        )
        .detail(format!(
            "show_body requires item or body scale, and this target is a {}: goto one of its items, or zoom in",
            scale(at)
        ))
        .into_error(),
        ViewError::InvalidSpan(span) => request_error(
            "invalid_value",
            field_override.unwrap_or("request.params.byte_start"),
        )
        .value(span.start())
        .detail(format!(
            "invalid byte span: byte_start {} is after byte_end {}",
            span.start(),
            span.end()
        ))
        .into_error(),
        ViewError::InvalidLines(text) => request_error(
            "invalid_value",
            field_override.unwrap_or("request.params.line_start"),
        )
        .detail(text.clone())
        .into_error(),
        ViewError::ViewTooLarge { tokens, budget } => {
            request_error("view_too_large", "request.params.budget")
                .value(*budget)
                .detail(format!(
                    "view too large: {tokens} tokens > budget {budget}; send budget {tokens} or more"
                ))
                .into_error()
        }
        ViewError::InvalidOption(text) => {
            let field = ["exports_consumer", "exports_kind", "include_target_kinds"]
                .into_iter()
                .find(|option| text.contains(option))
                .map_or_else(
                    || "request.params".to_owned(),
                    |option| format!("request.params.{option}"),
                );
            request_error("invalid_value", field)
                .detail(text.clone())
                .into_error()
        }
        ViewError::NodeIdTarget(err) => {
            let message = err.to_string();
            let kind = if message
                .to_ascii_lowercase()
                .contains("no node id starts with")
            {
                "unresolved_name"
            } else {
                "invalid_value"
            };
            McpError::invalid_params(
                message,
                Some(serde_json::json!({
                    "kind": kind,
                    "field": field_override.unwrap_or("request.params.node_id"),
                })),
            )
        }
        ViewError::ExternalSymbol(_) => McpError::invalid_params(
            error.to_string(),
            Some(serde_json::json!({
                "kind": "wrong_node_kind",
                "field": field_override.unwrap_or("request.params.qualified_name"),
            })),
        ),
        _ => McpError::invalid_params(
            error.to_string(),
            Some(serde_json::json!({
                "kind": "invalid_value",
                "field": field_override.unwrap_or("request"),
            })),
        ),
    }
}

/// [`navigation_error`] of a step that resolved a target on `snap`: a name that did not resolve
/// lists the qualified names it can mean (on-point slice 1, proposal 7.7.5, defect `14 I-3`), as
/// `discover lookup` does for a bare name.
fn navigation_error_in(snap: &rmc_graph_store::OpenedSnapshot, error: ViewError) -> McpError {
    navigation_error_in_field(snap, error, None)
}

fn navigation_error_in_field(
    snap: &rmc_graph_store::OpenedSnapshot,
    error: ViewError,
    field_override: Option<&str>,
) -> McpError {
    let ViewError::Unresolved(name) = &error else {
        return navigation_error_for_field(error, field_override);
    };
    let (candidates, total) = crate::response::name_candidates(snap, name).unwrap_or_default();
    let leaf = name.rsplit("::").next().unwrap_or(name);
    let mut message = format!("{error}");
    if !candidates.is_empty() {
        let more = if total > candidates.len() {
            format!(" (and {} more)", total - candidates.len())
        } else {
            String::new()
        };
        message.push_str(&format!(
            "; qualified names that end with `{leaf}`: {}{more}; pass one as qualified_name",
            candidates.join(", ")
        ));
    } else if !name.contains("::") {
        message.push_str(
            "; observe takes a qualified name (crate::module::item); find one with discover lookup and fuzzy: true",
        );
    }
    let mut err = McpError::invalid_params(
        message,
        Some(serde_json::json!({
            "kind": "unresolved_name",
            "field": field_override.unwrap_or("request.params.qualified_name"),
            "value": name,
            "candidates": candidates,
            "candidate_count": total,
        })),
    );
    if let Some(hint) =
        rmc_tools_common::unresolved_gap_hint::unresolved_declaration_gap_hint(snap, name)
    {
        hint.attach_to_error(&mut err);
    }
    err
}

/// The refusal of `depth: 0` (on-point slice 1, proposal 7.4.2, defect `12 I-5`): a call list
/// starts at depth 1, so 0 would ask for no list at all.
fn depth_zero_error(field: &str, what: &str) -> McpError {
    McpError::invalid_params(
        format!(
            "{field} must be between 1 and 8 for {what}: depth 1 lists the direct callers and callees, and each level above 1 adds one level of the call trees (include_call_trees); got 0"
        ),
        Some(serde_json::json!({
            "kind": "value_out_of_range",
            "field": field,
            "value": 0,
            "accepted": "1..=8",
        })),
    )
}

fn stale_navigation_refusal(error: &ViewError) -> Option<ReadinessRefusal> {
    match error {
        ViewError::StaleSnapshot {
            workspace_root,
            snapshot_fingerprint,
            current_fingerprint,
        } => Some(ReadinessRefusal::stale_snapshot(
            workspace_root,
            snapshot_fingerprint,
            current_fingerprint,
        )),
        // On-point slice 2 (proposal 8.1): the body of a changed file is refused with its reason.
        ViewError::BodyFileChanged {
            workspace_root,
            file,
        } => Some(ReadinessRefusal::body_file_changed(workspace_root, file)),
        _ => None,
    }
}

fn pending_or_interrupted_refusal(
    freshness: ReadFreshness,
    workspace_root: &Path,
) -> Option<ReadinessRefusal> {
    (freshness == ReadFreshness::PendingOrInterrupted)
        .then(|| ReadinessRefusal::pending_or_interrupted(workspace_root.display().to_string()))
}

fn observe_json_result(
    view: RenderedContextView,
    budget: Option<usize>,
    snap: &rmc_graph_store::OpenedSnapshot,
) -> Result<CallToolResult, McpError> {
    let mut value = serde_json::to_value(&view).map_err(|e| {
        McpError::internal_error(
            format!("serialize: {e}"),
            Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
        )
    })?;
    // On-point slice 4b: an object of a macro expansion file goes to the macro's call site first.
    rmc_tools_common::source_lines::ExpansionSites::new(snap).relocate(&mut value);
    rmc_tools_common::source_lines::LineLocator::new(snap).annotate(&mut value);
    lean_sites(&mut value, None);
    // On-point slice 6c (proposal 12, "byte spans only on node rows"): a module's `declared_at`,
    // a fact's `origins` and the `show_body` block give their file and lines, no byte span.
    rmc_tools_common::source_lines::drop_non_node_spans(&mut value);
    if let Some(object) = value.as_object_mut() {
        object.insert("token_cost".to_owned(), serde_json::Value::from(0usize));
    }
    rmc_tools_common::response::finalize_read_v2_result(value, Vec::new(), budget)
}

/// On-point slice 6b (proposal 12, lean rows: "call site"; report section 11, cut 7): a call row
/// (`callers`, `callees`) and the site of a callers, callees or references trail row
/// (`call_site`, `reference_site`) give their file and their line. Once the line table gave the
/// line, the byte span of the call token and a `line_end` that is the same line go, and so do a
/// `category: Other` and a `consumer_function` that is the row's own name. A reference site
/// keeps `category: Test`: it is the only role mark of a references row. A site whose file has
/// no checked line table keeps its byte span: it stays a location that can be sent back as a
/// target.
pub(crate) fn lean_sites(value: &mut serde_json::Value, key: Option<&str>) {
    use serde_json::Value;
    fn one_line(object: &mut serde_json::Map<String, Value>, span_keys: &[&str]) {
        let Some(line) = object.get("line_start").and_then(Value::as_u64) else {
            return;
        };
        for span_key in span_keys {
            object.remove(*span_key);
        }
        if object.get("line_end").and_then(Value::as_u64) == Some(line) {
            object.remove("line_end");
        }
        if object.get("category").and_then(Value::as_str) == Some("other") {
            object.remove("category");
        }
    }
    match value {
        Value::Array(items) => {
            for item in items {
                lean_sites(item, key);
            }
        }
        Value::Object(object) => {
            if matches!(key, Some("callers" | "callees")) && object.contains_key("file") {
                one_line(object, &["byte_start", "byte_end"]);
            }
            // A gap row (call coverage, semantic facts) gives its file and lines; its byte span
            // is the snapshot's, of no use to a reader once the lines are known.
            if key == Some("gaps") && object.contains_key("file") {
                one_line(object, &["byte_start", "byte_end"]);
            }
            if let Some(qname) = object
                .get("qualified_name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                && let Some(Value::Object(site)) = object.get_mut("site")
                && site
                    .get("enclosing_function")
                    .and_then(|v| v.get("qualified_name"))
                    .and_then(Value::as_str)
                    == Some(qname.as_str())
            {
                site.remove("enclosing_function");
            }
            // Call and reference trail sites drop their byte span and same-line `line_end`; a
            // re-export site (`use_path`) has no byte span and keeps its `{line_start, line_end}`.
            if let Some(Value::Object(site)) = object.get_mut("site")
                && !site.contains_key("use_path")
            {
                one_line(site, &["byte_start", "byte_end"]);
            }
            for (member_key, member) in object.iter_mut() {
                lean_sites(member, Some(member_key.as_str()));
            }
        }
        _ => {}
    }
}

/// The `zoom in` rules, each id with its sentence, for `tool_schema` (on-point slice 6c, the lean
/// envelope: a response names the rule that picked its view by the id, `data.pick.rule` and a
/// trail step's `rule`).
pub fn zoom_rule_guide() -> String {
    rmc_graph_view::ZOOM_RULE_IDS
        .iter()
        .map(|(id, sentence)| format!("{id}: {sentence}"))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
#[path = "../tests/observe_tests.rs"]
mod tests;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[path = "../tests/observe_test_support.rs"]
pub mod test_support;

#[cfg(test)]
#[path = "../tests/observe_render_tests.rs"]
mod render_tests;

#[cfg(test)]
#[path = "../tests/observe_render_context_tests.rs"]
mod render_context_tests;
