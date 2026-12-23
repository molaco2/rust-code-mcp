//! The status of an observe lens (output-7 step 3): the coverage state of the facts that its views
//! return. Discover's status rule reads a discover response (its work report, cost warnings, and
//! candidates), so observe has its own small rule with the same words: `ok` when every fact that
//! the lens returns is proved complete, else `incomplete`. The rows stay, and one
//! `coverage_incomplete` diagnostic names each capability that is not proved.
//!
//! The facts of a view, and the coverage that proves each one:
//! - The neighbor list of an item, a body, or a module lists the direct declarations of a module
//!   (the siblings or children): the Declarations of that module. A file view lists the items of
//!   a file: the Declarations of that file.
//! - A call slice (`show_callers`) and a callers or callees trail: the Calls of the focus.
//! - A re-export trail: the Bindings of the focus.
//!
//! The source text of a body has no coverage state: `show_body` takes its status only from the
//! neighbor list that it also returns. `zoom` and `follow_trail` read more than one view; their
//! status is the worst state of every view they read.

use super::{RenderOptions, RenderedContextView};
use rmc_graph_model::{
    CoverageKey, CoverageState, NodeId, NodeKind, ResolutionScope, SemanticCapability,
    SourceFileKind,
};
use rmc_graph_query::declaration_completeness::{DeclarationCompleteness, DeclarationScope};
use rmc_graph_query::prelude::SnapshotDeclarationCompletenessExt;
use rmc_graph_query::semantic_facts::SemanticReadLimits;
use rmc_graph_store::OpenedSnapshot;
use rmc_graph_view::{ContextView, Location, NavStep, TrailKind};
use serde::Serialize;

/// One capability whose facts a lens returns, and that is not proved complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LensCoverage {
    /// `declarations`, `calls`, or `bindings`.
    pub capability: &'static str,
    /// What the claim covers: `module <name>`, `crate <name>`,
    /// `workspace <name>`, `external_symbol <name>`, `file <path>`, or
    /// `item <name>`.
    pub scope: String,
    /// `incomplete` (the build recorded a gap), `unavailable` (no coverage fact proves it), or
    /// `unknown` (the read failed).
    pub state: &'static str,
    pub gap_count: usize,
    /// The view that read it, for a lens that reads more than one view: 0 is the start view of
    /// `zoom` or `follow_trail`, and 1, 2, and so on are the views after each step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
}

/// The declaration coverage claims of one focus location (without callgraph or trail claims).
///
/// Matches [`view_coverage`] when `trail` is `None` and the view has no attached callgraph,
/// enabling lightweight Step-0 coverage computation in `observe(zoom)` without materializing a
/// discarded start [`ContextView`].
pub fn location_coverage(
    snap: &OpenedSnapshot,
    focus: &Location,
    step: Option<usize>,
) -> Vec<LensCoverage> {
    let mut claims = Vec::new();
    match focus {
        Location::Item(id) | Location::Body { item: id, .. } => {
            claims.extend(item_declarations(snap, *id, step));
            claims.extend(own_declarations(snap, *id, step));
        }
        Location::Module(id) => claims.extend(module_declarations(snap, *id, step)),
        Location::File { file, .. } => claims.extend(file_declarations(snap, file, step)),
        // A workspace lists its crates and a crate its root module: no declaration list.
        _ => {}
    }
    claims
}

/// The facts of one view that are not proved complete. `trail` is the kind of the trail step that
/// made the view (a view does not record it); `step` is the index of the view in a lens that reads
/// more than one.
pub fn view_coverage(
    snap: &OpenedSnapshot,
    view: &ContextView,
    trail: Option<TrailKind>,
    step: Option<usize>,
) -> Vec<LensCoverage> {
    let mut claims = location_coverage(snap, view.focus(), step);
    if let Some(focus) = view.focus().node_id() {
        if view.callgraph().is_some() {
            claims.extend(node_capability(
                snap,
                focus,
                SemanticCapability::Calls,
                "calls",
                step,
            ));
        } else if let Some(wanted_relation) = match trail {
            Some(TrailKind::Callers) => Some("possible_caller"),
            Some(TrailKind::Callees) => Some("in_focus"),
            _ => None,
        } {
            if trail == Some(TrailKind::Callers) && !view.trail_frontier().is_empty() {
                for &frontier_node in view.trail_frontier() {
                    claims.extend(call_trail_capability(
                        snap,
                        frontier_node,
                        wanted_relation,
                        step,
                    ));
                }
            } else {
                claims.extend(call_trail_capability(snap, focus, wanted_relation, step));
            }
        }
        if matches!(trail, Some(TrailKind::References)) {
            claims.extend(node_capability(
                snap,
                focus,
                SemanticCapability::References,
                "references",
                step,
            ));
        }
        if matches!(trail, Some(TrailKind::ReExportChain | TrailKind::Importers)) {
            claims.extend(match view.focus() {
                Location::Item(_) | Location::Body { .. } => item_bindings(snap, focus, step),
                _ => node_capability(snap, focus, SemanticCapability::Bindings, "bindings", step),
            });
        }
        // On-point slice 5b (defect `13 I-5`): a dependency trail lists the imports of a module
        // or a crate. On any other focus it is empty by definition, so no gap can change it.
        let dependencies_apply = matches!(view.focus(), Location::Module(_) | Location::Crate(_));
        if matches!(trail, Some(TrailKind::Dependencies)) && dependencies_apply {
            let bindings_node = match view.focus() {
                Location::Crate(id) => snap
                    .find_root_module_of(*id)
                    .ok()
                    .flatten()
                    .unwrap_or(focus),
                _ => focus,
            };
            claims.extend(node_capability(
                snap,
                bindings_node,
                SemanticCapability::Bindings,
                "bindings",
                step,
            ));
        }
    }
    claims
}

/// The facts of every view of a trail (`views` from `Navigator::follow_trail_views`): the start
/// view is step 0, and the view after `steps[i]` is step `i + 1`.
pub fn trail_coverage(
    snap: &OpenedSnapshot,
    views: &[ContextView],
    steps: &[NavStep],
) -> Vec<LensCoverage> {
    // A `goto` step replaces the view: the views before it do not lead to the final view, so
    // the facts that only led there (their neighbor lists) do not decide the status. `steps`
    // still records the status of each view (output-9 step 4).
    // On-point slice 5b (defect `13 I-9`): the result of a `show_callers` or `follow_trail` step
    // before that `goto` is kept in its step record, so its facts do decide the status: an
    // earlier step's `incomplete` is carried into the response.
    let first = steps
        .iter()
        .rposition(|step| matches!(step, NavStep::Goto(_)))
        .map_or(0, |goto| goto + 1);
    let mut claims = Vec::new();
    for (index, view) in views.iter().enumerate() {
        let step = index.checked_sub(1).and_then(|step| steps.get(step));
        let trail = match step {
            Some(NavStep::FollowTrail(kind) | NavStep::FollowTrailGrouped { kind, .. }) => {
                Some(*kind)
            }
            _ => None,
        };
        if index >= first {
            claims.extend(view_coverage(snap, view, trail, Some(index)));
        } else if matches!(
            step,
            Some(
                NavStep::ShowCallers(_)
                    | NavStep::FollowTrail(_)
                    | NavStep::FollowTrailGrouped { .. }
            )
        ) {
            claims.extend(
                view_coverage(snap, view, trail, Some(index))
                    .into_iter()
                    .filter(|claim| claim.capability != "declarations"),
            );
        }
    }
    claims
}

/// The kind of result of the view after `step` (`None`: the start view): its neighbors (a
/// navigation step and the start), its body, its call lists, or its trail rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepResult {
    Neighbors,
    Body,
    Callgraph,
    Trail,
}

pub(crate) fn step_result(step: Option<&NavStep>) -> StepResult {
    match step {
        Some(NavStep::ShowBody) => StepResult::Body,
        Some(NavStep::ShowCallers(_)) => StepResult::Callgraph,
        Some(NavStep::FollowTrail(_) | NavStep::FollowTrailGrouped { .. }) => StepResult::Trail,
        _ => StepResult::Neighbors,
    }
}

/// Whether the result of view `index` (0: the start view; `i + 1`: the view after `steps[i]`)
/// is in the final view, the top level of the response (on-point slice 5b). A `goto` or `zoom`
/// step makes a new view, which keeps nothing of the one before; `show_body`, `show_callers`
/// and `follow_trail` keep the view and attach their result, replacing only a result of their
/// own kind.
pub(crate) fn result_survives(steps: &[NavStep], index: usize) -> bool {
    let kind = step_result(index.checked_sub(1).and_then(|step| steps.get(step)));
    steps.iter().skip(index).all(|later| {
        let later_kind = step_result(Some(later));
        later_kind != StepResult::Neighbors && later_kind != kind
    })
}

/// The record of each view of a trail (output-7 step 16b): index 0 is the start
/// view, and index `i + 1` is the view after `steps[i]`. Each record gives the
/// lens, focus, coverage completeness ([`view_coverage`]), eligible result
/// count, and where the result lives (`render_options` controls neighbor
/// eligibility via `include_siblings` and neighbor presence via
/// `shows_neighbors`).
pub fn trail_steps(
    snap: &OpenedSnapshot,
    views: &[ContextView],
    steps: &[NavStep],
    render_options: &RenderOptions,
) -> Vec<super::RenderedTrailStep> {
    let mut callers_run_hop: usize = 0;
    views
        .iter()
        .enumerate()
        .map(|(index, view)| {
            let step = index.checked_sub(1).and_then(|step| steps.get(step));
            let is_callers = matches!(
                step,
                Some(NavStep::FollowTrail(TrailKind::Callers))
                    | Some(NavStep::FollowTrailGrouped {
                        kind: TrailKind::Callers,
                        group_by_module: false,
                    })
            );
            if is_callers {
                callers_run_hop += 1;
            } else {
                callers_run_hop = 0;
            }
            let hop = (callers_run_hop >= 2).then_some(callers_run_hop);
            let trail = match step {
                Some(NavStep::FollowTrail(kind) | NavStep::FollowTrailGrouped { kind, .. }) => {
                    Some(*kind)
                }
                _ => None,
            };
            let (lens, kind, depth) = match step {
                None => ("start", None, None),
                Some(NavStep::Goto(_)) => ("goto", None, None),
                Some(NavStep::ZoomIn) => ("zoom_in", None, None),
                Some(NavStep::ZoomOut) => ("zoom_out", None, None),
                Some(NavStep::ShowBody) => ("show_body", None, None),
                Some(NavStep::ShowCallers(depth)) => ("show_callers", None, Some(*depth)),
                Some(NavStep::FollowTrail(kind) | NavStep::FollowTrailGrouped { kind, .. }) => {
                    ("follow_trail", Some(trail_kind_name(*kind)), None)
                }
                Some(_) => ("unknown", None, None),
            };
            let result_kind = step_result(step);
            let (result, result_count) = match result_kind {
                StepResult::Body => (
                    "body_lines",
                    view.body().map_or(0, |body| body.text().lines().count()),
                ),
                StepResult::Callgraph => (
                    "callers_and_callees",
                    view.callgraph()
                        .map_or(0, |calls| calls.callers().len() + calls.callees().len()),
                ),
                StepResult::Trail => ("trail_rows", view.trail().len()),
                StepResult::Neighbors => (
                    "neighbors",
                    view.neighbors()
                        .iter()
                        .filter(|slot| {
                            super::context::is_eligible_neighbor(
                                slot,
                                render_options.include_siblings,
                            )
                        })
                        .count(),
                ),
            };
            let claims = view_coverage(snap, view, trail, Some(index));
            let result_at = match result_kind {
                StepResult::Neighbors => {
                    if result_survives(steps, index) && render_options.shows_neighbors() {
                        "response"
                    } else {
                        "count_only"
                    }
                }
                StepResult::Body | StepResult::Callgraph | StepResult::Trail => {
                    if result_survives(steps, index) {
                        "response"
                    } else {
                        "step"
                    }
                }
            };
            // The rule of a zoom in reads the scale of the view it started from. On-point slice
            // 6c: the rule by its id (`tool_schema` gives the sentence).
            let rule = match step {
                Some(NavStep::ZoomIn) => index
                    .checked_sub(1)
                    .and_then(|before| views.get(before))
                    .and_then(|before| rmc_graph_view::zoom_in_rule(before.scale()))
                    .map(rmc_graph_view::zoom_rule_id),
                _ => None,
            };
            super::RenderedTrailStep {
                index,
                lens,
                kind,
                hop,
                depth,
                scale: scale_name(view.focus()),
                qualified_name: focus_name(snap, view.focus()),
                complete: claims.is_empty(),
                result,
                result_count,
                result_at,
                rule,
                body: None,
                callgraph: None,
                trail: Vec::new(),
                trail_page: None,
            }
        })
        .collect()
}

fn trail_kind_name(kind: TrailKind) -> &'static str {
    match kind {
        TrailKind::ReExportChain => "re_export_chain",
        TrailKind::Callers => "callers",
        TrailKind::Callees => "callees",
        TrailKind::References => "references",
        TrailKind::Importers => "importers",
        TrailKind::Dependencies => "dependencies",
        _ => "unknown",
    }
}

fn scale_name(location: &Location) -> &'static str {
    match location {
        Location::Workspace => "workspace",
        Location::Crate(_) => "crate",
        Location::Module(_) => "module",
        Location::Item(_) => "item",
        Location::ExternalSymbol(_) => "external_symbol",
        Location::Body { .. } => "body",
        Location::File { .. } => "file",
        Location::Cluster(_) => "cluster",
        _ => "unknown",
    }
}

/// The name of a focus: the qualified name of its node, or the path of a file view.
fn focus_name(snap: &OpenedSnapshot, location: &Location) -> Option<String> {
    match location {
        Location::File { file, .. } => Some(file.clone()),
        Location::Body { item, .. } => Some(node_label(snap, *item)),
        _ => location.node_id().map(|id| node_label(snap, id)),
    }
}

/// The gap rows of one completeness read: the most that a read allows. (The derive stopgap of
/// slice 1 classified every gap; slice 4 removed it, since the build records no Declarations gap
/// for an audited derive, and kept the read the same.)
const DECLARATION_READ_ROWS: usize = 256;

/// `ok` when every fact is proved complete (no claim), else `incomplete`.
pub fn lens_status(claims: &[LensCoverage]) -> &'static str {
    if claims.is_empty() {
        "ok"
    } else {
        "incomplete"
    }
}

impl RenderedContextView {
    /// Set the status of the lens and its one `coverage_incomplete` diagnostic. A claim that more
    /// than one view of the lens makes (the same capability and scope) is kept once, at its first
    /// view.
    /// Add one more diagnostic after the lens coverage, for example the `role_filter` of the
    /// callers. Call it after [`Self::set_lens_coverage`], which sets the list again.
    pub fn push_diagnostic(&mut self, diagnostic: serde_json::Value) {
        self.diagnostics.push(diagnostic);
    }

    pub fn set_lens_coverage(&mut self, lens: &'static str, claims: Vec<LensCoverage>) {
        let mut kept: Vec<LensCoverage> = Vec::new();
        for claim in claims {
            if !kept
                .iter()
                .any(|seen| seen.capability == claim.capability && seen.scope == claim.scope)
            {
                kept.push(claim);
            }
        }
        self.status = rmc_tools_common::wire_shape::StatusFacts {
            answered: true,
            complete: kept.is_empty(),
            exhaustive: self.status.exhaustive,
        };
        // When `status.complete` is true and the caller did not ask for `include_coverage`, omit
        // the default all-capabilities coverage one-liner so unrelated Call/Reference/Type gaps
        // do not display `coverage: { state: "incomplete" }` next to `status.complete: true`.
        if kept.is_empty() && !self.include_coverage {
            self.coverage = None;
        }
        self.diagnostics.clear();
        if kept.is_empty() {
            return;
        }
        // On-point slice 6b (report section 11, cut 9): `show_callers` gives the Calls coverage
        // of its focus in `callgraph.semantic_coverage` (state and gap rows), so a diagnostic
        // that only names that claim again is not sent.
        let calls_coverage_shown = self
            .callgraph
            .as_ref()
            .is_some_and(|callgraph| callgraph.semantic_coverage.is_some());
        if lens == "show_callers"
            && calls_coverage_shown
            && kept
                .iter()
                .all(|claim| claim.capability == "calls" && claim.step.is_none())
        {
            return;
        }
        let mut missing = Vec::new();
        for (capability, what) in [
            ("declarations", "a declaration of the listed scope"),
            ("calls", "a caller or a callee"),
            ("references", "a reference"),
            ("bindings", "a binding or re-export"),
        ] {
            if kept.iter().any(|claim| claim.capability == capability) {
                missing.push(what);
            }
        }
        // On-point slice 6b (report section 11, cut 16: text that restates its own numbers):
        // `capabilities` names each claim with its scope, state and gap count, so the message
        // gives only what they mean.
        let message = format!(
            "{lens}: the rows are true, but {} can be missing",
            missing.join(" or ")
        );
        self.diagnostics.push(serde_json::json!({
            "kind": "coverage_incomplete",
            "lens": lens,
            "message": message,
            "capabilities": kept,
        }));
    }
}

/// The Declarations of the module whose direct declarations an item's neighbors list: the nearest
/// module that holds the item (its parent, or the module of the impl, trait, or enum that holds it).
fn item_declarations(
    snap: &OpenedSnapshot,
    item: NodeId,
    step: Option<usize>,
) -> Option<LensCoverage> {
    let module = (|| -> anyhow::Result<Option<NodeId>> {
        let txn = snap.read_txn()?;
        let mut current = txn.node(item)?.and_then(|node| node.parent_id);
        while let Some(id) = current {
            let Some(node) = txn.node(id)? else {
                return Ok(None);
            };
            if node.kind == NodeKind::Module {
                return Ok(Some(id));
            }
            current = node.parent_id;
        }
        Ok(None)
    })()
    // On-point slice 5b (defect `11 I-11`): a member of a trait impl has no parent node; its
    // view reads the module that holds the impl.
    .map(|module| module.or_else(|| rmc_graph_view::impl_member_module(snap, item)));
    match module {
        Ok(Some(module)) => module_declarations(snap, module, step),
        Ok(None) => Some(LensCoverage {
            capability: "declarations",
            scope: node_scope(snap, item),
            state: "unavailable",
            gap_count: 0,
            step,
        }),
        Err(_) => Some(LensCoverage {
            capability: "declarations",
            scope: node_scope(snap, item),
            state: "unknown",
            gap_count: 0,
            step,
        }),
    }
}

/// On-point slice 4b: the Declarations gaps scoped to the item itself. A derive that no audit
/// proves namespace-neutral (clap's, say) records its gap on the type it is written on, not on the
/// file, so the type's view shows it and its module's does not. An item with no such key has no
/// claim here (unlike [`node_capability`], an absent key is not "unavailable").
fn own_declarations(
    snap: &OpenedSnapshot,
    item: NodeId,
    step: Option<usize>,
) -> Option<LensCoverage> {
    let key = CoverageKey::new(
        ResolutionScope::SemanticNode(item),
        SemanticCapability::Declarations,
    );
    match snap.coverage_state(&key) {
        Ok(Some(CoverageState::Incomplete { gaps })) => Some(LensCoverage {
            capability: "declarations",
            scope: node_scope(snap, item),
            state: "incomplete",
            gap_count: gaps.len(),
            step,
        }),
        _ => None,
    }
}

fn module_declarations(
    snap: &OpenedSnapshot,
    module: NodeId,
    step: Option<usize>,
) -> Option<LensCoverage> {
    declarations_claim(
        snap,
        DeclarationScope::Module(module),
        format!("module {}", node_label(snap, module)),
        step,
    )
}

fn file_declarations(
    snap: &OpenedSnapshot,
    path: &str,
    step: Option<usize>,
) -> Option<LensCoverage> {
    let scope = format!("file {path}");
    let file = (|| -> anyhow::Result<Option<_>> {
        let txn = snap.read_txn()?;
        for row in txn.source_files()? {
            let (id, fact) = row?;
            if fact.kind == SourceFileKind::Workspace && fact.path == path {
                return Ok(Some(id));
            }
        }
        Ok(None)
    })();
    match file {
        Ok(Some(file)) => declarations_claim(snap, DeclarationScope::File(file), scope, step),
        Ok(None) => Some(LensCoverage {
            capability: "declarations",
            scope,
            state: "unavailable",
            gap_count: 0,
            step,
        }),
        Err(_) => Some(LensCoverage {
            capability: "declarations",
            scope,
            state: "unknown",
            gap_count: 0,
            step,
        }),
    }
}

fn declarations_claim(
    snap: &OpenedSnapshot,
    scope: DeclarationScope,
    label: String,
    step: Option<usize>,
) -> Option<LensCoverage> {
    // Only the gap count is shown.
    let limits = SemanticReadLimits {
        max_rows: DECLARATION_READ_ROWS,
        ..SemanticReadLimits::default()
    };
    let (state, gap_count) = match snap.declaration_completeness(scope, limits) {
        Ok(DeclarationCompleteness::Complete { .. }) => return None,
        Ok(DeclarationCompleteness::Incomplete { total_gaps, .. }) => ("incomplete", total_gaps),
        Ok(DeclarationCompleteness::Unavailable { .. }) => ("unavailable", 0),
        Err(_) => ("unknown", 0),
    };
    Some(LensCoverage {
        capability: "declarations",
        scope: label,
        state,
        gap_count,
        step,
    })
}

/// Directional Calls coverage for a callers-only (`possible_caller`) or callees-only (`in_focus`)
/// trail: a gap inside the focus body cannot hide a caller, and a gap outside the focus cannot
/// hide a callee.
fn call_trail_capability(
    snap: &OpenedSnapshot,
    node: NodeId,
    wanted_relation: &'static str,
    step: Option<usize>,
) -> Option<LensCoverage> {
    let key = CoverageKey::new(
        ResolutionScope::SemanticNode(node),
        SemanticCapability::Calls,
    );
    let gaps = match snap.coverage_state(&key) {
        Ok(Some(CoverageState::Complete | CoverageState::NotApplicable)) => return None,
        Ok(Some(CoverageState::Incomplete { gaps })) => gaps,
        Ok(None) => {
            return Some(LensCoverage {
                capability: "calls",
                scope: node_scope(snap, node),
                state: "unavailable",
                gap_count: 0,
                step,
            });
        }
        Err(_) => {
            return Some(LensCoverage {
                capability: "calls",
                scope: node_scope(snap, node),
                state: "unknown",
                gap_count: 0,
                step,
            });
        }
    };
    let Ok(txn) = snap.read_txn() else {
        return Some(LensCoverage {
            capability: "calls",
            scope: node_scope(snap, node),
            state: "incomplete",
            gap_count: gaps.len(),
            step,
        });
    };
    let focus = txn.node(node).ok().flatten();
    let focus_file = focus.as_ref().and_then(|n| n.file.as_deref());
    let focus_span = focus.as_ref().and_then(|n| n.span);
    let mut relevant = 0usize;
    for gap_id in &gaps {
        let Ok(Some(gap)) = txn.resolution_gap(*gap_id) else {
            // Fail closed if a gap record cannot be read.
            relevant += 1;
            continue;
        };
        let file = gap
            .file
            .and_then(|file| txn.source_file(file).ok().flatten())
            .map(|file| file.path);
        let relation =
            super::context::call_gap_relation(file.as_deref(), gap.span, focus_file, focus_span);
        if relation == wanted_relation {
            relevant += 1;
        }
    }
    if relevant == 0 {
        return None;
    }
    Some(LensCoverage {
        capability: "calls",
        scope: node_scope(snap, node),
        state: "incomplete",
        gap_count: relevant,
        step,
    })
}

fn node_capability(
    snap: &OpenedSnapshot,
    node: NodeId,
    capability: SemanticCapability,
    name: &'static str,
    step: Option<usize>,
) -> Option<LensCoverage> {
    let key = CoverageKey::new(ResolutionScope::SemanticNode(node), capability);
    let (state, gap_count) = match snap.coverage_state(&key) {
        Ok(Some(CoverageState::Complete | CoverageState::NotApplicable)) => return None,
        Ok(Some(CoverageState::Incomplete { gaps })) => ("incomplete", gaps.len()),
        Ok(None) => ("unavailable", 0),
        Err(_) => ("unknown", 0),
    };
    Some(LensCoverage {
        capability: name,
        scope: node_scope(snap, node),
        state,
        gap_count,
        step,
    })
}

/// On-point slice 5b (defect `13 I-6`): the Bindings claim of an importer or re-export trail of
/// an item. The build records Bindings coverage per module (every module is complete when the
/// binding fixed point converged), and on an item only as a gap: an unresolved `use` whose
/// candidates name the item gives the item that gap. So an item with no key of its own is not
/// "unavailable": its claim is the gap of its own key when it has one; else the trail is proved
/// by the Bindings coverage of the module that declares it (complete when the fixed point
/// converged) or, when that module has its own gaps, of the root module of its crate.
fn item_bindings(snap: &OpenedSnapshot, item: NodeId, step: Option<usize>) -> Option<LensCoverage> {
    let state = |node: NodeId| {
        snap.coverage_state(&CoverageKey::new(
            ResolutionScope::SemanticNode(node),
            SemanticCapability::Bindings,
        ))
    };
    match state(item) {
        Ok(Some(CoverageState::Complete | CoverageState::NotApplicable)) => return None,
        Ok(Some(CoverageState::Incomplete { .. })) | Err(_) => {
            return node_capability(snap, item, SemanticCapability::Bindings, "bindings", step);
        }
        Ok(None) => {}
    }
    let (module, root) = (|| -> anyhow::Result<(Option<NodeId>, Option<NodeId>)> {
        let txn = snap.read_txn()?;
        let mut current = txn.node(item)?.and_then(|node| node.parent_id);
        let mut module = None;
        while let Some(id) = current {
            let Some(node) = txn.node(id)? else { break };
            if node.kind == NodeKind::Module {
                module = Some(id);
                break;
            }
            current = node.parent_id;
        }
        let krate = txn.node(item)?.and_then(|node| node.crate_id);
        drop(txn);
        let root = match krate {
            Some(krate) => snap.find_root_module_of(krate)?,
            None => None,
        };
        Ok((module, root))
    })()
    .unwrap_or((None, None));
    let proved = |node: Option<NodeId>| {
        node.is_some_and(|node| {
            matches!(
                state(node),
                Ok(Some(CoverageState::Complete | CoverageState::NotApplicable))
            )
        })
    };
    if proved(module) || proved(root) {
        return None;
    }
    Some(LensCoverage {
        capability: "bindings",
        scope: node_scope(snap, item),
        state: "unavailable",
        gap_count: 0,
        step,
    })
}

fn node_kind_scope_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Item => "item",
        NodeKind::Module => "module",
        NodeKind::Crate => "crate",
        NodeKind::Workspace => "workspace",
        NodeKind::ExternalSymbol => "external_symbol",
    }
}

fn node_scope(snap: &OpenedSnapshot, node: NodeId) -> String {
    match snap
        .read_txn()
        .ok()
        .and_then(|txn| txn.node(node).ok().flatten())
    {
        Some(record) => format!(
            "{} {}",
            node_kind_scope_label(record.kind),
            record.qualified_name
        ),
        None => format!("item {}", node.to_hex()),
    }
}

fn node_label(snap: &OpenedSnapshot, node: NodeId) -> String {
    snap.read_txn()
        .ok()
        .and_then(|txn| txn.node(node).ok().flatten())
        .map(|node| node.qualified_name)
        .unwrap_or_else(|| node.to_hex())
}

#[cfg(test)]
#[path = "../tests/observe_render_coverage_tests.rs"]
mod tests;
