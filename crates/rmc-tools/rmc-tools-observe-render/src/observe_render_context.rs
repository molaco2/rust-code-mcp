//! Build rendered views, map pins, call coverage, and bounded body/list pages.

use std::collections::BTreeMap;

use super::coverage::{StepResult, step_result};
use super::{
    CallRowEnd, MAX_CALL_GAP_REASONS, RenderOptions, RenderedBodySlice, RenderedCallCoverage,
    RenderedCallGap, RenderedCallRow, RenderedCallSlice, RenderedCalleeTree, RenderedCallerTree,
    RenderedClusterPin, RenderedContextView, RenderedCratePin, RenderedLocation,
    RenderedLocationKind, RenderedMapPane, RenderedMapScope, RenderedModulePin,
    RenderedNeighborSlot, RenderedNodePin, RenderedTrailStep, RenderedTypedCalls,
    RenderedWholeBody, RenderedWireSpan, RenderedZoomCandidate, RenderedZoomPick,
    ZOOM_PICK_CANDIDATE_LIMIT, cluster_id_to_hex, cut_page, cut_page_with_limit_hint,
    merge_export_namespaces, optional_cut_page, truncate_cloned,
};
use crate::params::CallListParam;
use crate::response_shape::{IdStyle, RenderPolicy, SHORT_ID_HEX_LEN, Verbosity, render_node_id};
use rmc_graph_model::{
    CoverageKey, CoverageState, NodeKind, ResolutionGapKind, ResolutionScope, SemanticCapability,
};
use rmc_graph_query::model::{EnrichedBinding, ModuleDependencySymbol};
use rmc_graph_view::{
    BodySlice, CallSiteRef, CallSlice, ClusterId, ClusterPin, ContextView, CratePin, Location,
    MapPane, ModuleDependencyDetail, ModulePin, NavStep, NeighborSlot, NodePin, ReexportHop,
    ReexportSite, ReferenceSite, UsageSummaryDetail, ViewOptions, ZoomPick, map_pane_scope_key,
};
use rmc_tools_common::wire_shape::{
    RoleNode, StatusFacts, WirePage, serialize_snake_map_keys, snake_name, source_visibility,
};
use serde::Serialize;

/// Split a non-Cargo `target_kind` (`"Item.Struct"`, `"Module"`, `"ExternalSymbol"`, `"Struct"`)
/// into `(node_kind, item_kind)` matching envelope-v2 rules: item targets emit only `item_kind`,
/// non-item node targets emit only `node_kind`.
pub(crate) fn split_non_cargo_target_kind(kind: &str) -> (Option<String>, Option<String>) {
    if let Some(item) = kind.strip_prefix("Item.") {
        return (None, Some(snake_name(item)));
    }
    if matches!(
        kind,
        "Workspace" | "Crate" | "Module" | "Item" | "ExternalSymbol" | "File"
    ) {
        return (Some(snake_name(kind)), None);
    }
    (None, Some(snake_name(kind)))
}

/// Unified envelope-v2 wire site wrapper for `ReexportSite`, `CallSiteRef`, and `ReferenceSite`.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum RenderedWireSite {
    Reexport {
        file: String,
        line_start: u32,
        line_end: u32,
        use_path: String,
    },
    Call {
        file: String,
        byte_start: u32,
        byte_end: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        callee: Option<RoleNode>,
    },
    Reference {
        #[serde(skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(flatten, skip_serializing_if = "Option::is_none")]
        span: Option<RenderedWireSpan>,
        category: String,
        reference_kind: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        enclosing_module: Option<RoleNode>,
        #[serde(skip_serializing_if = "Option::is_none")]
        enclosing_function: Option<RoleNode>,
    },
}

impl From<&ReexportSite> for RenderedWireSite {
    fn from(site: &ReexportSite) -> Self {
        Self::Reexport {
            file: site.file().to_owned(),
            line_start: site.line(),
            line_end: site.line(),
            use_path: site.use_path().to_owned(),
        }
    }
}

impl From<&CallSiteRef> for RenderedWireSite {
    fn from(site: &CallSiteRef) -> Self {
        let [byte_start, byte_end] = site.span();
        Self::Call {
            file: site.file().to_owned(),
            byte_start,
            byte_end,
            callee: site.callee().map(RoleNode::named),
        }
    }
}

impl From<&ReferenceSite> for RenderedWireSite {
    fn from(site: &ReferenceSite) -> Self {
        Self::Reference {
            file: site.file.clone(),
            span: site.span.map(|[byte_start, byte_end]| RenderedWireSpan {
                byte_start,
                byte_end,
            }),
            category: snake_name(&site.category),
            reference_kind: site.reference_kind.clone(),
            enclosing_module: site.consumer_module.clone().map(RoleNode::named),
            enclosing_function: site.consumer_function.clone().map(RoleNode::named),
        }
    }
}

/// Envelope-v2 wrapper for `rmc_graph_view::UsageSummaryDetail`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RenderedWireUsageSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) consumer: Option<RoleNode>,
    pub(crate) total_count: usize,
    #[serde(serialize_with = "serialize_snake_map_keys")]
    pub(crate) category_breakdown: BTreeMap<String, usize>,
}

impl From<&UsageSummaryDetail> for RenderedWireUsageSummary {
    fn from(detail: &UsageSummaryDetail) -> Self {
        Self {
            consumer: detail.consumer_crate.clone().map(RoleNode::named),
            total_count: detail.total_count,
            category_breakdown: detail.category_breakdown.clone(),
        }
    }
}

/// Envelope-v2 wrapper for `rmc_graph_query::model::EnrichedBinding`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RenderedWireBinding {
    pub(crate) visible_name: String,
    pub(crate) namespace: String,
    pub(crate) binding_kind: String,
    pub(crate) visibility: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from_module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) qualified_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item_kind: Option<String>,
}

impl From<&EnrichedBinding> for RenderedWireBinding {
    fn from(binding: &EnrichedBinding) -> Self {
        let visibility = match binding.from_module.as_deref() {
            Some(from_module) => source_visibility(&binding.visibility, from_module),
            None => binding.visibility.clone(),
        };
        let (node_kind, item_kind) = binding
            .target_kind
            .as_deref()
            .map(split_non_cargo_target_kind)
            .unwrap_or((None, None));
        Self {
            visible_name: binding.visible_name.clone(),
            namespace: snake_name(binding.namespace),
            binding_kind: snake_name(binding.kind),
            visibility,
            from_module: binding.from_module.clone(),
            qualified_name: binding.target.clone(),
            node_kind,
            item_kind,
        }
    }
}

/// Envelope-v2 wrapper for `rmc_graph_query::model::ModuleDependencySymbol`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RenderedWireModuleDependencySymbol {
    pub(crate) qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item_kind: Option<String>,
    pub(crate) import_count: usize,
    pub(crate) usage_count: usize,
    pub(crate) binding_kinds: Vec<String>,
}

impl From<&ModuleDependencySymbol> for RenderedWireModuleDependencySymbol {
    fn from(symbol: &ModuleDependencySymbol) -> Self {
        let (node_kind, item_kind) = split_non_cargo_target_kind(&symbol.target_kind);
        Self {
            qualified_name: symbol.target_qualified.clone(),
            node_kind,
            item_kind,
            import_count: symbol.import_count,
            usage_count: symbol.usage_count,
            binding_kinds: symbol
                .binding_kinds
                .iter()
                .map(|kind| snake_name(kind))
                .collect(),
        }
    }
}

const OVERVIEW_DEPENDENCY_SYMBOL_LIMIT: usize = 5;
const OVERVIEW_DEPENDENCY_IMPORT_FALLBACK_LIMIT: usize = 5;
const INSPECT_DEPENDENCY_SYMBOL_LIMIT: usize = 15;
const INSPECT_DEPENDENCY_IMPORT_LIMIT: usize = 15;

/// Envelope-v2 wrapper for `rmc_graph_view::ModuleDependencyDetail`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RenderedWireModuleDependency {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) crate_name: Option<String>,
    pub(crate) import_count: usize,
    pub(crate) usage_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) symbols: Vec<RenderedWireModuleDependencySymbol>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) symbols_page: Option<WirePage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) imports: Vec<RenderedWireBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) imports_page: Option<WirePage>,
    #[serde(skip_serializing_if = "super::is_false")]
    pub(crate) self_module: bool,
}

fn dependency_limits(
    detail: &ModuleDependencyDetail,
    verbosity: Verbosity,
) -> (Option<usize>, Option<usize>) {
    match verbosity {
        Verbosity::Overview => (
            Some(OVERVIEW_DEPENDENCY_SYMBOL_LIMIT),
            Some(if detail.symbols.is_empty() {
                OVERVIEW_DEPENDENCY_IMPORT_FALLBACK_LIMIT
            } else {
                0
            }),
        ),
        Verbosity::Inspect => (
            Some(INSPECT_DEPENDENCY_SYMBOL_LIMIT),
            Some(INSPECT_DEPENDENCY_IMPORT_LIMIT),
        ),
        Verbosity::Debug => (None, None),
    }
}

fn dependency_list_page(
    returned: usize,
    total: usize,
    verbosity: Verbosity,
    order_by: &'static str,
) -> Option<WirePage> {
    let mut page = cut_page(returned, total).with_order_by(order_by);
    if !page.has_more {
        return None;
    }
    page.hint = match verbosity {
        Verbosity::Overview => {
            Some("detail=\"inspect\" lists up to 15; detail=\"debug\" lists all".to_string())
        }
        Verbosity::Inspect => Some("detail=\"debug\" lists all".to_string()),
        Verbosity::Debug => None,
    };
    Some(page)
}

/// Render a module dependency bounded by `policy.verbosity`, stripping the
/// redundant `from_module` echo on every `imports` entry.
pub(crate) fn render_module_dependency(
    detail: &ModuleDependencyDetail,
    policy: &RenderPolicy,
) -> RenderedWireModuleDependency {
    let has_upper = detail.target_kind.chars().any(|ch| ch.is_ascii_uppercase());
    let (target_kind, node_kind, item_kind) = if has_upper {
        let (nk, ik) = split_non_cargo_target_kind(&detail.target_kind);
        (None, nk, ik)
    } else {
        (Some(detail.target_kind.clone()), None, None)
    };
    let (symbol_limit, import_limit) = dependency_limits(detail, policy.verbosity);
    let total_symbols = detail.symbols.len();
    let returned_symbols = symbol_limit.map_or(total_symbols, |limit| limit.min(total_symbols));
    let symbols = detail
        .symbols
        .iter()
        .take(returned_symbols)
        .map(RenderedWireModuleDependencySymbol::from)
        .collect();
    let symbols_page = dependency_list_page(
        returned_symbols,
        total_symbols,
        policy.verbosity,
        "qualified_name",
    );

    let total_imports = detail.imports.len();
    let returned_imports = import_limit.map_or(total_imports, |limit| limit.min(total_imports));
    let imports = detail
        .imports
        .iter()
        .take(returned_imports)
        .map(|binding| {
            let mut rendered = RenderedWireBinding::from(binding);
            rendered.from_module = None;
            rendered
        })
        .collect();
    let imports_page = dependency_list_page(
        returned_imports,
        total_imports,
        policy.verbosity,
        rmc_graph_view::EXPORTS_ORDER_BY,
    );

    RenderedWireModuleDependency {
        target_kind,
        node_kind,
        item_kind,
        crate_name: detail.target_crate.clone(),
        import_count: detail.import_count,
        usage_count: detail.usage_count,
        symbols,
        symbols_page,
        imports,
        imports_page,
        self_module: detail.self_module,
    }
}

/// Envelope-v2 wrapper for `rmc_graph_view::ReexportHop`.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RenderedWireReexportHop {
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) line_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) line_end: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) use_path: Option<String>,
}

impl From<&ReexportHop> for RenderedWireReexportHop {
    fn from(hop: &ReexportHop) -> Self {
        Self {
            path: hop.path.clone(),
            file: hop.file.clone(),
            line_start: hop.line,
            line_end: hop.line,
            use_path: hop.use_path.clone(),
        }
    }
}

impl RenderedContextView {
    pub fn from_snapshot(
        view: &ContextView,
        view_options: &ViewOptions,
        render_options: &RenderOptions,
        snapshot: &rmc_graph_store::OpenedSnapshot,
    ) -> Result<Self, rmcp::ErrorData> {
        let mut rendered = Self::from_view(view, view_options, render_options);
        if let Some(focal) = view.focal_node()
            && let Some(pin) = rendered.focal_node.as_mut()
        {
            // The rule that discover rows use: one coverage summary, and the node's own facts
            // only with `include_coverage`.
            let mut facts = crate::native_fact_reads::RowFactReader::new(
                snapshot,
                render_options.policy,
                render_options.include_coverage,
                false,
            );
            pin.semantic_facts = facts
                .read(focal.id(), &pin.qualified_name)
                .map_err(|error| {
                    rmcp::ErrorData::internal_error(
                        format!("read native facts: {error}"),
                        Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
                    )
                })?;
            rendered.coverage = facts.summary();
            // On-point slice 6a (defects `09 I-4`, `09 I-11`, `09 I-17`, `15 I-5`): the one
            // declaration renderer of both tools gives the signature and the visibility.
            let mut declarations =
                rmc_tools_common::declaration::DeclarationRenderer::new(snapshot);
            pin.signature = declarations.signature_of(focal.id());
            if let Some(visibility) = declarations.visibility_of(focal.id()) {
                pin.visibility = Some(rmc_graph_view::Visibility::parse(&visibility));
            }
        }
        if let Some(callgraph) = rendered.callgraph.as_mut()
            && let Some(focal) = view.focal_node()
        {
            let include_call_gaps = render_options.include_coverage || render_options.policy.debug;
            callgraph.semantic_coverage = Some(
                render_call_coverage(
                    snapshot,
                    focal.id(),
                    &render_options.policy,
                    include_call_gaps,
                )
                .map_err(|error| {
                    rmcp::ErrorData::internal_error(
                        format!("read call coverage: {error}"),
                        Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
                    )
                })?,
            );
        }
        // On-point slice 6b (report section 11, cut 10): the typed call sites are the tools'
        // internal accounting of the call rows; they are read only for `detail: debug` or
        // `debug: true`.
        if let Some(callgraph) = rendered.callgraph.as_mut()
            && let Some(focal) = view.focal_node()
            && render_options.policy.shows_internals()
        {
            let limits = rmc_graph_query::semantic_facts::SemanticReadLimits::default();
            let outgoing = crate::native_fact_reads::read_calls(
                snapshot,
                focal.id(),
                limits,
                &render_options.policy,
                false,
                render_options.callsite_limit,
                // The callees: only the callee kinds filter them; their caller is the focus.
                (None, render_options.native_callee_kinds.as_ref()),
            )
            .map_err(|error| {
                rmcp::ErrorData::internal_error(
                    format!("read typed calls: {error}"),
                    Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
                )
            })?;
            let incoming = crate::native_fact_reads::read_calls_in_crate(
                snapshot,
                focal.id(),
                limits,
                &render_options.policy,
                true,
                render_options.callsite_limit,
                // The callers: only the caller kinds and optional caller_crate filter them; their callee is the focus.
                (render_options.native_caller_kinds.as_ref(), None),
                render_options.native_caller_crate.as_deref(),
            )
            .map_err(|error| {
                rmcp::ErrorData::internal_error(
                    format!("read typed callers: {error}"),
                    Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
                )
            })?;
            callgraph.typed_calls = Some(typed_calls(
                outgoing,
                incoming,
                render_options.include_coverage,
            ));
        }
        Ok(rendered)
    }

    pub(crate) fn from_view(
        view: &ContextView,
        view_options: &ViewOptions,
        render_options: &RenderOptions,
    ) -> Self {
        let policy = &render_options.policy;
        let (neighbors, neighbors_page) = if render_options.shows_neighbors() {
            let (neighbors, neighbors_cut) = render_neighbors_by_kind(
                view.neighbors(),
                render_options.neighbor_limit,
                render_options.include_siblings,
                policy,
            );
            // On-point slice 1 (proposal 7.6.3): a cut neighbour list names the option that lists
            // the rest. The trail gets a ready request from its lens (`set_list_next_step`).
            let neighbors_page = optional_cut_page(
                cut_page_with_limit_hint(
                    neighbors_cut.returned.unwrap_or(0),
                    neighbors_cut.total.unwrap_or(0),
                    "neighbor_limit",
                )
                .with_order_by(rmc_graph_view::neighbors_order_by(view.focus())),
            );
            (Some(neighbors), neighbors_page)
        } else {
            (None, None)
        };
        let (trail, trail_cut) =
            render_neighbor_slots(view.trail(), render_options.trail_limit, policy);
        let trail_page = optional_cut_page(trail_cut);
        // Exports are capped (never disabled) by default on `goto`/`zoom`; on
        // `follow_trail` they are opt-in (`exports_limit: Some(0)` omits both
        // `exports` and `exports_page`). Explicit `include_exports: false`
        // omits `exports` while reporting the total in `exports_page`.
        let (exports, exports_page) = if render_options.omits_exports_section() {
            (None, None)
        } else {
            // One entry per name: bindings of one name in several namespaces
            // merge first so the cap and counts are about names.
            let all_exports = merge_export_namespaces(view.exports());
            let (exports, exports_page) = if render_options.shows_exports() {
                let (exports, cut) = truncate_cloned(&all_exports, render_options.exports_limit);
                let cut = cut_page_with_limit_hint(
                    cut.returned.unwrap_or(0),
                    cut.total.unwrap_or(0),
                    "exports_limit",
                )
                .with_order_by(rmc_graph_view::EXPORTS_ORDER_BY);
                (exports, optional_cut_page(cut))
            } else {
                let mut cut =
                    cut_page(0, all_exports.len()).with_order_by(rmc_graph_view::EXPORTS_ORDER_BY);
                if cut.has_more {
                    cut.hint = Some("include_exports=true lists them".to_string());
                }
                (Vec::new(), optional_cut_page(cut))
            };
            // Only a module or crate focus has exports; an item or body focus
            // gives no empty list.
            let exports_apply = !all_exports.is_empty()
                || matches!(view.focus(), Location::Module(_) | Location::Crate(_));
            let exports = (exports_apply && render_options.shows_exports()).then_some(exports);
            (exports, exports_page)
        };
        let body = view
            .body()
            .map(|body| render_body(body, render_options.body_line_limit));
        let mut focus = render_location(view.focus(), policy);
        let mut focal_node = view.focal_node().map(|pin| render_node_pin(pin, policy));
        // A body view gives its byte range and lines one time, in `body`: the body focus and a
        // focal node with the same range do not repeat them (the response adds lines to a span).
        if let Some(body) = &body {
            let whole = body.whole.and_then(|w| w.span).unwrap_or(body.span);
            if matches!(focus.scale, RenderedLocationKind::Body) && focus.span == Some(whole) {
                focus.span = None;
            }
            // The body starts at the start of the item's first line (its indentation, on-point
            // slice 5b), so the item's own span ends with it and starts inside its first line.
            if let Some(pin) = focal_node.as_mut()
                && pin.span.is_some_and(|span| {
                    span.byte_end == whole.byte_end && span.byte_start >= whole.byte_start
                })
                && pin.file.as_deref() == Some(body.file.as_str())
            {
                pin.span = None;
            }
            // On-point slice 6b (report section 11, cut 14): the body text starts at the item's
            // first doc line, so the focal node does not send its doc comment and attributes again.
            if let Some(pin) = focal_node.as_mut()
                && !pin.attributes.is_empty()
                && pin
                    .attributes
                    .iter()
                    .all(|attribute| body.text.contains(attribute.trim()))
            {
                pin.attributes.clear();
            }
        }
        // On-point slice 6b: the doc comment and attributes belong to the views of the node
        // (`goto`, `zoom`); a `show_callers` or `follow_trail` view answers with its call lists or
        // its trail, so its focal node gives its name, location and signature only.
        if (view.callgraph().is_some() || !view.trail().is_empty())
            && let Some(pin) = focal_node.as_mut()
        {
            pin.attributes.clear();
        }
        Self {
            status: StatusFacts::of_word("ok"),
            include_coverage: render_options.include_coverage,
            diagnostics: Vec::new(),
            focus,
            map_pane: render_map_pane(view.map_pane(), view_options, render_options),
            focal_node,
            coverage: None,
            neighbors,
            neighbors_page,
            trail,
            trail_page,
            callgraph: view.callgraph().map(|callgraph| {
                let focus = view.focal_node().map(|pin| pin.qualified_name());
                render_call_slice(callgraph, render_options, focus)
            }),
            exports,
            exports_page,
            body,
            pick: None,
            steps: Vec::new(),
            page: None,
            token_cost: view.token_cost(),
        }
    }

    /// Give the rule of a `zoom in` and the views that it ranked (output-7 step 16b): the first
    /// [`ZOOM_PICK_CANDIDATE_LIMIT`] candidates, and the count of all of them.
    pub fn set_zoom_pick(&mut self, pick: &ZoomPick, render_options: &RenderOptions) {
        let policy = &render_options.policy;
        let candidates: Vec<RenderedZoomCandidate> = pick
            .candidates()
            .iter()
            .take(ZOOM_PICK_CANDIDATE_LIMIT)
            .map(|candidate| {
                let item_kind = candidate.item_kind();
                let loc = render_location(candidate.location(), policy);
                // `{scale: item}` with nothing else repeats what `item_kind` already says.
                let loc_repeats_item_kind = matches!(loc.scale, RenderedLocationKind::Item)
                    && item_kind.is_some()
                    && loc.id.is_none()
                    && loc.file.is_none();
                let salience = candidate.salience();
                RenderedZoomCandidate {
                    qualified_name: candidate.qualified_name().to_string(),
                    loc: (!loc_repeats_item_kind).then_some(loc),
                    item_kind,
                    uses: salience.and_then(|salience| salience.callers.or(salience.referrers)),
                    salience: policy
                        .shows_internals()
                        .then(|| {
                            salience.cloned().map(|mut salience| {
                                salience.visibility =
                                    rmc_tools_common::declaration::normalize_written_visibility(
                                        salience.visibility.as_deref(),
                                    );
                                salience
                            })
                        })
                        .flatten(),
                }
            })
            .collect();
        let returned = candidates.len();
        let total = pick.candidates().len();
        self.pick = Some(RenderedZoomPick {
            // On-point slice 6c (the lean envelope): the rule by its id; `tool_schema` gives
            // its sentence, which is the same in every response.
            rule: rmc_graph_view::zoom_rule_id(pick.rule()),
            candidates,
            candidates_page: cut_page(returned, total)
                .with_order_by(zoom_pick_order_by(pick.rule())),
        });
    }

    /// Record the steps of a `follow_trail` (output-7 step 16b): the start view, then the view
    /// after each step, with the status and the result count of each one.
    pub fn set_trail_steps(&mut self, steps: Vec<RenderedTrailStep>) {
        self.steps = steps;
    }

    /// On-point slice 5b (defect `13 I-9`): every step's result is kept. The top level holds the
    /// final view, so the last body, call lists and trail that no later step replaced (`result_at:
    /// response`). A result that a later step replaced (a later step of its kind, or a `goto` or
    /// `zoom`, which leaves its view) is rendered into its own step record (`result_at: step`),
    /// with the caps of the request. `call_trees[i]` is the `include_call_trees` of `steps[i]`,
    /// when that step sent one. Call after [`Self::set_trail_steps`].
    pub fn keep_step_results(
        &mut self,
        views: &[ContextView],
        steps: &[NavStep],
        render_options: &RenderOptions,
        call_trees: &[Option<bool>],
    ) {
        let policy = render_options.policy;
        let mut surviving_trail_order: Option<&'static str> = None;
        for record in &mut self.steps {
            let step = record.index.checked_sub(1);
            let nav_step = step.and_then(|step| steps.get(step));
            let trail_order = match nav_step {
                Some(NavStep::FollowTrail(kind)) => {
                    Some(rmc_graph_view::trail_order_by(*kind, false))
                }
                Some(NavStep::FollowTrailGrouped {
                    kind,
                    group_by_module,
                }) => Some(rmc_graph_view::trail_order_by(*kind, *group_by_module)),
                _ => None,
            };
            if record.result_at == "response" && trail_order.is_some() {
                surviving_trail_order = trail_order;
                continue;
            }
            if record.result_at != "step" {
                continue;
            }
            let Some(view) = views.get(record.index) else {
                continue;
            };
            match step_result(nav_step) {
                StepResult::Body => {
                    record.body = view
                        .body()
                        .map(|body| render_body(body, render_options.body_line_limit));
                }
                StepResult::Callgraph => {
                    let trees = step
                        .and_then(|step| call_trees.get(step).copied().flatten())
                        .unwrap_or(render_options.include_call_trees);
                    let options = render_options.clone().with_call_trees(trees);
                    let focus = view.focal_node().map(|pin| pin.qualified_name());
                    record.callgraph = view
                        .callgraph()
                        .map(|callgraph| render_call_slice(callgraph, &options, focus));
                }
                StepResult::Trail => {
                    let (rows, cut) =
                        render_neighbor_slots(view.trail(), render_options.trail_limit, &policy);
                    record.trail = rows;
                    let mut page = cut_page_with_limit_hint(
                        cut.returned.unwrap_or(0),
                        cut.total.unwrap_or(0),
                        "trail_limit",
                    );
                    if let Some(order) = trail_order {
                        page = page.with_order_by(order);
                    }
                    record.trail_page = optional_cut_page(page);
                }
                StepResult::Neighbors => {}
            }
        }
        if let (Some(page), Some(order)) = (self.trail_page.as_mut(), surviving_trail_order) {
            page.order_by = Some(order.to_owned());
        }
    }

    /// The kept trails of earlier steps that `trail_limit` cut: each step index and the rows it
    /// returned (on-point slice 5b).
    pub fn cut_step_trails(&self) -> Vec<(usize, usize)> {
        self.steps
            .iter()
            .filter_map(|record| {
                let page = record.trail_page.as_ref().filter(|page| page.has_more)?;
                Some((record.index, page.returned.unwrap_or(0)))
            })
            .collect()
    }

    /// Give the cut kept trail of step `index` the request that pages on after its cut.
    pub fn set_step_trail_next_step(&mut self, index: usize, next_step: serde_json::Value) {
        if let Some(page) = self
            .steps
            .iter_mut()
            .find(|record| record.index == index)
            .and_then(|record| record.trail_page.as_mut())
            .filter(|page| page.has_more)
        {
            page.next_step = Some(next_step);
        }
    }

    /// The kept `show_callers` steps whose callers or callees were cut by `callsite_limit`:
    /// `(step_index, "callers" | "callees", returned)`.
    pub fn cut_step_callgraphs(&self) -> Vec<(usize, &'static str, usize)> {
        let mut out = Vec::new();
        for record in &self.steps {
            let Some(callgraph) = record.callgraph.as_ref() else {
                continue;
            };
            if callgraph.callers_page.has_more {
                out.push((
                    record.index,
                    "callers",
                    callgraph.callers_page.returned.unwrap_or(0),
                ));
            }
            if callgraph.callees_page.has_more {
                out.push((
                    record.index,
                    "callees",
                    callgraph.callees_page.returned.unwrap_or(0),
                ));
            }
        }
        out
    }

    /// Give a cut callers or callees list of kept step `index` the paged `show_callers` request
    /// for its remaining rows.
    pub fn set_step_callgraph_next_step(
        &mut self,
        index: usize,
        list: &str,
        next_step: serde_json::Value,
    ) {
        let Some(callgraph) = self
            .steps
            .iter_mut()
            .find(|record| record.index == index)
            .and_then(|record| record.callgraph.as_mut())
        else {
            return;
        };
        let page = match list {
            "callers" => &mut callgraph.callers_page,
            "callees" => &mut callgraph.callees_page,
            _ => return,
        };
        if page.has_more {
            page.next_step = Some(next_step);
        }
    }

    /// Whether any kept non-top-level step record (`result_at: step`) was truncated by a cap.
    pub fn has_cut_step_results(&self) -> bool {
        self.steps.iter().any(|record| {
            record.trail_page.as_ref().is_some_and(|p| p.has_more)
                || record
                    .body
                    .as_ref()
                    .is_some_and(RenderedBodySlice::is_truncated)
                || record.callgraph.as_ref().is_some_and(|callgraph| {
                    callgraph.callers_page.has_more || callgraph.callees_page.has_more
                })
        })
    }

    /// Mark the envelope-v2 status as `exhaustive: false` while preserving `answered` and
    /// `complete` (used when a non-paged trail step truncates rows with no top-level pagination).
    pub fn mark_non_exhaustive(&mut self) {
        self.status.exhaustive = false;
    }

    pub fn body_file(&self) -> Option<&str> {
        self.body.as_ref().map(|body| body.file.as_str())
    }

    /// The line count of the whole body, when the view has one.
    pub fn body_line_count(&self) -> Option<usize> {
        self.body.as_ref().map(RenderedBodySlice::total_line_count)
    }

    /// The rows of a list before paging: `list` is `trail`, `callers`, or `callees`.
    pub fn list_len(&self, list: &str) -> Option<usize> {
        match list {
            "trail" => Some(self.trail.len()),
            "callers" => self
                .callgraph
                .as_ref()
                .map(|callgraph| callgraph.callers.len()),
            "callees" => self
                .callgraph
                .as_ref()
                .map(|callgraph| callgraph.callees.len()),
            _ => None,
        }
    }

    /// The rows that an unpaged list returned, when a cap cut it: `list` is `trail`, `callers`,
    /// or `callees`. `None` when the list is whole (or the view has none).
    pub fn cut_list_rows(&self, list: &str) -> Option<usize> {
        let page = match list {
            "trail" => self.trail_page.as_ref()?,
            "callers" => &self.callgraph.as_ref()?.callers_page,
            "callees" => &self.callgraph.as_ref()?.callees_page,
            _ => return None,
        };
        page.has_more.then(|| page.returned.unwrap_or(0))
    }

    /// Give a cut list the request that pages on after its cut (on-point slice 1, proposal
    /// 7.6.3): `next_step` of its page block. A whole list is left as it is.
    pub fn set_list_next_step(&mut self, list: &str, next_step: serde_json::Value) {
        let page = match list {
            "trail" => match self.trail_page.as_mut() {
                Some(page) => page,
                None => return,
            },
            "callers" => match self.callgraph.as_mut() {
                Some(callgraph) => &mut callgraph.callers_page,
                None => return,
            },
            "callees" => match self.callgraph.as_mut() {
                Some(callgraph) => &mut callgraph.callees_page,
                None => return,
            },
            _ => return,
        };
        if page.has_more {
            page.next_step = Some(next_step);
        }
    }

    /// A body that a line limit cut from its first line (the `overview` preset, or an explicit
    /// `body_line_limit`) gets a body page with a cursor to the rest (on-point slice 1, proposal
    /// 7.6.1, defect `11 I-4`). `next_cursor` gets the body line where the next page starts.
    /// Returns whether the body was cut.
    pub fn continue_cut_body(&mut self, next_cursor: impl FnOnce(usize) -> Option<String>) -> bool {
        let Some(body) = self.body.as_ref() else {
            return false;
        };
        let returned = body.returned_line_count();
        let total = body.total_line_count();
        let cut_at_start = returned > 0
            && body.is_truncated()
            && body.whole.map(|w| w.line_start) == Some(body.line_start)
            && returned < total;
        if !cut_at_start || self.page.is_some() {
            return false;
        }
        self.page = Some(
            WirePage::from_observe_pagination(
                "body_lines",
                0,
                None,
                returned,
                total,
                true,
                next_cursor(returned),
            )
            .with_order_by("line_number"),
        );
        true
    }

    pub fn full_body_text(&self) -> Option<&str> {
        self.body.as_ref().map(|body| body.text.as_str())
    }

    pub fn apply_body_page(
        &mut self,
        offset: usize,
        limit: usize,
        max_bytes: usize,
        next_cursor: impl FnOnce(usize) -> Option<String>,
    ) -> Result<(), &'static str> {
        let body = self.body.as_mut().ok_or("body_missing")?;
        if body.whole.is_some() {
            // A line limit already cut the text; a page needs the whole body.
            return Err("body_already_limited");
        }
        let (total, returned) = {
            let lines = body.text.lines().collect::<Vec<_>>();
            let total = lines.len();
            if offset > total {
                return Err("line_offset_out_of_range");
            }
            let mut returned = 0usize;
            let mut bytes = 0usize;
            while offset + returned < total && returned < limit {
                let line = lines[offset + returned];
                let separator = usize::from(returned > 0);
                if bytes + separator + line.len() > max_bytes {
                    if returned == 0 {
                        return Err("body_line_exceeds_byte_cap");
                    }
                    break;
                }
                bytes += separator + line.len();
                returned += 1;
            }
            (total, returned)
        };
        let end = offset + returned;
        body.keep_lines(offset, returned);
        let has_more = returned > 0 && end < total;
        body.lines_page.has_more = has_more;
        self.page = Some(
            WirePage::from_observe_pagination(
                "body_lines",
                offset,
                None,
                returned,
                total,
                has_more,
                has_more.then(|| next_cursor(end)).flatten(),
            )
            .with_order_by("line_number"),
        );
        Ok(())
    }

    pub fn apply_call_page(
        &mut self,
        list: CallListParam,
        offset: usize,
        limit: usize,
        max_bytes: usize,
        next_cursor: impl FnOnce(usize) -> Option<String>,
    ) -> Result<(), &'static str> {
        let callgraph = self.callgraph.as_mut().ok_or("callgraph_missing")?;
        let call_order = rmc_graph_query::model::CALL_SITES_ORDER_BY;
        let anchors = match list {
            CallListParam::Callers => {
                call_row_anchors(callgraph.callers.iter().map(|row| &row.site))
            }
            CallListParam::Callees => {
                call_row_anchors(callgraph.callees.iter().map(|row| &row.site))
            }
        };
        let range = match list {
            CallListParam::Callers => {
                callgraph.callees.clear();
                let callees_total = callgraph.callees_page.total.unwrap_or(0);
                callgraph.callees_page = cut_page(0, callees_total).with_order_by(call_order);
                let total = callgraph.callers.len();
                let range = page_serialized_vec(
                    &mut callgraph.callers,
                    offset,
                    limit,
                    max_bytes,
                    "callers",
                    &mut self.page,
                    next_cursor,
                )?;
                if let Some(page) = self.page.as_mut() {
                    page.order_by = Some(call_order.to_owned());
                }
                let top_page = self.page.as_ref();
                callgraph.callers_page = WirePage {
                    offset: top_page.and_then(|p| p.offset),
                    returned: Some(callgraph.callers.len()),
                    total: Some(total),
                    has_more: top_page.is_some_and(|p| p.has_more),
                    order_by: Some(call_order.to_owned()),
                    ..WirePage::default()
                };
                range
            }
            CallListParam::Callees => {
                callgraph.callers.clear();
                let callers_total = callgraph.callers_page.total.unwrap_or(0);
                callgraph.callers_page = cut_page(0, callers_total).with_order_by(call_order);
                let total = callgraph.callees.len();
                let range = page_serialized_vec(
                    &mut callgraph.callees,
                    offset,
                    limit,
                    max_bytes,
                    "callees",
                    &mut self.page,
                    next_cursor,
                )?;
                if let Some(page) = self.page.as_mut() {
                    page.order_by = Some(call_order.to_owned());
                }
                let top_page = self.page.as_ref();
                callgraph.callees_page = WirePage {
                    offset: top_page.and_then(|p| p.offset),
                    returned: Some(callgraph.callees.len()),
                    total: Some(total),
                    has_more: top_page.is_some_and(|p| p.has_more),
                    order_by: Some(call_order.to_owned()),
                    ..WirePage::default()
                };
                range
            }
        };
        // The typed sites follow the rows of the page: the other direction goes, and this one keeps
        // the sites and legacy records of the page rows.
        if let Some(typed) = callgraph.typed_calls.as_mut() {
            let include_coverage = typed.full_input_scopes;
            let kept = match list {
                CallListParam::Callers => {
                    typed.outgoing = None;
                    typed.incoming.as_mut()
                }
                CallListParam::Callees => {
                    typed.incoming = None;
                    typed.outgoing.as_mut()
                }
            };
            if let Some(direction) = kept {
                page_typed_direction(direction, &anchors, range, include_coverage);
            }
        }
        Ok(())
    }

    pub fn apply_trail_page(
        &mut self,
        trail_order: Option<&'static str>,
        offset: usize,
        limit: usize,
        max_bytes: usize,
        next_cursor: impl FnOnce(usize) -> Option<String>,
    ) -> Result<(), &'static str> {
        page_serialized_vec(
            &mut self.trail,
            offset,
            limit,
            max_bytes,
            "trail",
            &mut self.page,
            next_cursor,
        )?;
        if let (Some(page), Some(order)) = (self.page.as_mut(), trail_order) {
            page.order_by = Some(order.to_owned());
        }
        // Top-level `page` carries the paged trail window, so `trail_page` is omitted.
        self.trail_page = None;
        Ok(())
    }
}

pub(crate) fn page_serialized_vec<T: Serialize>(
    values: &mut Vec<T>,
    offset: usize,
    limit: usize,
    max_bytes: usize,
    list: &'static str,
    page: &mut Option<WirePage>,
    next_cursor: impl FnOnce(usize) -> Option<String>,
) -> Result<std::ops::Range<usize>, &'static str> {
    let total = values.len();
    if offset > total {
        return Err("item_offset_out_of_range");
    }
    let mut returned = 0usize;
    let mut bytes = 2usize;
    while offset + returned < total && returned < limit {
        let item_bytes = serde_json::to_vec(&values[offset + returned])
            .map_err(|_| "item_serialization_failed")?
            .len();
        let separator = usize::from(returned > 0);
        if bytes + separator + item_bytes > max_bytes {
            if returned == 0 {
                return Err("item_exceeds_byte_cap");
            }
            break;
        }
        bytes += separator + item_bytes;
        returned += 1;
    }
    let end = offset + returned;
    values.drain(end..);
    values.drain(..offset);
    let has_more = end < total;
    *page = Some(WirePage::from_observe_pagination(
        list,
        offset,
        None,
        returned,
        total,
        has_more,
        has_more.then(|| next_cursor(end)).flatten(),
    ));
    Ok(offset..end)
}

pub(crate) fn render_location(location: &Location, policy: &RenderPolicy) -> RenderedLocation {
    match location {
        Location::Workspace => RenderedLocation {
            scale: RenderedLocationKind::Workspace,
            id: None,
            item: None,
            file: None,
            span: None,
        },
        Location::Crate(id) => RenderedLocation {
            scale: RenderedLocationKind::Crate,
            id: render_node_id(id, policy),
            item: None,
            file: None,
            span: None,
        },
        Location::Module(id) => RenderedLocation {
            scale: RenderedLocationKind::Module,
            id: render_node_id(id, policy),
            item: None,
            file: None,
            span: None,
        },
        Location::Cluster(id) => RenderedLocation {
            scale: RenderedLocationKind::Cluster,
            id: render_cluster_id(id, policy),
            item: None,
            file: None,
            span: None,
        },
        Location::Item(id) => RenderedLocation {
            scale: RenderedLocationKind::Item,
            id: render_node_id(id, policy),
            item: None,
            file: None,
            span: None,
        },
        Location::ExternalSymbol(id) => RenderedLocation {
            scale: RenderedLocationKind::ExternalSymbol,
            id: render_node_id(id, policy),
            item: None,
            file: None,
            span: None,
        },
        Location::Body { item, file, span } => RenderedLocation {
            scale: RenderedLocationKind::Body,
            id: None,
            item: render_node_id(item, policy),
            file: Some(file.clone()),
            span: Some((*span).into()),
        },
        Location::File { file, span } => RenderedLocation {
            scale: RenderedLocationKind::File,
            id: None,
            item: None,
            file: Some(file.clone()),
            span: span.map(RenderedWireSpan::from),
        },
        _ => RenderedLocation {
            scale: RenderedLocationKind::Unknown,
            id: None,
            item: None,
            file: None,
            span: None,
        },
    }
}

fn render_map_pane(
    map_pane: &MapPane,
    view_options: &ViewOptions,
    render_options: &RenderOptions,
) -> RenderedMapPane {
    let scope_key = map_pane_scope_key(map_pane, view_options);
    let reused = view_options
        .known_map_pane_key()
        .is_some_and(|known| known == scope_key);
    let omitted = !render_options.include_map_pane;
    let policy = &render_options.policy;

    RenderedMapPane {
        // On-point slice 1 (defect `10 I-5`): every included pane carries its reuse key, also
        // without a preset (PR-6.5 sent it only at `inspect` and above).
        key: (!omitted).then_some(scope_key),
        // An omitted pane carries no content. Included panes with hidden
        // ids omit the ancestor-id breadcrumb; otherwise every element
        // passes the shared id chokepoint (Short prefixes or Full hex).
        current_path: if omitted || policy.effective_id_style() == IdStyle::Hidden {
            None
        } else {
            Some(
                map_pane
                    .current_path()
                    .iter()
                    .filter_map(|id| render_node_id(id, policy))
                    .collect(),
            )
        },
        scope: if reused || omitted {
            None
        } else {
            Some(render_map_scope(map_pane, view_options, policy))
        },
        reused,
        omitted,
    }
}

fn render_map_scope(
    map_pane: &MapPane,
    _view_options: &ViewOptions,
    policy: &RenderPolicy,
) -> RenderedMapScope {
    RenderedMapScope {
        target_kinds: map_pane.target_kinds().to_vec(),
        crates_hidden_by_target_kind: map_pane.crates_hidden_by_target_kind(),
        crates_over_cap: map_pane.crates_over_cap(),
        crates: map_pane
            .crates()
            .iter()
            .map(|pin| render_crate_pin(pin, policy))
            .collect(),
        modules: map_pane
            .modules()
            .iter()
            .map(|pin| render_module_pin(pin, policy))
            .collect(),
        clusters: map_pane
            .clusters()
            .iter()
            .map(|pin| render_cluster_pin(pin, policy))
            .collect(),
    }
}

fn render_node_pin(node_pin: &NodePin, policy: &RenderPolicy) -> RenderedNodePin {
    let item_kind = node_pin.item_kind();
    let node_kind =
        (!(node_pin.kind() == NodeKind::Item && item_kind.is_some())).then_some(node_pin.kind());
    RenderedNodePin {
        id: render_node_id(&node_pin.id(), policy),
        qualified_name: node_pin.qualified_name().to_string(),
        display_name: own_display_name(node_pin.qualified_name(), node_pin.display_name()),
        node_kind,
        item_kind,
        file: node_pin.file().map(ToString::to_string),
        span: node_pin.span().map(RenderedWireSpan::from),
        visibility: node_pin.visibility(),
        signature: node_pin.signature().map(ToString::to_string),
        semantic_facts: None,
        attributes: node_pin.attributes().to_vec(),
        declared_at: node_pin
            .declared_at()
            .map(|(file, span)| super::RenderedDeclaration {
                file: file.to_owned(),
                span: span.into(),
            }),
    }
}

/// A display name that says more than the last `::` segment of the qualified name, or `None`.
fn own_display_name(qualified_name: &str, display_name: &str) -> Option<String> {
    (qualified_name.rsplit("::").next() != Some(display_name)).then(|| display_name.to_owned())
}

fn render_crate_pin(crate_pin: &CratePin, policy: &RenderPolicy) -> RenderedCratePin {
    RenderedCratePin {
        id: render_node_id(&crate_pin.id(), policy),
        qualified_name: crate_pin.name().to_string(),
        efferent: crate_pin.efferent(),
        afferent: crate_pin.afferent(),
    }
}

fn render_module_pin(module_pin: &ModulePin, policy: &RenderPolicy) -> RenderedModulePin {
    RenderedModulePin {
        id: render_node_id(&module_pin.id(), policy),
        qualified_name: module_pin.qualified_name().to_string(),
        display_name: own_display_name(module_pin.qualified_name(), module_pin.display_name()),
        depth: module_pin.depth(),
        child_count: module_pin.child_count(),
    }
}

fn render_cluster_pin(cluster_pin: &ClusterPin, policy: &RenderPolicy) -> RenderedClusterPin {
    RenderedClusterPin {
        id: render_cluster_id(&cluster_pin.id(), policy),
        qualified_name: cluster_pin.label().to_string(),
    }
}

/// Cluster-id counterpart of the [`render_node_id`] chokepoint. A
/// [`ClusterId`] is a 16-byte digest (32 hex chars), not a [`NodeId`], but
/// it is just as much an internal raw id: apply the same policy (Hidden →
/// omitted, Short → [`SHORT_ID_HEX_LEN`]-char prefix, Full/debug → full
/// hex).
pub(crate) fn render_cluster_id(id: &ClusterId, policy: &RenderPolicy) -> Option<String> {
    match policy.effective_id_style() {
        IdStyle::Hidden => None,
        IdStyle::Short => {
            let mut hex = cluster_id_to_hex(id);
            hex.truncate(SHORT_ID_HEX_LEN);
            Some(hex)
        }
        IdStyle::Full => Some(cluster_id_to_hex(id)),
    }
}

fn render_neighbor_slot(slot: &NeighborSlot, policy: &RenderPolicy) -> RenderedNeighborSlot {
    let item_kind = slot.item_kind();
    let loc = render_location(slot.loc(), policy);
    // `{scale: item}` with nothing else repeats what `item_kind` already says.
    let loc_repeats_item_kind = matches!(loc.scale, RenderedLocationKind::Item)
        && item_kind.is_some()
        && loc.id.is_none()
        && loc.item.is_none()
        && loc.file.is_none()
        && loc.span.is_none();
    let site = slot
        .site()
        .map(RenderedWireSite::from)
        .or_else(|| slot.call_site().map(RenderedWireSite::from))
        .or_else(|| slot.reference_site().map(RenderedWireSite::from));
    let mut binding = slot.binding().map(RenderedWireBinding::from);
    // Track 6 (`13 I-7`): on an importer slot, `qualified_name` already names the importing
    // module, so drop the redundant `binding.from_module` echo.
    if slot.kind() == rmc_graph_view::NeighborKind::Importer
        && let Some(rendered_binding) = binding.as_mut()
        && rendered_binding.from_module.as_deref() == Some(slot.label())
    {
        rendered_binding.from_module = None;
    }
    RenderedNeighborSlot {
        qualified_name: slot.label().to_string(),
        loc: (!loc_repeats_item_kind).then_some(loc),
        relation: slot.kind(),
        item_kind,
        site,
        usage_summary: slot.usage_summary().map(RenderedWireUsageSummary::from),
        binding,
        dependency: slot
            .dependency()
            .map(|detail| render_module_dependency(detail, policy)),
    }
}

fn zoom_pick_order_by(rule: &str) -> &'static str {
    match rule {
        rmc_graph_view::ZOOM_RULE_MODULE => "salience_desc_then_name",
        rmc_graph_view::ZOOM_RULE_FILE | rmc_graph_view::ZOOM_RULE_ITEM => "source_order",
        _ => "name",
    }
}

/// Whether a neighbor slot is eligible for rendering and step counts under
/// `include_siblings` (`Sibling` rows are excluded unless requested).
#[must_use]
pub(crate) fn is_eligible_neighbor(slot: &NeighborSlot, include_siblings: bool) -> bool {
    include_siblings || slot.kind() != rmc_graph_view::NeighborKind::Sibling
}

/// The neighbours of a view, cut by kind (on-point slice 6b, proposal 12, richer answers:
/// neighbours by kind; defect `09 I-3`): each kind (the parent, the child modules, the child
/// items, the enum variants, the fields, the implementors, the re-exports, the siblings, ...)
/// keeps up to `limit` rows, in the order of the view. So the siblings of an item no longer cut
/// its members, and a crate root's items no longer cut its submodules; every row that one cap
/// over the whole list kept is still kept.
fn render_neighbors_by_kind(
    slots: &[NeighborSlot],
    limit: Option<usize>,
    include_siblings: bool,
    policy: &RenderPolicy,
) -> (Vec<RenderedNeighborSlot>, WirePage) {
    let eligible: Vec<&NeighborSlot> = slots
        .iter()
        .filter(|slot| is_eligible_neighbor(slot, include_siblings))
        .collect();
    let total = eligible.len();
    let Some(limit) = limit else {
        let rendered = eligible
            .into_iter()
            .map(|slot| render_neighbor_slot(slot, policy))
            .collect::<Vec<_>>();
        let returned = rendered.len();
        return (rendered, cut_page(returned, total));
    };
    let mut kept = std::collections::HashMap::<(String, bool), usize>::new();
    let rendered = eligible
        .into_iter()
        .filter(|slot| {
            // Children are two kinds: the submodules, and the items.
            let key = (
                format!("{:?}", slot.kind()),
                matches!(slot.kind(), rmc_graph_view::NeighborKind::Child)
                    && matches!(slot.loc(), Location::Module(_)),
            );
            let count = kept.entry(key).or_default();
            *count += 1;
            *count <= limit
        })
        .map(|slot| render_neighbor_slot(slot, policy))
        .collect::<Vec<_>>();
    let returned = rendered.len();
    (rendered, cut_page(returned, total))
}

fn render_neighbor_slots(
    slots: &[NeighborSlot],
    limit: Option<usize>,
    policy: &RenderPolicy,
) -> (Vec<RenderedNeighborSlot>, WirePage) {
    let returned = limit.map_or(slots.len(), |limit| limit.min(slots.len()));
    let rendered = slots
        .iter()
        .take(returned)
        .map(|slot| render_neighbor_slot(slot, policy))
        .collect::<Vec<_>>();
    (rendered, cut_page(returned, slots.len()))
}

fn render_body(body: &BodySlice, line_limit: Option<u32>) -> RenderedBodySlice {
    let total = body.text().lines().count();
    let mut rendered = RenderedBodySlice {
        file: body.file().to_string(),
        span: body.bytes().into(),
        line_start: body.line_start(),
        line_end: body.line_end(),
        whole: None,
        lines_page: WirePage::from_cut_list(Some(total), Some(total), false)
            .with_order_by("line_number"),
        text: body.text().to_string(),
    };
    if let Some(limit) = line_limit
        && (limit as usize) < total
    {
        rendered.keep_lines(0, limit as usize);
    }
    rendered
}

impl RenderedBodySlice {
    /// Keep `returned` lines from the zero-based body line `offset`. `text` becomes those lines,
    /// and `span` (`byte_start`/`byte_end`), `line_start`, and `line_end` give their position in
    /// the file; when that is only a part of the body, the whole body moves to `whole`.
    /// `self.text` must still be the whole body.
    pub(crate) fn keep_lines(&mut self, offset: usize, returned: usize) {
        let body_span = self.span;
        let (body_line_start, body_line_end) = (self.line_start, self.line_end);
        let total = self.text.lines().count();
        let offset = offset.min(total);
        let end = offset.saturating_add(returned).min(total);
        let chunks = self.text.split_inclusive('\n').collect::<Vec<_>>();
        // The byte position is exact only when the text is the source text: a lossy UTF-8 read
        // changes the lengths, and then `span` stays the whole body.
        let exact = chunks.len() == total
            && self.text.len() == body_span.byte_end.saturating_sub(body_span.byte_start) as usize;
        if exact {
            let start = chunks[..offset]
                .iter()
                .map(|chunk| chunk.len())
                .sum::<usize>();
            let mut stop = start
                + chunks[offset..end]
                    .iter()
                    .map(|chunk| chunk.len())
                    .sum::<usize>();
            if let Some(last) = chunks[offset..end].last() {
                stop -= line_terminator_len(last);
            }
            self.span = RenderedWireSpan {
                byte_start: body_span.byte_start.saturating_add(start as u32),
                byte_end: body_span.byte_start.saturating_add(stop as u32),
            };
        }
        let returned_count = end.saturating_sub(offset);
        let kept = u32::try_from(returned_count).unwrap_or(u32::MAX);
        self.line_start = body_line_start.saturating_add(u32::try_from(offset).unwrap_or(u32::MAX));
        self.line_end = self.line_start.saturating_add(kept).saturating_sub(1);
        self.text = self
            .text
            .lines()
            .skip(offset)
            .take(returned_count)
            .collect::<Vec<_>>()
            .join("\n");
        let is_partial = offset != 0 || end < total;
        let has_more = end < total;
        self.lines_page = WirePage {
            offset: (offset != 0).then_some(offset),
            returned: Some(returned_count),
            total: Some(total),
            has_more,
            order_by: Some("line_number".to_owned()),
            ..WirePage::default()
        };
        if is_partial {
            self.whole = Some(RenderedWholeBody {
                line_start: body_line_start,
                line_end: body_line_end,
                span: Some(body_span),
            });
        }
    }
}

/// The byte length of the line terminator at the end of `chunk`: 2 for `\r\n`, 1 for `\n`, and 0
/// for the last line of a text that does not end with a newline.
fn line_terminator_len(chunk: &str) -> usize {
    if chunk.ends_with("\r\n") {
        2
    } else {
        usize::from(chunk.ends_with('\n'))
    }
}

/// The typed calls of both directions, with their input scopes moved to one table. The legacy
/// reference records stay only with `include_coverage` (the evidence rule of the focal facts); by
/// default each direction keeps only their count.
fn typed_calls(
    outgoing: serde_json::Value,
    incoming: serde_json::Value,
    include_coverage: bool,
) -> RenderedTypedCalls {
    let mut typed = RenderedTypedCalls {
        full_input_scopes: include_coverage,
        ..RenderedTypedCalls::default()
    };
    let mut take = |mut direction: serde_json::Value| {
        if let Some(object) = direction.as_object_mut() {
            if let Some(serde_json::Value::Object(scopes)) = object.remove("input_scopes") {
                typed.input_scopes.extend(scopes);
            }
            if !include_coverage {
                object.remove("legacy_records");
                object.remove("legacy_records_page");
                object.remove("legacy_records_truncated");
            }
            if let Some(serde_json::Value::Array(sites)) = object.get_mut("sites") {
                for site in sites {
                    shape_typed_site(site, include_coverage);
                }
            }
        }
        direction
    };
    let outgoing = take(outgoing);
    let incoming = take(incoming);
    typed.outgoing = Some(outgoing);
    typed.incoming = Some(incoming);
    typed
}

/// The lists of a typed site that are left out when they are empty: an empty list tells nothing
/// that the site's `completeness` and `dispatch` do not already tell.
const TYPED_SITE_OPTIONAL_LISTS: [&str; 4] =
    ["adjustments", "candidates", "roles", "substitutions"];

/// The default shape of one typed site. It leaves out the empty lists, gives the type table as a
/// short 16-hex reference, and leaves out the content hash of the origin file (one hash for each
/// site of a file). `include_coverage` keeps the full type table and the file hash.
pub(crate) fn shape_typed_site(site: &mut serde_json::Value, include_coverage: bool) {
    let Some(object) = site.as_object_mut() else {
        return;
    };
    for key in TYPED_SITE_OPTIONAL_LISTS {
        if object
            .get(key)
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            object.remove(key);
        }
    }
    if include_coverage {
        return;
    }
    if let Some(serde_json::Value::String(table)) = object.get_mut("type_table") {
        let short: String = table.chars().filter(|c| *c != '-').take(16).collect();
        *table = short;
    }
    if let Some(origin) = object
        .get_mut("origin")
        .and_then(serde_json::Value::as_object_mut)
    {
        origin.remove("source_revision");
    }
}

/// The file and span of each call row, to find the row of a typed site or a legacy record.
fn call_row_anchors<'a>(
    rows: impl IntoIterator<Item = &'a rmc_graph_query::model::EnrichedCallSite>,
) -> Vec<(String, u32, u32)> {
    rows.into_iter()
        .map(|row| (row.file.clone(), row.start, row.end))
        .collect()
}

/// Extract `(byte_start, byte_end)` from a v2 object (falling back to legacy `snapshot_span`
/// for raw test fixtures).
fn record_byte_span(object: &serde_json::Value) -> Option<(u64, u64)> {
    if let (Some(start), Some(end)) = (object["byte_start"].as_u64(), object["byte_end"].as_u64()) {
        return Some((start, end));
    }
    let span = &object["snapshot_span"];
    Some((span[0].as_u64()?, span[1].as_u64()?))
}

/// The row of a record: the first row in the same file whose span holds the record's span, or the
/// reverse. `None` when no row lists the record (for example an unresolved typed site).
fn record_row(
    anchors: &[(String, u32, u32)],
    file: &str,
    object: &serde_json::Value,
) -> Option<usize> {
    let (start, end) = record_byte_span(object)?;
    anchors.iter().position(|(row_file, row_start, row_end)| {
        let (row_start, row_end) = (u64::from(*row_start), u64::from(*row_end));
        row_file == file
            && ((row_start <= start && end <= row_end) || (start <= row_start && row_end <= end))
    })
}

/// Keep the typed sites and legacy records of the rows `range` of the full list `anchors`. A record
/// that no row lists goes on the first page, so each record shows on exactly one page. A typed site
/// that no row lists (an unresolved call) does not fill the first page: the page counts it in
/// `unresolved_site_count`, and gives it in `unresolved_sites` only with `include_coverage`.
fn page_typed_direction(
    direction: &mut serde_json::Value,
    anchors: &[(String, u32, u32)],
    range: std::ops::Range<usize>,
    include_coverage: bool,
) {
    let row_of = |object: &serde_json::Value| {
        record_row(anchors, object["file"].as_str().unwrap_or_default(), object)
    };
    let on_page = |object: &serde_json::Value| match row_of(object) {
        Some(row) => range.contains(&row),
        None => range.start == 0,
    };
    let Some(object) = direction.as_object_mut() else {
        return;
    };
    let count = |object: &serde_json::Map<String, serde_json::Value>, key: &str| {
        object
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize
    };
    if let Some(serde_json::Value::Array(sites)) = object.get_mut("sites") {
        let mut unresolved = Vec::new();
        sites.retain(|site| {
            let origin = &site["origin"];
            if row_of(origin).is_none() {
                if range.start == 0 {
                    unresolved.push(site.clone());
                }
                return false;
            }
            on_page(origin)
        });
        let returned = sites.len();
        // The unresolved sites count as given on the first page, also when only their count is.
        let given = returned + unresolved.len();
        if !unresolved.is_empty() {
            object.insert(
                "unresolved_site_count".into(),
                serde_json::json!(unresolved.len()),
            );
            if include_coverage {
                object.insert(
                    "unresolved_sites".into(),
                    serde_json::Value::Array(unresolved),
                );
            }
        }
        let truncated = object
            .get("truncated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let available = count(object, "available_site_count");
        object.insert("returned".into(), serde_json::json!(returned));
        object.insert(
            "truncated".into(),
            serde_json::json!(truncated || given < available),
        );
    }
    if let Some(serde_json::Value::Array(records)) = object.get_mut("legacy_records") {
        records.retain(|record| on_page(record));
        let returned = records.len();
        let total = count(object, "legacy_record_count");
        object.remove("legacy_records_truncated");
        object.insert(
            "legacy_records_page".into(),
            serde_json::json!({
                "has_more": returned < total,
                "returned": returned,
                "total": total,
            }),
        );
    }
}

fn render_call_slice(
    call_slice: &CallSlice,
    render_options: &RenderOptions,
    focus: Option<&str>,
) -> RenderedCallSlice {
    let (callers, callers_page) =
        truncate_cloned(call_slice.callers(), render_options.callsite_limit);
    let callers_page = callers_page.with_order_by(rmc_graph_query::model::CALL_SITES_ORDER_BY);
    let callers = callers
        .into_iter()
        .map(|site| {
            let kinds = call_slice.caller_target_kinds(&site).to_vec();
            RenderedCallRow::new(site, kinds, CallRowEnd::Caller, focus)
        })
        .collect();
    let (callees, callees_page) =
        truncate_cloned(call_slice.callees(), render_options.callsite_limit);
    let callees_page = callees_page.with_order_by(rmc_graph_query::model::CALL_SITES_ORDER_BY);
    let callees = callees
        .into_iter()
        .map(|site| RenderedCallRow::new(site, Vec::new(), CallRowEnd::Callee, focus))
        .collect();
    RenderedCallSlice {
        callers,
        callers_page,
        callees,
        callees_page,
        callers_tree: render_options
            .include_call_trees
            .then(|| call_slice.callers_tree().map(RenderedCallerTree::from))
            .flatten(),
        callees_tree: render_options
            .include_call_trees
            .then(|| call_slice.callees_tree().map(RenderedCalleeTree::from))
            .flatten(),
        depth: call_slice.depth(),
        semantic_coverage: None,
        typed_calls: None,
    }
}

/// How one gap of the Calls claim of a focus touches its calls (output-9 step 4). The claim holds
/// the unproved calls inside the focus, and the unproved calls elsewhere that can call it (for
/// example a call in generated code). A gap inside the span of the focus is `in_focus`: a callee
/// can be missing. Any other gap is `possible_caller`: a caller can be missing.
pub(crate) fn call_gap_relation(
    file: Option<&str>,
    span: Option<(u32, u32)>,
    focus_file: Option<&str>,
    focus_span: Option<(u32, u32)>,
) -> &'static str {
    let inside = match (file, span, focus_file, focus_span) {
        (Some(file), Some((start, end)), Some(focus_file), Some((focus_start, focus_end))) => {
            file == focus_file && focus_start <= start && end <= focus_end
        }
        _ => false,
    };
    if inside {
        "in_focus"
    } else {
        "possible_caller"
    }
}

pub(crate) fn render_call_coverage(
    snapshot: &rmc_graph_store::OpenedSnapshot,
    target: rmc_graph_model::NodeId,
    policy: &RenderPolicy,
    include_gaps: bool,
) -> anyhow::Result<RenderedCallCoverage> {
    // Read only the focal scope from this already-held snapshot. Do not
    // scan all source/workspace gaps or infer semantic completeness from
    // the returned call count. Reason payload reads and output are capped.
    let txn = snapshot.read_txn()?;
    let key = CoverageKey::new(
        ResolutionScope::SemanticNode(target),
        SemanticCapability::Calls,
    );
    let coverage = txn.coverage_state(&key)?;
    let (state, complete_calls_proof, gap_ids) = match coverage {
        Some(CoverageState::Complete) => ("complete", true, Default::default()),
        Some(CoverageState::NotApplicable) => ("not_applicable", true, Default::default()),
        Some(CoverageState::Incomplete { gaps }) => ("incomplete", false, gaps),
        None => ("unavailable", false, Default::default()),
    };
    let gap_count = gap_ids.len();
    let mut possible_caller_count = 0usize;
    let mut possible_caller_file_set = std::collections::BTreeSet::new();
    let mut gaps = Vec::new();
    if !gap_ids.is_empty() {
        const CALL_GAP_ORDER_READS: usize = 1024;
        let focus = txn.node(target)?;
        let focus_file = focus.as_ref().and_then(|node| node.file.clone());
        let focus_span = focus.as_ref().and_then(|node| node.span);
        // The innermost item of the snapshot's span index that holds `span` in `file`,
        // preferring a callable on equal spans so non-callable owners never shadow functions.
        let span_index = include_gaps.then(|| snapshot.span_index());
        let enclosing =
            |file: &str,
             span: (u32, u32)|
             -> anyhow::Result<Option<(String, Option<rmc_graph_model::ItemKind>)>> {
                let mut best: Option<(
                    u32,
                    bool,
                    rmc_graph_model::NodeId,
                    String,
                    Option<rmc_graph_model::ItemKind>,
                )> = None;
                for &(start, end, id) in span_index
                    .and_then(|idx| idx.get(file))
                    .into_iter()
                    .flatten()
                {
                    if start > span.0 || span.1 > end {
                        continue;
                    }
                    let Some(node) = txn.node(id)? else {
                        continue;
                    };
                    if node.kind != rmc_graph_model::NodeKind::Item {
                        continue;
                    }
                    let is_callable = node
                        .item_kind
                        .is_some_and(rmc_graph_model::ItemKind::is_callable);
                    let key = (end.saturating_sub(start), !is_callable, id);
                    if best
                        .as_ref()
                        .is_none_or(|(w, nc, bid, ..)| key < (*w, *nc, *bid))
                    {
                        best = Some((key.0, key.1, key.2, node.qualified_name, node.item_kind));
                    }
                }
                Ok(best.map(|(_, _, _, qname, kind)| (qname, kind)))
            };
        // Read up to CALL_GAP_ORDER_READS gaps so possible_caller counts/files are reported
        // even at default coverage, and show the first MAX_CALL_GAP_REASONS with
        // possible_caller sorted ahead of in_focus.
        for id in gap_ids.into_iter().take(CALL_GAP_ORDER_READS) {
            let gap = txn
                .resolution_gap(id)?
                .ok_or_else(|| anyhow::anyhow!("missing call coverage gap"))?;
            anyhow::ensure!(
                gap.scope == key.scope && gap.capability == key.capability,
                "call coverage gap scope mismatch"
            );
            let file = gap
                .file
                .map(|file| txn.source_file(file))
                .transpose()?
                .flatten()
                .map(|file| file.path);
            let relation =
                call_gap_relation(file.as_deref(), gap.span, focus_file.as_deref(), focus_span);
            if relation == "possible_caller" {
                possible_caller_count += 1;
                if let Some(path) = file.as_ref() {
                    possible_caller_file_set.insert(path.clone());
                }
            }
            if !include_gaps {
                continue;
            }
            let explanation = match gap.reason {
                ResolutionGapKind::UnsupportedInference => "The call target could not be proved.",
                ResolutionGapKind::DynamicDispatch => {
                    "The call target depends on runtime dispatch."
                }
                ResolutionGapKind::AmbiguousPath => "More than one call target may match.",
                ResolutionGapKind::UnresolvedPath => "The call path could not be resolved.",
                ResolutionGapKind::ParseError => "Source could not be fully parsed.",
                ResolutionGapKind::MissingSource => "Source needed for the call proof is missing.",
                ResolutionGapKind::UnknownCfg => "The active source configuration is unknown.",
                ResolutionGapKind::IncludeMacro => "Included source is not fully known.",
                ResolutionGapKind::GeneratedMacro => "Generated source is not fully known.",
                ResolutionGapKind::ConflictingEdition => "Source editions conflict.",
                ResolutionGapKind::LegacyUsagePanic => "Reference extraction did not finish.",
                ResolutionGapKind::MissingTypedInput => {
                    "Type information needed for the call proof is missing."
                }
                ResolutionGapKind::UnsupportedBound => "A required type bound could not be proved.",
                ResolutionGapKind::TypeCycle => "Type lookup reached a cycle.",
                ResolutionGapKind::TypeBudget => "Type analysis reached its limit.",
                ResolutionGapKind::IncompleteLookup => "Not all possible call targets are known.",
                ResolutionGapKind::MissingSiteAccounting => "Not all call sites were checked.",
                ResolutionGapKind::StdRoleUnavailable { .. } => {
                    "A required std source role is not checked."
                }
            };
            // A `possible_caller` gap names its enclosing callable under `enclosing_function`,
            // or its enclosing non-callable item (such as a derived struct) under
            // `enclosing_item`.
            let (enclosing_function, enclosing_item) = match (relation, file.as_deref(), gap.span) {
                ("possible_caller", Some(file), Some(span)) => match enclosing(file, span)? {
                    Some((qname, Some(kind))) if kind.is_callable() => {
                        (Some(RoleNode::named(qname)), None)
                    }
                    Some((qname, Some(kind))) => (
                        None,
                        Some(
                            RoleNode::named(qname).with_item_kind(snake_name(&format!("{kind:?}"))),
                        ),
                    ),
                    Some((qname, None)) => (None, Some(RoleNode::named(qname))),
                    None => (None, None),
                },
                _ => (None, None),
            };
            gaps.push(RenderedCallGap {
                reason: gap.reason,
                explanation: policy.shows_internals().then_some(explanation),
                file,
                span: gap.span.map(RenderedWireSpan::from),
                candidate_count: gap.candidates.len(),
                relation,
                enclosing_function,
                enclosing_item,
            });
        }
    }
    const MAX_POSSIBLE_CALLER_FILES: usize = 5;
    let possible_caller_gap_count = (possible_caller_count > 0).then_some(possible_caller_count);
    let possible_caller_files = (!possible_caller_file_set.is_empty()).then(|| {
        possible_caller_file_set
            .into_iter()
            .take(MAX_POSSIBLE_CALLER_FILES)
            .collect()
    });
    let (gaps, gaps_page) = if include_gaps {
        gaps.sort_by_cached_key(|gap| {
            (
                gap.relation != "possible_caller",
                gap.file.clone(),
                gap.span.map(RenderedWireSpan::as_tuple),
                format!("{:?}", gap.reason),
            )
        });
        gaps.truncate(MAX_CALL_GAP_REASONS);
        let mut cut = cut_page(gaps.len(), gap_count).with_order_by("relation_then_file_then_span");
        if cut.has_more {
            cut.hint = Some(format!(
                "fixed cap: the first {MAX_CALL_GAP_REASONS} gaps by relation (possible_caller first), file, and span; total counts all"
            ));
        }
        (Some(gaps), optional_cut_page(cut))
    } else {
        (None, None)
    };
    let proof = if policy.shows_internals() {
        let scope_accounting = crate::native_fact_reads::read_census(snapshot, &key, policy)?;
        let accounting_available = scope_accounting["version"].is_number();
        let census_proof_complete = complete_calls_proof
            && accounting_available
            && scope_accounting["syntax_complete"] == true
            && scope_accounting["sites_match"] == true
            && scope_accounting["lookup_complete"] == true;
        Some(super::RenderedCallProof {
            scope: "focal_node",
            scope_accounting,
            accounting_available,
            complete_calls_proof,
            proof_source: "stored_coverage_state",
            census_proof_complete,
            proof_required_edits: if complete_calls_proof {
                "not_blocked_by_calls_coverage"
            } else {
                "refused_without_complete_calls_coverage"
            },
            refusal_code: (!complete_calls_proof)
                .then_some(super::CoverageRefusalCode::IncompleteCoverage),
        })
    } else {
        None
    };
    Ok(RenderedCallCoverage {
        capability: SemanticCapability::Calls,
        state,
        gap_count,
        possible_caller_gap_count,
        possible_caller_files,
        gaps,
        gaps_page,
        proof,
    })
}

#[cfg(test)]
#[path = "../tests/observe_render_context_tests.rs"]
mod tests;
