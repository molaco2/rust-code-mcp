//! Observe render options, wire shapes, and shared cap helpers.

use serde::Serialize;

use rmc_graph_model::{ItemKind, NodeKind, ResolutionGapKind, SemanticCapability};
use rmc_graph_query::model::{CallGraphNode, EnrichedBinding, EnrichedCallSite};
use rmc_graph_view::{ClusterId, NeighborKind, Span, Visibility, ZoomSalience};
use rmc_tools_common::wire_shape::{
    RoleNode, StatusFacts, WirePage, serialize_opt_snake_enum, snake_name, source_visibility,
};

use crate::params::{ReadViewDetailParam, ReadViewOptionsParams};
use crate::response_shape::RenderPolicy;

pub(crate) const MAX_RENDERED_LIST_LIMIT: usize = 512;
pub(crate) const MAX_BODY_LINE_LIMIT: u32 = 2_000;

// PR-6 Overview caps, sized from the measured corpus
// (.plans/discover-observe-measure): a full goto carried 125 neighbors =
// 23,665 bytes (~189 B/slot) → 10 keeps ~1.9 KB of proximate context; a
// module zoom carried 223 exports = 56,386 bytes (~253 B/binding, 94.5%
// of the response) → 25 keeps ~6.3 KB of alphabetically-sorted surface;
// the measured show_callers had 2 callers / 53 callees → 12 returns every
// measured caller and a useful callee head.
pub(crate) const OVERVIEW_NEIGHBOR_LIMIT: usize = 10;
pub(crate) const OVERVIEW_TRAIL_LIMIT: usize = 10;
pub(crate) const OVERVIEW_CALLSITE_LIMIT: usize = 12;
pub(crate) const OVERVIEW_EXPORTS_LIMIT: usize = 25;
// `detail: inspect` keeps its historical mid caps and doubles
// the Overview exports cap.
pub(crate) const INSPECT_NEIGHBOR_LIMIT: usize = 12;
pub(crate) const INSPECT_TRAIL_LIMIT: usize = 12;
pub(crate) const INSPECT_CALLSITE_LIMIT: usize = 24;
pub(crate) const INSPECT_EXPORTS_LIMIT: usize = 50;
pub(crate) const MINIMAL_BODY_LINE_LIMIT: u32 = 32;
const MAX_CALL_GAP_REASONS: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct RenderOptions {
    /// Shared render policy (PR-5): all raw graph-id emission goes through
    /// its [`crate::response_shape::render_node_id`] chokepoint; ids are hidden by default.
    pub(crate) policy: RenderPolicy,
    pub(crate) include_map_pane: bool,
    pub(crate) include_exports: bool,
    /// Whether `sibling` neighbor rows are rendered (default `false`; `true` on `inspect` and
    /// `debug`; an explicit `include_siblings: false` wins over every preset).
    pub(crate) include_siblings: bool,
    pub(crate) include_call_trees: bool,
    pub(crate) neighbor_limit: Option<usize>,
    pub(crate) trail_limit: Option<usize>,
    pub(crate) callsite_limit: Option<usize>,
    pub(crate) exports_limit: Option<usize>,
    pub(crate) body_line_limit: Option<u32>,
    /// `include_coverage` (explicit, or the `debug` preset): the focal node keeps its own
    /// `semantic_facts`, and `coverage` is the whole summary block. Without it, `coverage` is one
    /// line, its state and gap count (on-point slice 1, proposal 7.1.2). An explicit
    /// `include_coverage: false` wins over every preset.
    pub(crate) include_coverage: bool,
    native_caller_kinds: Option<std::collections::BTreeSet<String>>,
    native_callee_kinds: Option<std::collections::BTreeSet<String>>,
    pub(crate) native_caller_crate: Option<String>,
}

/// The default view (PR-6 hard cut): what an omitted `detail` renders. Every lens keeps its focal
/// content — full body, focal node, capped-but-present neighbors/exports/callsites — while the
/// global panes (map pane, call trees) are opt-in.
///
/// On-point slice 1 (proposal 7.6.2): an omitted `detail` stays this view, and the schema says
/// what it is. It is not `overview`: `overview` cuts a body at
/// [`MINIMAL_BODY_LINE_LIMIT`] lines (with a cursor to the rest), and an omitted `detail`
/// returning fewer body lines than before would make a default call worse.
impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            policy: RenderPolicy::default(),
            include_map_pane: false,
            include_exports: true,
            include_siblings: false,
            include_call_trees: false,
            neighbor_limit: Some(OVERVIEW_NEIGHBOR_LIMIT),
            trail_limit: Some(OVERVIEW_TRAIL_LIMIT),
            callsite_limit: Some(OVERVIEW_CALLSITE_LIMIT),
            exports_limit: Some(OVERVIEW_EXPORTS_LIMIT),
            body_line_limit: None,
            include_coverage: false,
            native_caller_kinds: None,
            native_callee_kinds: None,
            native_caller_crate: None,
        }
    }
}

impl RenderOptions {
    /// Per-detail observe render presets. `None` keeps the established
    /// overview-level default. Explicit `overview`, `inspect`, and `debug`
    /// map to the existing Minimal/Compact/Full behavior respectively;
    /// legacy spellings deserialize to the same Rust variants.
    fn preset_for(detail: Option<ReadViewDetailParam>) -> Self {
        match detail {
            None => Self::default(),
            Some(ReadViewDetailParam::Full) => Self {
                include_map_pane: true,
                include_exports: true,
                include_siblings: true,
                include_call_trees: true,
                neighbor_limit: None,
                trail_limit: None,
                callsite_limit: None,
                exports_limit: None,
                body_line_limit: None,
                include_coverage: true,
                ..Self::default()
            },
            Some(ReadViewDetailParam::Compact) => Self {
                include_map_pane: true,
                include_siblings: true,
                include_call_trees: false,
                neighbor_limit: Some(INSPECT_NEIGHBOR_LIMIT),
                trail_limit: Some(INSPECT_TRAIL_LIMIT),
                callsite_limit: Some(INSPECT_CALLSITE_LIMIT),
                exports_limit: Some(INSPECT_EXPORTS_LIMIT),
                ..Self::default()
            },
            // On-point slice 1 (proposal 7.6.1, defects `10 I-1`, `12 I-8`, `11 I-4`): `overview`
            // keeps the answer of each lens. It lists what the default view lists (10
            // neighbours, 10 trail rows, 12 call sites, 25 exports) and cuts a body at 32 lines;
            // `show_body` gives a cursor to the rest.
            Some(ReadViewDetailParam::Minimal) => Self {
                include_map_pane: false,
                include_call_trees: false,
                body_line_limit: Some(MINIMAL_BODY_LINE_LIMIT),
                ..Self::default()
            },
        }
    }

    /// The notices of the request's view options (on-point slice 1, proposal 7.4.7, defect
    /// `11 I-5`): a list limit above [`MAX_RENDERED_LIST_LIMIT`] or a `body_line_limit` above
    /// [`MAX_BODY_LINE_LIMIT`] is clamped, and the response says so.
    pub fn request_notices(lens: &str, params: &ReadViewOptionsParams) -> Vec<serde_json::Value> {
        let lists = [
            ("neighbor_limit", params.neighbor_limit),
            ("trail_limit", params.trail_limit),
            ("callsite_limit", params.callsite_limit),
            ("exports_limit", params.exports_limit),
        ];
        let mut notices = lists
            .into_iter()
            .filter_map(|(field, value)| {
                let value = value?;
                (value > MAX_RENDERED_LIST_LIMIT).then(|| {
                    clamp_notice(lens, field, value as u64, MAX_RENDERED_LIST_LIMIT as u64)
                })
            })
            .collect::<Vec<_>>();
        if let Some(limit) = params.body_line_limit
            && limit > MAX_BODY_LINE_LIMIT
        {
            notices.push(clamp_notice(
                lens,
                "body_line_limit",
                u64::from(limit),
                u64::from(MAX_BODY_LINE_LIMIT),
            ));
        }
        notices
    }

    pub fn from_params(params: &ReadViewOptionsParams) -> Self {
        // The single RenderPolicy construction site for observe: `detail`,
        // `ids`, and `debug` all funnel into the shared policy here.
        let policy = RenderPolicy::from_read_view_params(params);
        let preset = Self::preset_for(params.detail);

        // Explicit per-section knobs always override the detail preset.
        Self {
            policy,
            include_map_pane: params.include_map_pane.unwrap_or(preset.include_map_pane),
            include_exports: params.include_exports.unwrap_or(preset.include_exports),
            include_siblings: params.include_siblings.unwrap_or(preset.include_siblings),
            include_call_trees: params
                .include_call_trees
                .unwrap_or(preset.include_call_trees),
            neighbor_limit: clamp_list_limit(params.neighbor_limit.or(preset.neighbor_limit)),
            trail_limit: clamp_list_limit(params.trail_limit.or(preset.trail_limit)),
            callsite_limit: clamp_list_limit(params.callsite_limit.or(preset.callsite_limit)),
            exports_limit: clamp_list_limit(params.exports_limit.or(preset.exports_limit)),
            body_line_limit: clamp_body_line_limit(
                params.body_line_limit.or(preset.body_line_limit),
            ),
            include_coverage: params.include_coverage.unwrap_or(preset.include_coverage),
            native_caller_kinds: None,
            native_callee_kinds: None,
            native_caller_crate: None,
        }
    }

    /// On-point slice 1 (proposal 7.1.4): the neighbor list of `show_body`, `show_callers`, and
    /// `follow_trail` is opt-in. Their answer is the body, the call lists, or the trail rows;
    /// the siblings are what `goto` gives. They come back with an explicit `neighbor_limit`, or
    /// with the `inspect` and `debug` presets. Otherwise the list is empty and
    /// `neighbors_truncated` gives its total.
    pub fn with_opt_in_neighbors(mut self, params: &ReadViewOptionsParams) -> Self {
        let asked = params.neighbor_limit.is_some()
            || params.include_siblings == Some(true)
            || matches!(
                params.detail,
                Some(ReadViewDetailParam::Compact | ReadViewDetailParam::Full)
            );
        if !asked {
            self.neighbor_limit = Some(0);
        }
        self
    }

    /// Whether the response lists neighbors. A lens that sends none does not count the
    /// coverage of the neighbor list (the Declarations of its module) in its status: no gap
    /// there can change its answer.
    pub fn shows_neighbors(&self) -> bool {
        self.neighbor_limit != Some(0)
    }

    /// On `follow_trail`, module/crate exports are opt-in: the lens answers
    /// with its trail rows, while `goto` gives exports. Exports come back with
    /// an explicit `exports_limit`, `include_exports: true`, or the `inspect`
    /// and `debug` presets; otherwise `exports_limit` becomes `Some(0)` and
    /// `exports` / `exports_page` are omitted.
    #[must_use]
    pub fn with_opt_in_exports(mut self, params: &ReadViewOptionsParams) -> Self {
        let asked = params.exports_limit.is_some()
            || params.include_exports == Some(true)
            || matches!(
                params.detail,
                Some(ReadViewDetailParam::Compact | ReadViewDetailParam::Full)
            );
        if !asked {
            self.exports_limit = Some(0);
        }
        self
    }

    /// Whether the response lists exports (`include_exports` is on and
    /// `exports_limit` is not `Some(0)`).
    #[must_use]
    pub(crate) fn shows_exports(&self) -> bool {
        self.include_exports && self.exports_limit != Some(0)
    }

    /// Whether the exports section (`exports` and `exports_page`) is omitted
    /// entirely (`exports_limit == Some(0)`, e.g. default `follow_trail`).
    #[must_use]
    pub(crate) fn omits_exports_section(&self) -> bool {
        self.exports_limit == Some(0)
    }

    /// The claims of `claims` that the response's facts make: without a neighbor list, the
    /// Declarations claims go (see [`Self::shows_neighbors`]).
    pub fn claims_of_sent_facts(
        &self,
        mut claims: Vec<crate::LensCoverage>,
    ) -> Vec<crate::LensCoverage> {
        if !self.shows_neighbors() {
            claims.retain(|claim| claim.capability != "declarations");
        }
        claims
    }

    pub fn with_call_filters(
        mut self,
        callers: Option<std::collections::BTreeSet<String>>,
        callees: Option<std::collections::BTreeSet<String>>,
    ) -> Self {
        self.native_caller_kinds = callers;
        self.native_callee_kinds = callees;
        self
    }

    pub fn with_caller_crate(mut self, caller_crate: Option<String>) -> Self {
        self.native_caller_crate = caller_crate;
        self
    }

    pub fn for_body_paging(mut self) -> Self {
        self.body_line_limit = None;
        self
    }

    pub fn for_call_paging(mut self) -> Self {
        self.callsite_limit = None;
        self.include_call_trees = false;
        self
    }

    pub fn for_trail_paging(mut self) -> Self {
        self.trail_limit = None;
        self
    }

    /// The same options with the call trees of a `show_callers` view on or off (on-point slice
    /// 5b: a `follow_trail` `show_callers` step may send its own `include_call_trees`).
    #[must_use]
    pub fn with_call_trees(mut self, include_call_trees: bool) -> Self {
        self.include_call_trees = include_call_trees;
        self
    }

    /// Whether a `show_callers` view renders its call trees.
    #[must_use]
    pub fn includes_call_trees(&self) -> bool {
        self.include_call_trees
    }
}

/// The notice of a `depth` above 1 whose call trees are not rendered (on-point slice 5b, defect
/// `13 I-12`): each level above 1 only adds a level of the call trees, so without
/// `include_call_trees` the depth changes nothing, and the response says so.
#[must_use]
pub fn depth_without_trees_notice(lens: &str, field: &str, depth: u32) -> serde_json::Value {
    serde_json::json!({
        "kind": "request_notice",
        "notice": "not_applied",
        "field": format!("request.params.{field}"),
        "message": format!(
            "{lens}: {field} {depth} adds levels of the call trees only with include_call_trees: true; without it the response lists the direct callers and callees, as depth 1 does"
        ),
    })
}

/// Flattened envelope-v2 byte span (`byte_start`/`byte_end`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct RenderedWireSpan {
    pub(crate) byte_start: u32,
    pub(crate) byte_end: u32,
}

impl From<Span> for RenderedWireSpan {
    fn from(span: Span) -> Self {
        Self {
            byte_start: span.start(),
            byte_end: span.end(),
        }
    }
}

impl From<(u32, u32)> for RenderedWireSpan {
    fn from((byte_start, byte_end): (u32, u32)) -> Self {
        Self {
            byte_start,
            byte_end,
        }
    }
}

impl RenderedWireSpan {
    pub(crate) fn as_tuple(self) -> (u32, u32) {
        (self.byte_start, self.byte_end)
    }
}

/// Whole-body position under `RenderedBodySlice.whole` when a body slice is
/// partial (`offset > 0` or trailing lines omitted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct RenderedWholeBody {
    pub(crate) line_start: u32,
    pub(crate) line_end: u32,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(crate) span: Option<RenderedWireSpan>,
}

#[derive(Debug, Serialize)]
#[doc(hidden)]
pub struct RenderedContextView {
    /// Envelope-v2 status facts (`{answered, complete, exhaustive}`).
    pub(crate) status: StatusFacts,
    /// Whether the request asked for full coverage (`include_coverage: true` or `detail: debug`).
    #[serde(skip)]
    pub(crate) include_coverage: bool,
    /// Diagnostics hoisted into the envelope's `diagnostics` slot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) diagnostics: Vec<serde_json::Value>,
    /// Omitted when it is only the default `{scale: "item"}`.
    #[serde(skip_serializing_if = "RenderedLocation::is_default_item")]
    pub(crate) focus: RenderedLocation,
    /// Absent when the request did not ask for the map pane.
    #[serde(skip_serializing_if = "RenderedMapPane::is_not_asked")]
    pub(crate) map_pane: RenderedMapPane,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) focal_node: Option<RenderedNodePin>,
    /// The coverage of the focal node's facts (`native_fact_reads::RowFactReader`): one line
    /// (`state`, `gap_count`) by default; the whole summary block, and the node's own
    /// `semantic_facts`, with `include_coverage`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) coverage: Option<serde_json::Value>,
    /// Neighbor slots of the focus; omitted when the lens did not request neighbors
    /// (`show_body`, `show_callers`, or `follow_trail` without `neighbor_limit` or
    /// `detail=inspect|debug`, or explicit `neighbor_limit=0`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) neighbors: Option<Vec<RenderedNeighborSlot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) neighbors_page: Option<WirePage>,
    /// The rows of a `follow_trail` step (callers, callees, or re-exports). Absent when the view
    /// has none; `steps` gives the row count of each step.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) trail: Vec<RenderedNeighborSlot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trail_page: Option<WirePage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) callgraph: Option<RenderedCallSlice>,
    /// The exports of a module or crate focus (an empty list means it exports
    /// nothing). Absent for an item or body focus, or when exports are omitted
    /// (`exports_limit: Some(0)`, such as default `follow_trail`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exports: Option<Vec<RenderedExport>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exports_page: Option<WirePage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<RenderedBodySlice>,
    /// `zoom in`: the rule that picked the view, and the views that it ranked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pick: Option<RenderedZoomPick>,
    /// `follow_trail`: the start view and each step, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) steps: Vec<RenderedTrailStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) page: Option<WirePage>,
    pub(crate) token_cost: usize,
}

/// The most candidates that a `zoom in` pick lists.
pub(crate) const ZOOM_PICK_CANDIDATE_LIMIT: usize = 10;

/// Why `zoom in` went to its view (output-7 step 16b). The first candidate is the view; zoom to
/// another one with `goto` on its `qualified_name`.
#[derive(Debug, Serialize)]
pub(crate) struct RenderedZoomPick {
    pub(crate) rule: &'static str,
    pub(crate) candidates: Vec<RenderedZoomCandidate>,
    pub(crate) candidates_page: WirePage,
}

/// One view that a `zoom in` ranked. On-point slice 6b (report section 11, cut 17; defect
/// `11 I-18`): an item names its `item_kind` (a module or a crate its `loc.scale`), and the
/// candidate gives one salience number, `uses` (the distinct functions that call or refer to
/// it); the whole `salience` record (`kind_rank`, `size_bytes`, ...) comes only with
/// `detail: debug` or `debug: true`.
#[derive(Debug, Serialize)]
pub(crate) struct RenderedZoomCandidate {
    pub(crate) qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) loc: Option<RenderedLocation>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_snake_enum"
    )]
    pub(crate) item_kind: Option<ItemKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) uses: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) salience: Option<ZoomSalience>,
}

/// One view of a `follow_trail`: index 0 is the start target, and each next index is the view
/// after one step.
#[derive(Debug, Serialize)]
pub struct RenderedTrailStep {
    pub index: usize,
    /// `start`, `goto`, `zoom_in`, `zoom_out`, `show_body`, `show_callers`, or `follow_trail`.
    pub lens: &'static str,
    /// The trail kind of a `follow_trail` step, or the depth of a `show_callers` step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// Track 6 (`6A-2`): 1-based hop number for climbed consecutive `callers` steps (`hop >= 2`);
    /// omitted on hop 1 and all other steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hop: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// The focus of the view after the step: its scale and its name.
    pub scale: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
    /// Whether the coverage of the facts of this view is complete.
    pub complete: bool,
    /// What the step returns: the neighbors of a `goto`, `zoom`, or `start` view, the body lines
    /// of `show_body`, the callers and callees of `show_callers`, or the rows of `follow_trail`.
    pub result: &'static str,
    pub result_count: usize,
    /// Where the step's result lives:
    /// - `response`: at top level (`neighbors`, `body`, `callgraph`, `trail`),
    ///   surviving to the final view and not omitted by render options.
    /// - `step`: kept in this step record because a later step replaced it.
    /// - `count_only`: neighbors superseded by a later `goto`/`zoom`, or
    ///   omitted because `render_options.shows_neighbors()` is false.
    pub result_at: &'static str,
    /// A `zoom_in` step: the rule that picked its view (defect `13 I-10`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<&'static str>,
    /// The kept body of a `show_body` step (`result_at: step`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<RenderedBodySlice>,
    /// The kept callers and callees of a `show_callers` step (`result_at: step`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) callgraph: Option<RenderedCallSlice>,
    /// The kept rows of a `follow_trail` step (`result_at: step`), cut at `trail_limit`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) trail: Vec<RenderedNeighborSlot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trail_page: Option<WirePage>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedLocation {
    pub(crate) scale: RenderedLocationKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(crate) span: Option<RenderedWireSpan>,
}

impl RenderedLocation {
    pub(crate) fn is_default_item(&self) -> bool {
        matches!(self.scale, RenderedLocationKind::Item)
            && self.id.is_none()
            && self.item.is_none()
            && self.file.is_none()
            && self.span.is_none()
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RenderedLocationKind {
    Workspace,
    Crate,
    Module,
    Cluster,
    Item,
    ExternalSymbol,
    Body,
    File,
    Unknown,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedNodePin {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    pub(crate) qualified_name: String,
    /// On-point slice 6b: sent only when it is not the last `::` segment of `qualified_name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) display_name: Option<String>,
    /// Omitted when `item_kind.is_some()` and kind is `NodeKind::Item`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_snake_enum"
    )]
    pub(crate) node_kind: Option<NodeKind>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_snake_enum"
    )]
    pub(crate) item_kind: Option<ItemKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(crate) span: Option<RenderedWireSpan>,
    /// The Rust source form (`pub`, `pub(crate)`, `pub(in path)`), as in every other tool.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_visibility"
    )]
    pub(crate) visibility: Option<Visibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) semantic_facts: Option<serde_json::Value>,
    /// The doc comment and the attributes; not sent when there are none, or when the body of a
    /// `show_body` view already holds them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) attributes: Vec<String>,
    /// On-point slice 4b: an out-of-line module's `file` and `span` are its own file, whole; this
    /// is its `mod` item in the parent's file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) declared_at: Option<RenderedDeclaration>,
}

/// Where an out-of-line module is declared: the file and span of its `mod` item (the response
/// adds its lines).
#[derive(Debug, Serialize)]
pub(crate) struct RenderedDeclaration {
    pub(crate) file: String,
    #[serde(flatten)]
    pub(crate) span: RenderedWireSpan,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedMapPane {
    /// Map-pane reuse token (a scope digest, not a node id), sent with every included pane: send
    /// it back as `known_map_pane_key` to skip an unchanged scope. On-point slice 1 (defect
    /// `10 I-5`): an `include_map_pane: true` without `detail` sends it too; before, only
    /// `detail: inspect|debug` did, so the reuse loop needed a preset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) key: Option<String>,
    /// Ancestor node ids of the focus. Omitted entirely when the pane is
    /// omitted or under [`crate::response_shape::IdStyle::Hidden`]; each element passes the id
    /// chokepoint otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) current_path: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scope: Option<RenderedMapScope>,
    pub(crate) reused: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) omitted: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedMapScope {
    pub(crate) crates: Vec<RenderedCratePin>,
    pub(crate) modules: Vec<RenderedModulePin>,
    pub(crate) clusters: Vec<RenderedClusterPin>,
    /// The crate target kinds that `crates` lists: `include_target_kinds`, or the default `lib`,
    /// `bin` (with `unknown` only when an unclassified crate is present).
    pub(crate) target_kinds: Vec<String>,
    /// The crates of the focus's edge neighbourhood that `target_kinds` left out.
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) crates_hidden_by_target_kind: usize,
    /// The crates left out by the pane's cap of 32 crates.
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) crates_over_cap: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedCratePin {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    pub(crate) qualified_name: String,
    pub(crate) efferent: u32,
    pub(crate) afferent: u32,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedModulePin {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    pub(crate) qualified_name: String,
    /// On-point slice 6b: sent only when it is not the last `::` segment of `qualified_name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) display_name: Option<String>,
    pub(crate) depth: u8,
    pub(crate) child_count: u32,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedClusterPin {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    pub(crate) qualified_name: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedNeighborSlot {
    pub(crate) qualified_name: String,
    /// Absent when it would give only `{scale: item}` for a row that has an `item_kind`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) loc: Option<RenderedLocation>,
    pub(crate) relation: NeighborKind,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_snake_enum"
    )]
    pub(crate) item_kind: Option<ItemKind>,
    /// Unified v2 site for re-export, call, or reference trail rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) site: Option<context::RenderedWireSite>,
    /// Per-module usage summary of a grouped `references` trail row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) usage_summary: Option<context::RenderedWireUsageSummary>,
    /// Enriched import binding of an `importers` trail row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) binding: Option<context::RenderedWireBinding>,
    /// Module dependency detail of a `dependencies` trail row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dependency: Option<context::RenderedWireModuleDependency>,
}

/// A body, or the part of a body that a line limit or a page returns. `span` (`byte_start`/
/// `byte_end`), `line_start`, and `line_end` (inclusive file lines) always name the returned
/// `text`. When the text is only a part of the body, `whole` gives the whole body. An empty
/// page (the end of the body) has `line_end` = `line_start` − 1.
#[derive(Debug, Serialize)]
pub(crate) struct RenderedBodySlice {
    pub(crate) file: String,
    #[serde(flatten)]
    pub(crate) span: RenderedWireSpan,
    pub(crate) line_start: u32,
    pub(crate) line_end: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) whole: Option<RenderedWholeBody>,
    pub(crate) lines_page: WirePage,
    pub(crate) text: String,
}

impl RenderedBodySlice {
    pub(crate) fn returned_line_count(&self) -> usize {
        self.lines_page.returned.unwrap_or(0)
    }

    pub(crate) fn total_line_count(&self) -> usize {
        self.lines_page.total.unwrap_or(0)
    }

    /// Whether trailing lines are omitted (`lines_page.has_more`); `false` on
    /// a final page even when `whole` is present.
    pub(crate) fn is_truncated(&self) -> bool {
        self.lines_page.has_more
    }
}

/// Which end of a call a row names: a caller row names its caller, a callee row its callee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallRowEnd {
    Caller,
    Callee,
}

/// One call row: the call site of its production copy, and the caller target kinds of its
/// copies when they are more than one kind (on-point slice 3a, proposal 9.1).
///
/// On-point slice 6b (proposal 12, lean rows: "call site"): the row names the end that is not
/// the focus, its file and its line. It does not repeat the focus (the callee of a caller row,
/// the caller of a callee row), the category that its target kind gives (`other`, `test`), or
/// `reference_kind: direct_call`. Its byte span serves the line table only: the tool drops it
/// once the line is known (`observe::lean_sites`).
#[derive(Debug, Clone)]
pub(crate) struct RenderedCallRow {
    pub(crate) site: EnrichedCallSite,
    pub(crate) caller_target_kinds: Vec<String>,
    pub(crate) end: CallRowEnd,
    /// The other end is not the focus (a copy, or another node), so the row names it too.
    pub(crate) names_focus_end: bool,
}

impl RenderedCallRow {
    pub(crate) fn new(
        site: EnrichedCallSite,
        caller_target_kinds: Vec<String>,
        end: CallRowEnd,
        focus: Option<&str>,
    ) -> Self {
        let focus_end = match end {
            CallRowEnd::Caller => Some(site.callee_qualified_name.as_str()),
            CallRowEnd::Callee => site.caller_qualified_name.as_deref(),
        };
        let names_focus_end = focus.is_none() || focus_end != focus;
        Self {
            site,
            caller_target_kinds,
            end,
            names_focus_end,
        }
    }
}

impl Serialize for RenderedCallRow {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let site = &self.site;
        let mut map = serializer.serialize_map(None)?;
        let caller = self.end == CallRowEnd::Caller || self.names_focus_end;
        let callee = self.end == CallRowEnd::Callee || self.names_focus_end;
        if caller {
            let mut caller_obj = serde_json::Map::new();
            if let Some(name) = &site.caller_qualified_name {
                caller_obj.insert(
                    "qualified_name".to_owned(),
                    serde_json::Value::from(name.as_str()),
                );
            }
            if let Some(kind) = &site.caller_target_kind {
                caller_obj.insert(
                    "target_kind".to_owned(),
                    serde_json::Value::from(kind.as_str()),
                );
            }
            if !self.caller_target_kinds.is_empty() {
                caller_obj.insert(
                    "target_kinds".to_owned(),
                    serde_json::json!(&self.caller_target_kinds),
                );
            }
            if !caller_obj.is_empty() {
                map.serialize_entry("caller", &caller_obj)?;
            }
        }
        if callee {
            let mut callee_role = RoleNode::named(site.callee_qualified_name.clone());
            if let Some(kind) = &site.callee_target_kind {
                callee_role = callee_role.with_target_kind(kind.clone());
            }
            map.serialize_entry("callee", &callee_role)?;
        }
        map.serialize_entry("file", &site.file)?;
        map.serialize_entry("byte_start", &site.start)?;
        map.serialize_entry("byte_end", &site.end)?;
        if !matches!(site.category.as_str(), "Other" | "Test") {
            map.serialize_entry("category", &snake_name(&site.category))?;
        }
        if site.reference_kind != "direct_call" {
            map.serialize_entry("reference_kind", &site.reference_kind)?;
        }
        map.end()
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedCallSlice {
    pub(crate) callers: Vec<RenderedCallRow>,
    pub(crate) callers_page: WirePage,
    pub(crate) callees: Vec<RenderedCallRow>,
    pub(crate) callees_page: WirePage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) callers_tree: Option<RenderedCallerTree>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) callees_tree: Option<RenderedCalleeTree>,
    pub(crate) depth: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) semantic_coverage: Option<RenderedCallCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) typed_calls: Option<RenderedTypedCalls>,
}

/// The typed call sites of the focus in each direction (`native_fact_reads::read_calls`), and the
/// input scopes of their origins in one `input_scopes` table. A site names its entry by the unit
/// digest key in `origin.input_scope`. When every site reads the same scope, the sites leave the
/// key out. By default an entry gives only its key and its site count. `full_input_scopes`
/// (`include_coverage`, the `detail: debug` default) adds the decoded source and config of the
/// unit. A call page keeps only the direction of its list (see `apply_call_page`).
#[derive(Debug, Default)]
pub(crate) struct RenderedTypedCalls {
    pub(crate) outgoing: Option<serde_json::Value>,
    pub(crate) incoming: Option<serde_json::Value>,
    /// The decoded unit key of each input scope that a read named, by its key.
    pub(crate) input_scopes: std::collections::BTreeMap<String, serde_json::Value>,
    pub(crate) full_input_scopes: bool,
}

impl RenderedTypedCalls {
    /// The sites of one direction (none for a read-limit stub).
    pub(crate) fn sites(direction: &serde_json::Value) -> &[serde_json::Value] {
        direction["sites"].as_array().map_or(&[], Vec::as_slice)
    }

    /// The wire form: the table holds only the scopes that the sent sites name, so a page of sites
    /// carries only its own scopes.
    fn to_wire(&self) -> serde_json::Value {
        let mut used = std::collections::BTreeMap::<&str, usize>::new();
        for direction in [&self.outgoing, &self.incoming].into_iter().flatten() {
            let unresolved = direction["unresolved_sites"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            for site in Self::sites(direction).iter().chain(unresolved) {
                if let Some(key) = site["origin"]["input_scope"].as_str() {
                    *used.entry(key).or_default() += 1;
                }
            }
        }
        let one_scope = used.len() == 1;
        let send = |direction: &serde_json::Value| {
            let mut direction = direction.clone();
            if one_scope {
                for list in ["sites", "unresolved_sites"] {
                    if let Some(sites) = direction
                        .get_mut(list)
                        .and_then(serde_json::Value::as_array_mut)
                    {
                        for site in sites {
                            if let Some(origin) = site["origin"].as_object_mut() {
                                origin.remove("input_scope");
                            }
                        }
                    }
                }
            }
            hoist_site_compilation(&mut direction);
            direction
        };
        let mut wire = serde_json::Map::new();
        if !used.is_empty() {
            let entries: Vec<serde_json::Value> = used
                .iter()
                .map(|(key, sites)| {
                    let mut entry = serde_json::json!({"key": key, "sites": sites});
                    if self.full_input_scopes
                        && let (Some(entry), Some(serde_json::Value::Object(scope))) =
                            (entry.as_object_mut(), self.input_scopes.get(*key))
                    {
                        entry.extend(scope.clone());
                    }
                    entry
                })
                .collect();
            // The rule of the table (one entry: the sites leave out `origin.input_scope`; more:
            // each site names its entry key) is in the tool description, not in each response.
            wire.insert(
                "input_scopes".into(),
                serde_json::json!({"entries": entries}),
            );
        }
        if let Some(outgoing) = &self.outgoing {
            wire.insert("outgoing".into(), send(outgoing));
        }
        if let Some(incoming) = &self.incoming {
            wire.insert("incoming".into(), send(incoming));
        }
        serde_json::Value::Object(wire)
    }
}

/// When every typed site of a direction (also the unresolved ones) has the same
/// `origin.compilation`, give it one time in the direction's `compilation`, and leave it out of
/// each site.
fn hoist_site_compilation(direction: &mut serde_json::Value) {
    let mut shared: Option<serde_json::Value> = None;
    let mut sites_seen = 0usize;
    for list in ["sites", "unresolved_sites"] {
        for site in direction[list].as_array().map_or(&[][..], Vec::as_slice) {
            let Some(compilation) = site["origin"].get("compilation") else {
                return;
            };
            match &shared {
                Some(value) if value != compilation => return,
                Some(_) => {}
                None => shared = Some(compilation.clone()),
            }
            sites_seen += 1;
        }
    }
    let Some(compilation) = shared.filter(|_| sites_seen > 0) else {
        return;
    };
    for list in ["sites", "unresolved_sites"] {
        if let Some(sites) = direction
            .get_mut(list)
            .and_then(serde_json::Value::as_array_mut)
        {
            for site in sites {
                if let Some(origin) = site["origin"].as_object_mut() {
                    origin.remove("compilation");
                }
            }
        }
    }
    if let Some(object) = direction.as_object_mut() {
        object.insert("compilation".into(), compilation);
    }
}

impl Serialize for RenderedTypedCalls {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_wire().serialize(serializer)
    }
}

/// The crate of a call-tree node, when its qualified name does not start with it. On-point slice
/// 6b (lean rows): the first segment of the name is the crate, so it is not said twice.
fn tree_crate_name(node: &CallGraphNode) -> Option<String> {
    let first = node.fn_qualified_name.split("::").next();
    node.crate_name
        .clone()
        .filter(|crate_name| Some(crate_name.as_str()) != first)
}

/// One function of a callers tree: `callers` holds the functions that call it. The view builds the
/// tree as a FE [`CallGraphNode`], whose child list is named `callees`; this type gives the list its
/// true name. On-point slice 6b: a function with no caller has no `callers` member (a cut branch
/// says `truncated_at_cycle` or `truncated_at_depth`).
#[derive(Debug, Serialize)]
pub(crate) struct RenderedCallerTree {
    pub(crate) qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) crate_name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) callers: Vec<RenderedCallerTree>,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) truncated_at_cycle: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) truncated_at_depth: bool,
}

impl From<&CallGraphNode> for RenderedCallerTree {
    fn from(node: &CallGraphNode) -> Self {
        Self {
            qualified_name: node.fn_qualified_name.clone(),
            crate_name: tree_crate_name(node),
            callers: node.callees.iter().map(Self::from).collect(),
            truncated_at_cycle: node.truncated_at_cycle,
            truncated_at_depth: node.truncated_at_depth,
        }
    }
}

/// One function of a callees tree: `callees` holds the functions that it calls. The truncation
/// flags are sent only when they are true.
#[derive(Debug, Serialize)]
pub(crate) struct RenderedCalleeTree {
    pub(crate) qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) crate_name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) callees: Vec<RenderedCalleeTree>,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) truncated_at_cycle: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) truncated_at_depth: bool,
}

impl From<&CallGraphNode> for RenderedCalleeTree {
    fn from(node: &CallGraphNode) -> Self {
        Self {
            qualified_name: node.fn_qualified_name.clone(),
            crate_name: tree_crate_name(node),
            callees: node.callees.iter().map(Self::from).collect(),
            truncated_at_cycle: node.truncated_at_cycle,
            truncated_at_depth: node.truncated_at_depth,
        }
    }
}

/// Refusal code of an edit that incomplete Calls coverage blocks. Its JSON value is the same as
/// the value of the edit engine's `EditRefusalCode::IncompleteCoverage`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CoverageRefusalCode {
    IncompleteCoverage,
}

/// The Calls coverage of a `show_callers` focus: `state` and `gap_count` by default, with detail
/// `gaps` rows (and `gaps_page` when capped) on `include_coverage: true` or `detail: debug`, and
/// proof internals only with `detail: debug` or `debug: true`.
#[derive(Debug, Serialize)]
pub(crate) struct RenderedCallCoverage {
    pub(crate) capability: SemanticCapability,
    pub(crate) state: &'static str,
    pub(crate) gap_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) possible_caller_gap_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) possible_caller_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gaps: Option<Vec<RenderedCallGap>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gaps_page: Option<WirePage>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(crate) proof: Option<RenderedCallProof>,
}

/// The proof internals of a Calls coverage (`detail: debug` or `debug: true` only).
#[derive(Debug, Serialize)]
pub(crate) struct RenderedCallProof {
    pub(crate) scope: &'static str,
    pub(crate) scope_accounting: serde_json::Value,
    pub(crate) accounting_available: bool,
    /// Legacy focal Calls coverage-state hint, not census-backed proof
    /// or overall edit safety. Retain this meaning for existing clients.
    pub(crate) complete_calls_proof: bool,
    pub(crate) proof_source: &'static str,
    pub(crate) census_proof_complete: bool,
    pub(crate) proof_required_edits: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) refusal_code: Option<CoverageRefusalCode>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderedCallGap {
    pub(crate) reason: ResolutionGapKind,
    /// A sentence for `reason`; only with `detail: debug` or `debug: true` (the reasons are
    /// documented by `tool_schema`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) explanation: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<String>,
    /// Byte range in the held snapshot, flattened as `byte_start`/`byte_end`.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(crate) span: Option<RenderedWireSpan>,
    /// Witnesses retained on this gap, not the total search candidate set.
    /// No ids are leaked or invented for an implicit call. On-point slice 6b: not sent when it is
    /// 0 (a gap with no candidate).
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) candidate_count: usize,
    /// How the gap touches the calls of the focus (output-9 step 4): `in_focus` is an unproved
    /// call inside the focus, so a callee can be missing; `possible_caller` is an unproved call
    /// outside the focus that can call it, so a caller can be missing.
    pub(crate) relation: &'static str,
    /// The innermost callable item (function, method, or associated function) that holds a
    /// `possible_caller` gap, the caller that the gap can hide. Never emitted for non-callable
    /// items such as structs or enums carrying `#[derive(...)]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) enclosing_function: Option<RoleNode>,
    /// The innermost non-callable item (for example a `struct`, `enum`, `trait`, `const`, or
    /// `static`) that holds a `possible_caller` gap such as a `#[derive(...)]` macro.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) enclosing_item: Option<RoleNode>,
}

/// One `request_notice` of kind `clamped` (on-point slice 1, proposal 7.4.7): `field` was
/// `requested`, and `applied` was used.
pub fn clamp_notice(lens: &str, field: &str, requested: u64, applied: u64) -> serde_json::Value {
    serde_json::json!({
        "kind": "request_notice",
        "notice": "clamped",
        "field": format!("request.params.{field}"),
        "requested": requested,
        "applied": applied,
        "message": format!(
            "{lens}: {field} {requested} is above its maximum, so {applied} was applied"
        ),
    })
}

impl RenderedMapPane {
    /// The request did not ask for the map pane, so the block says nothing and is not sent.
    pub(crate) fn is_not_asked(&self) -> bool {
        self.omitted && !self.reused && self.key.is_none()
    }
}

#[path = "observe_render_context.rs"]
mod context;
#[path = "observe_render_coverage.rs"]
pub(crate) mod coverage;
pub use coverage::{
    LensCoverage, lens_status, location_coverage, trail_coverage, trail_steps, view_coverage,
};
#[cfg(any(test, feature = "test-support"))]
pub fn native_call_coverage_for_test(
    snapshot: &rmc_graph_store::OpenedSnapshot,
    node: rmc_graph_model::NodeId,
) -> anyhow::Result<serde_json::Value> {
    // The whole coverage, with the proof internals of `detail: debug`.
    let policy = RenderPolicy {
        verbosity: crate::response_shape::Verbosity::Debug,
        ..RenderPolicy::default()
    };
    Ok(serde_json::to_value(context::render_call_coverage(
        snapshot, node, &policy, true,
    )?)?)
}

/// One name of a module's `exports`. The module can bind a name in several namespaces to the
/// same target (a unit or tuple struct binds its name as a type and as a constructor value):
/// such bindings are one entry.
///
/// On-point slice 6b (proposal 12, lean rows: "no export-row constants"; defect `10 I-16`): the
/// row sends its target, its target kind, its binding kind and its visibility, as the source
/// spells it. It does not send `from_module` (the module of the view, in every row), the
/// `namespaces`, or a `visible_name` that is the last segment of the target (only a rename,
/// `pub use a::B as C`, sends it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedExport {
    pub(crate) visible_name: String,
    pub(crate) namespaces: Vec<&'static str>,
    pub(crate) kind: &'static str,
    pub(crate) visibility: String,
    pub(crate) from_module: Option<String>,
    pub(crate) target: Option<String>,
    pub(crate) target_kind: Option<String>,
}

impl Serialize for RenderedExport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        let renamed = self
            .target
            .as_deref()
            .is_none_or(|target| target.rsplit("::").next() != Some(self.visible_name.as_str()));
        if renamed {
            map.serialize_entry("visible_name", &self.visible_name)?;
        }
        map.serialize_entry("binding_kind", &snake_name(self.kind))?;
        let visibility = match &self.from_module {
            Some(module) => source_visibility(&self.visibility, module),
            None => self.visibility.clone(),
        };
        // An export is `pub` unless it says otherwise (a `pub(crate)` export to a consumer).
        if visibility != "pub" {
            map.serialize_entry("visibility", &visibility)?;
        }
        if let Some(target) = &self.target {
            map.serialize_entry("qualified_name", target)?;
        }
        // An item target gives its snake_case `item_kind` (omitting `node_kind: item`); a module,
        // crate, or external symbol gives its snake_case `node_kind`. Never emit `target_kind`.
        if let Some(target_kind) = self.target_kind.as_deref() {
            let (node_kind, item_kind) = context::split_non_cargo_target_kind(target_kind);
            if let Some(node_kind) = node_kind {
                map.serialize_entry("node_kind", &node_kind)?;
            }
            if let Some(item_kind) = item_kind {
                map.serialize_entry("item_kind", &item_kind)?;
            }
        }
        map.end()
    }
}

/// Merge the bindings that differ only in their namespace into one entry each, in the order of
/// the first binding of each entry. The caps and the truncation counts read the merged entries.
pub(crate) fn merge_export_namespaces(bindings: &[EnrichedBinding]) -> Vec<RenderedExport> {
    let mut merged: Vec<RenderedExport> = Vec::new();
    let mut positions = std::collections::HashMap::new();
    for binding in bindings {
        let key = (
            binding.visible_name.as_str(),
            binding.kind,
            binding.visibility.as_str(),
            binding.from_module.as_deref(),
            binding.target.as_deref(),
            binding.target_kind.as_deref(),
        );
        match positions.get(&key) {
            Some(&position) => {
                let entry: &mut RenderedExport = &mut merged[position];
                if !entry.namespaces.contains(&binding.namespace) {
                    entry.namespaces.push(binding.namespace);
                }
            }
            None => {
                positions.insert(key, merged.len());
                merged.push(RenderedExport {
                    visible_name: binding.visible_name.clone(),
                    namespaces: vec![binding.namespace],
                    kind: binding.kind,
                    visibility: binding.visibility.clone(),
                    from_module: binding.from_module.clone(),
                    target: binding.target.clone(),
                    target_kind: binding.target_kind.clone(),
                });
            }
        }
    }
    merged
}

fn truncate_cloned<T: Clone>(values: &[T], limit: Option<usize>) -> (Vec<T>, WirePage) {
    let returned = limit.map_or(values.len(), |limit| limit.min(values.len()));
    (
        values.iter().take(returned).cloned().collect(),
        cut_page(returned, values.len()),
    )
}

pub(crate) fn cut_page(returned: usize, total: usize) -> WirePage {
    WirePage::from_cut_list(Some(returned), Some(total), returned < total)
}

pub(crate) fn optional_cut_page(page: WirePage) -> Option<WirePage> {
    page.has_more.then_some(page)
}

/// [`cut_page`] with `hint` when the list is cut: the option `field` set to the total (at most
/// [`MAX_RENDERED_LIST_LIMIT`]) lists all of it.
pub(crate) fn cut_page_with_limit_hint(returned: usize, total: usize, field: &str) -> WirePage {
    let mut page = cut_page(returned, total);
    if page.has_more {
        let wanted = total.min(MAX_RENDERED_LIST_LIMIT);
        page.hint = Some(if wanted < total {
            format!("{field}={wanted} lists the first {wanted} of {total}")
        } else {
            format!("{field}={wanted} lists all")
        });
    }
    page
}

fn clamp_list_limit(limit: Option<usize>) -> Option<usize> {
    limit.map(|limit| limit.min(MAX_RENDERED_LIST_LIMIT))
}

fn clamp_body_line_limit(limit: Option<u32>) -> Option<u32> {
    limit.map(|limit| limit.min(MAX_BODY_LINE_LIMIT))
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn serialize_visibility<S: serde::Serializer>(
    visibility: &Option<Visibility>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match visibility {
        Some(visibility) => serializer.serialize_str(visibility.source_text()),
        None => serializer.serialize_none(),
    }
}

fn cluster_id_to_hex(id: &ClusterId) -> String {
    let bytes = id.as_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
#[path = "../tests/observe_render_tests.rs"]
mod tests;
