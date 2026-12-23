use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::body::{body_location_for_item, materialise_body};
use super::context::{
    CallSiteRef, CallSlice, ContextView, ModuleDependencyDetail, NeighborKind, NeighborSlot,
    ReexportSite, ReferenceSite, UsageSummaryDetail, ViewOptions, build_context_view, child_ids,
    collect_file_neighbors, impl_member_parent, location_for_node,
};
use super::copies::{
    CallRowKey, CallSide, call_row_key, collapse_bindings, collapse_call_sites, collapse_usages,
};
use super::cost::{
    BUDGET_DEFAULT, CALL_SITE_TOKENS, CALLGRAPH_NODE_TOKENS, callgraph_tokens, ensure_budget,
};
use super::location::{ContextScale, Location, NavigationTarget, Span};
use crate::snapshot_freshness::FreshnessError;
use rmc_graph_model::NodeId;
use rmc_graph_model::labels::{item_kind_display_label, node_kind_label, usage_category_label};
use rmc_graph_model::{ItemKind, NodeKind};
use rmc_graph_query::model::{CallGraphNode, EnrichedBinding, EnrichedCallSite, UsageSummaryRow};
use rmc_graph_query::prelude::*;
use rmc_graph_query::shared::dependency_node_for;
use rmc_graph_roles::{CfgGaps, ExcludedByRole, RoleFilter, RoleMap};
use rmc_graph_store::OpenedSnapshot;

/// Maps a frozen snapshot byte span into the current working tree.
///
/// Runtime/edit-session code implements this trait outside this crate. Returning
/// `None` means the range was deleted or overlapped by pending edits and body
/// materialization must refuse instead of reading stale bytes.
pub trait SpanTranslator {
    fn to_current(&self, file: &std::path::Path, start: u32, end: u32) -> Option<(u32, u32)>;
}

/// A replayable navigation/read-view step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NavStep {
    Goto(NavigationTarget),
    ZoomIn,
    ZoomOut,
    ShowBody,
    ShowCallers(u32),
    FollowTrail(TrailKind),
    FollowTrailGrouped {
        kind: TrailKind,
        group_by_module: bool,
    },
}

/// Hyperedge kind to walk from the current navigation focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TrailKind {
    ReExportChain,
    Callers,
    Callees,
    References,
    Importers,
    Dependencies,
}

/// Co-located sort order label for [`Navigator::follow_hyperedge_with_options`] and the trail
/// sorters in this module (`15 I-13`).
#[must_use]
pub fn trail_order_by(kind: TrailKind, group_by_module: bool) -> &'static str {
    match kind {
        TrailKind::ReExportChain => "from_to_hop_order",
        TrailKind::Callers | TrailKind::Callees => "qualified_name",
        TrailKind::References if group_by_module => "count_desc_then_name",
        TrailKind::References => "file_then_span",
        TrailKind::Importers => "from_module_then_name",
        TrailKind::Dependencies => "target_module",
    }
}

/// The rule of `zoom in` from a workspace.
pub const ZOOM_RULE_WORKSPACE: &str = "the first crate by name";
/// The rule of `zoom in` from a crate.
pub const ZOOM_RULE_CRATE: &str = "the root module of the crate";
/// The rule of `zoom in` from a module.
pub const ZOOM_RULE_MODULE: &str = "the most salient child: a type or a function first, then a submodule, then another item, then a const or a static; then `pub`, then restricted `pub(..)`, then private; then more distinct functions that use it: the callers of a function, the referrers of a type or another item (not counted when the module has more than 64 children); then the larger source size; then the qualified name";
/// The rule of `zoom in` from an item.
pub const ZOOM_RULE_ITEM: &str = "the body of the item";
/// The rule of `zoom in` from a file. On-point slice 5b (defect `11 I-2`): the item list of a
/// file is in source order (by start), so the pick is the item that starts first.
pub const ZOOM_RULE_FILE: &str =
    "the first item of the file in source order (the item that starts first)";

/// The short id of each `zoom in` rule, with its sentence (on-point slice 6c, the lean envelope):
/// a response names the rule by its id (`data.pick.rule`, a trail step's `rule`); `tool_schema`
/// gives the sentences, which are the same in every response.
pub const ZOOM_RULE_IDS: &[(&str, &str)] = &[
    ("first_crate_by_name", ZOOM_RULE_WORKSPACE),
    ("crate_root_module", ZOOM_RULE_CRATE),
    ("most_salient_child", ZOOM_RULE_MODULE),
    ("item_body", ZOOM_RULE_ITEM),
    ("first_item_in_source_order", ZOOM_RULE_FILE),
];

/// The id of the `zoom in` rule `rule` ([`ZOOM_RULE_IDS`]); a sentence with no id is its own id.
#[must_use]
pub fn zoom_rule_id(rule: &'static str) -> &'static str {
    ZOOM_RULE_IDS
        .iter()
        .find(|(_, sentence)| *sentence == rule)
        .map_or(rule, |(id, _)| id)
}

/// The rule of `zoom in` from a view of `scale` (on-point slice 5b, defect `13 I-10`: a trail's
/// `zoom_in` step names the rule that picked its view). `None` for a scale that cannot zoom in.
#[must_use]
pub fn zoom_in_rule(scale: ContextScale) -> Option<&'static str> {
    match scale {
        ContextScale::Workspace => Some(ZOOM_RULE_WORKSPACE),
        ContextScale::Crate => Some(ZOOM_RULE_CRATE),
        ContextScale::Module => Some(ZOOM_RULE_MODULE),
        ContextScale::Item => Some(ZOOM_RULE_ITEM),
        ContextScale::File => Some(ZOOM_RULE_FILE),
        _ => None,
    }
}

/// Why `zoom in` picked its view: the rule, and the views that the rule ranked, in rank order.
/// The first candidate is the pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoomPick {
    rule: &'static str,
    candidates: Vec<ZoomCandidate>,
}

impl ZoomPick {
    #[must_use]
    pub fn rule(&self) -> &'static str {
        self.rule
    }

    #[must_use]
    pub fn candidates(&self) -> &[ZoomCandidate] {
        &self.candidates
    }
}

/// One view that `zoom in` could go to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoomCandidate {
    location: Location,
    qualified_name: String,
    item_kind: Option<ItemKind>,
    salience: Option<ZoomSalience>,
}

impl ZoomCandidate {
    fn plain(location: Location, qualified_name: String, item_kind: Option<ItemKind>) -> Self {
        Self {
            location,
            qualified_name,
            item_kind,
            salience: None,
        }
    }

    #[must_use]
    pub fn location(&self) -> &Location {
        &self.location
    }

    #[must_use]
    pub fn qualified_name(&self) -> &str {
        &self.qualified_name
    }

    #[must_use]
    pub fn item_kind(&self) -> Option<ItemKind> {
        self.item_kind
    }

    /// The signals of the module rule ([`ZOOM_RULE_MODULE`]); `None` for the other rules.
    #[must_use]
    pub fn salience(&self) -> Option<&ZoomSalience> {
        self.salience.as_ref()
    }
}

/// The signals that rank the children of a module, in rule order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZoomSalience {
    /// 4 a type or a function, 3 a submodule, 2 another item, 1 a const or a static.
    pub kind_rank: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    /// A function: its distinct caller functions. Absent for another item, and when the module
    /// has too many children to count them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callers: Option<u32>,
    /// A type or another item that is not a function: the distinct functions that refer to it.
    /// Absent for a function, and when the module has too many children to count them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referrers: Option<u32>,
    pub size_bytes: u32,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ViewError {
    #[error("qualified name did not resolve: {0}")]
    Unresolved(String),
    #[error("qualified name is an external symbol: {0}")]
    ExternalSymbol(String),
    /// A node-id target that does not name exactly one node (invalid, unknown, or ambiguous).
    #[error("{0}")]
    NodeIdTarget(rmc_graph_query::resolve::NodeIdTargetError),
    #[error("cannot zoom in from {0:?}")]
    NoZoomIn(ContextScale),
    #[error("cannot zoom out from {0:?}")]
    NoZoomOut(ContextScale),
    #[error("show_body requires item or body scale (got {0:?})")]
    BodyAtWrongScale(ContextScale),
    #[error("focus item has no body metadata")]
    BodyMissing,
    #[error("body span is not readable in the current source: {file}:{start}..{end}")]
    BodySpanUnavailable { file: String, start: u32, end: u32 },
    #[error(
        "snapshot is stale for workspace {workspace_root}: graph fingerprint {snapshot_fingerprint}, current fingerprint {current_fingerprint}"
    )]
    StaleSnapshot {
        workspace_root: String,
        snapshot_fingerprint: String,
        current_fingerprint: String,
    },
    /// On-point slice 2: the body's own file changed since the snapshot was built, so the graph
    /// span no longer fits the file. A body of an unchanged file is served from a stale snapshot.
    #[error("the body file {file} changed since the published snapshot was built")]
    BodyFileChanged {
        workspace_root: String,
        file: String,
    },
    #[error("cluster scale is a stub until analysis is wired")]
    ClusterStub,
    #[error("invalid byte span {0:?}")]
    InvalidSpan(Span),
    /// On-point slice 6a: a line target that names no lines of its file, or lines that are not
    /// the lines of its byte span.
    #[error("invalid lines: {0}")]
    InvalidLines(String),
    #[error("invalid view option: {0}")]
    InvalidOption(String),
    #[error("view too large: {tokens} tokens > budget {budget}")]
    ViewTooLarge { tokens: usize, budget: usize },
    #[error("snapshot query failed: {source}")]
    SnapshotQuery {
        #[source]
        source: ViewQuerySource,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ViewQuerySource {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

impl ViewQuerySource {
    fn from_anyhow(error: anyhow::Error) -> Self {
        let error = match error.downcast::<std::io::Error>() {
            Ok(error) => return Self::Io(error),
            Err(error) => error,
        };
        Self::Other(error.to_string())
    }
}

impl From<anyhow::Error> for ViewError {
    fn from(error: anyhow::Error) -> Self {
        Self::SnapshotQuery {
            source: ViewQuerySource::from_anyhow(error),
        }
    }
}

impl From<FreshnessError> for ViewError {
    fn from(error: FreshnessError) -> Self {
        match error {
            FreshnessError::Compute(message) => Self::SnapshotQuery {
                source: ViewQuerySource::Other(message),
            },
        }
    }
}

#[derive(Default)]
struct AdmittedCallers {
    sites: Vec<EnrichedCallSite>,
    excluded: ExcludedByRole,
    kinds: HashMap<CallRowKey, Vec<String>>,
    caller_ids: Vec<NodeId>,
}

/// Read-only navigator over a published `OpenedSnapshot`.
pub struct Navigator<'a> {
    snap: &'a OpenedSnapshot,
    budget: usize,
    view_options: ViewOptions,
    span_translator: Option<&'a dyn SpanTranslator>,
}

impl<'a> Navigator<'a> {
    #[must_use]
    pub fn new(snap: &'a OpenedSnapshot) -> Self {
        Self {
            snap,
            budget: BUDGET_DEFAULT,
            view_options: ViewOptions::default(),
            span_translator: None,
        }
    }

    #[must_use]
    pub fn with_budget(mut self, budget: usize) -> Self {
        self.budget = budget;
        self
    }

    pub fn goto(&self, loc: Location) -> Result<ContextView, ViewError> {
        if matches!(loc, Location::Cluster(_)) {
            return Err(ViewError::ClusterStub);
        }
        let view = build_context_view(self.snap, loc, &self.view_options)?;
        ensure_budget(&view, self.budget)?;
        Ok(view)
    }

    #[must_use]
    pub fn with_view_options(mut self, view_options: ViewOptions) -> Self {
        self.view_options = view_options;
        self
    }

    #[must_use]
    pub fn with_span_translator(mut self, span_translator: &'a dyn SpanTranslator) -> Self {
        self.span_translator = Some(span_translator);
        self
    }

    pub fn goto_target(&self, target: NavigationTarget) -> Result<ContextView, ViewError> {
        self.goto(target.resolve(self.snap)?)
    }

    /// Resolve `target` to its focus [`Location`] without materializing a full [`ContextView`]
    /// (skipping map-pane, focal-node, neighbor, and export assembly).
    pub fn resolve_target_location(&self, target: NavigationTarget) -> Result<Location, ViewError> {
        let loc = target.resolve(self.snap)?;
        if matches!(loc, Location::Cluster(_)) {
            return Err(ViewError::ClusterStub);
        }
        Ok(loc)
    }

    pub fn zoom_in(&self, view: &ContextView) -> Result<ContextView, ViewError> {
        self.zoom_in_with_pick(view).map(|(next, _)| next)
    }

    /// [`Self::zoom_in`], and the rule that picked the view with the other views that the rule
    /// ranked (output-7 step 16b), so that a caller can go to another one.
    pub fn zoom_in_with_pick(
        &self,
        view: &ContextView,
    ) -> Result<(ContextView, ZoomPick), ViewError> {
        let pick = self.zoom_in_pick_for_location(view.focus(), Some(view.neighbors()))?;
        let next = pick
            .candidates
            .first()
            .map(|candidate| candidate.location.clone())
            .ok_or(ViewError::NoZoomIn(view.scale()))?;
        Ok((self.goto(next)?, pick))
    }

    /// Zoom in directly from a resolved [`Location`] without first materializing a start
    /// [`ContextView`], preserving exact [`Self::zoom_in_with_pick`] semantics across every
    /// [`Location`] variant (including source-ordered [`ZOOM_RULE_FILE`] item picks).
    pub fn zoom_in_location_with_pick(
        &self,
        loc: &Location,
    ) -> Result<(ContextView, ZoomPick), ViewError> {
        let pick = self.zoom_in_pick_for_location(loc, None)?;
        let next = pick
            .candidates
            .first()
            .map(|candidate| candidate.location.clone())
            .ok_or(ViewError::NoZoomIn(loc.scale()))?;
        Ok((self.goto(next)?, pick))
    }

    fn zoom_in_pick_for_location(
        &self,
        loc: &Location,
        prebuilt_neighbors: Option<&[NeighborSlot]>,
    ) -> Result<ZoomPick, ViewError> {
        match loc {
            Location::Workspace => self.first_crate_pick(),
            Location::Crate(id) => self.root_module_pick(*id),
            Location::Module(id) => self.most_salient_child_pick(*id),
            Location::Item(id) => Ok(ZoomPick {
                rule: ZOOM_RULE_ITEM,
                candidates: vec![ZoomCandidate::plain(
                    body_location_for_item(self.snap, *id)?,
                    self.node_name(*id)?,
                    None,
                )],
            }),
            Location::Body { .. } => Err(ViewError::NoZoomIn(ContextScale::Body)),
            Location::ExternalSymbol(_) => Err(ViewError::NoZoomIn(ContextScale::ExternalSymbol)),
            Location::File { file, span } => match prebuilt_neighbors {
                Some(neighbors) => self.first_file_item_pick(neighbors),
                None => {
                    let neighbors = collect_file_neighbors(self.snap, file, *span)?;
                    self.first_file_item_pick(&neighbors)
                }
            },
            Location::Cluster(_) => Err(ViewError::ClusterStub),
        }
    }

    pub fn zoom_out(&self, view: &ContextView) -> Result<ContextView, ViewError> {
        self.zoom_out_location(view.focus())
    }

    /// Zoom out directly from a resolved [`Location`] without first materializing a start
    /// [`ContextView`], preserving exact [`Self::zoom_out`] semantics across every [`Location`]
    /// variant.
    pub fn zoom_out_location(&self, loc: &Location) -> Result<ContextView, ViewError> {
        let next = match loc {
            Location::Body { item, .. } => Location::Item(*item),
            Location::Item(id) | Location::Module(id) => self
                .parent_location(*id)?
                .ok_or_else(|| ViewError::NoZoomOut(loc.scale()))?,
            Location::ExternalSymbol(_) => {
                return Err(ViewError::NoZoomOut(ContextScale::ExternalSymbol));
            }
            Location::Crate(_) => Location::Workspace,
            Location::Workspace => return Err(ViewError::NoZoomOut(ContextScale::Workspace)),
            Location::File { .. } => return Err(ViewError::NoZoomOut(ContextScale::File)),
            Location::Cluster(_) => return Err(ViewError::ClusterStub),
        };
        self.goto(next)
    }

    pub fn show_body(&self, view: &ContextView) -> Result<ContextView, ViewError> {
        let (item, file, span) = match view.focus() {
            Location::Item(id) => match body_location_for_item(self.snap, *id)? {
                Location::Body { item, file, span } => (item, file, span),
                _ => return Err(ViewError::BodyMissing),
            },
            Location::Body { item, file, span } => (*item, file.clone(), *span),
            other => return Err(ViewError::BodyAtWrongScale(other.scale())),
        };
        let body = materialise_body(self.snap, &file, span, self.span_translator)?;
        let current_span = body.bytes();
        let next = view.clone().with_body(
            Location::Body {
                item,
                file,
                span: current_span,
            },
            body,
        );
        ensure_budget(&next, self.budget)?;
        Ok(next)
    }

    pub fn show_callers(&self, view: &ContextView, depth: u32) -> Result<ContextView, ViewError> {
        self.show_callers_with_options(view, depth, None, false)
    }

    pub fn show_callers_in_crate(
        &self,
        view: &ContextView,
        depth: u32,
        caller_crate: Option<&str>,
    ) -> Result<ContextView, ViewError> {
        self.show_callers_with_options(view, depth, caller_crate, false)
    }

    pub fn show_callers_with_options(
        &self,
        view: &ContextView,
        depth: u32,
        caller_crate: Option<&str>,
        include_references: bool,
    ) -> Result<ContextView, ViewError> {
        let Some(target) = view.focus().node_id() else {
            return Ok(view.clone());
        };
        let role_filter = self.view_options.role_filter();
        let roles = RoleMap::for_snapshot(self.snap)?;
        let AdmittedCallers {
            sites: mut callers,
            excluded: excluded_callers,
            kinds: caller_kinds,
            ..
        } = self.callers_of_copies(
            target,
            &roles,
            role_filter,
            caller_crate,
            include_references,
        )?;
        let mut callees = self
            .snap
            .calls_from_with_references(target, include_references)?;
        sort_call_sites(&mut callers);
        sort_call_sites(&mut callees);
        let bounded_depth = depth.min(8);
        let callees_tree = if bounded_depth > 1 {
            Some(
                self.snap
                    .call_graph_with_references(target, bounded_depth, include_references)?,
            )
        } else {
            None
        };
        let base_tokens = view
            .base_tokens_without_callgraph()
            .saturating_add((callers.len() + callees.len()).saturating_mul(CALL_SITE_TOKENS))
            .saturating_add(callees_tree.as_ref().map_or(0, callgraph_tokens));
        let callers_tree = if bounded_depth > 1 {
            Some(self.reverse_call_graph(
                target,
                bounded_depth,
                &roles,
                role_filter,
                caller_crate,
                include_references,
                base_tokens,
            )?)
        } else {
            None
        };
        let next = view.clone().with_callgraph(
            CallSlice::new(callers, callees, callers_tree, callees_tree, bounded_depth)
                .with_role_filter(role_filter, excluded_callers)
                .with_caller_kinds(caller_kinds),
        );
        ensure_budget(&next, self.budget)?;
        Ok(next)
    }

    /// The callers of `target` and of its copies (the same source declaration in another
    /// compilation, for example the `cfg(test)` copy of a lib, where test code calls it), each call
    /// site once, that `role_filter` admits via [`RoleMap::site_role`] + [`CfgGaps`]; the callers
    /// that it removed, by the site role of the call; the caller target kinds of the rows whose
    /// copies are in more than one kind; and the exact representative caller `NodeId`s for every
    /// admitted call site so display rows and climbing-trail frontiers share one filtered edge
    /// list.
    ///
    /// On-point slice 3a (proposal 9.1): the copies of one call site (the same call in a library
    /// function and in its `cfg(test)` copy) give one row, the production copy, whatever the
    /// order of the usage index, with the target kinds of every copy.
    fn callers_of_copies(
        &self,
        target: NodeId,
        roles: &RoleMap,
        role_filter: RoleFilter,
        caller_crate: Option<&str>,
        include_references: bool,
    ) -> Result<AdmittedCallers, ViewError> {
        let (sites, mut site_meta) = if include_references {
            crate::reference_owners::collect_incoming_reference_sites(
                self.snap,
                target,
                roles,
                caller_crate,
            )?
        } else {
            let mut sites = Vec::new();
            for copy in roles.copies_of(target) {
                match caller_crate {
                    Some(crate_name) => {
                        sites.extend(self.snap.callers_in_crate(copy, crate_name)?);
                    }
                    None => {
                        sites.extend(self.snap.who_calls_with_references(copy, false)?);
                    }
                }
            }
            if sites.is_empty() {
                return Ok(AdmittedCallers::default());
            }
            let site_meta = self.caller_site_metadata(target, roles, caller_crate)?;
            (sites, site_meta)
        };
        if sites.is_empty() {
            return Ok(AdmittedCallers::default());
        }
        let mut cfg_gaps = CfgGaps::new(self.snap, roles)?;
        let mut excluded = ExcludedByRole::default();
        let mut kinds = HashMap::new();
        let mut kept = Vec::new();
        let mut caller_ids = BTreeSet::new();
        for row in collapse_call_sites(sites, roles, CallSide::Caller) {
            let key = (
                roles.site_key(&row.site.file, (row.site.start, row.site.end)),
                row.site.caller_qualified_name.clone(),
            );
            let (site_crates, rep_ids) = site_meta.remove(&key).unwrap_or_default();
            let container = roles.role_of_span(&row.site.file, (row.site.start, row.site.end));
            let role = roles.site_role(container, site_crates, || {
                cfg_gaps.covers(&row.site.file, Some((row.site.start, row.site.end)))
            });
            if !role_filter.admits(role) {
                excluded.record(role);
                continue;
            }
            if !row.kinds.is_empty() {
                kinds.insert(call_row_key(&row.site), row.kinds);
            }
            caller_ids.extend(rep_ids);
            kept.push(row.site);
        }
        Ok(AdmittedCallers {
            sites: kept,
            excluded,
            kinds,
            caller_ids: caller_ids.into_iter().collect(),
        })
    }

    /// Collect per-`(SiteKey, caller_qualified_name)` compilation crates (`crate_of_node` of each
    /// raw callable usage's `consumer_module`) and representative caller `NodeId`s for `target`
    /// (and its copies) and `caller_crate`.
    fn caller_site_metadata(
        &self,
        target: NodeId,
        roles: &RoleMap,
        caller_crate: Option<&str>,
    ) -> Result<crate::reference_owners::CallerSiteMeta, ViewError> {
        let txn = self.snap.read_txn()?;
        let mut meta = crate::reference_owners::CallerSiteMeta::new();
        for copy in roles.copies_of(target) {
            for entry in self.snap.usages_for_target(&txn, copy)? {
                let usage = entry?;
                let Some(fn_id) = usage.consumer_function else {
                    continue;
                };
                if !usage.reference_kind.is_callable() {
                    continue;
                }
                if let Some(crate_qualified) = caller_crate
                    && !crate::reference_owners::owner_matches_crate(
                        &txn,
                        roles,
                        fn_id,
                        usage.consumer_module,
                        crate_qualified,
                    )?
                {
                    continue;
                }
                let caller_qname = txn.node(fn_id)?.map(|node| node.qualified_name);
                let key = (
                    roles.site_key(&usage.file, (usage.start, usage.end)),
                    caller_qname,
                );
                let (site_crates, rep_ids) = meta.entry(key).or_default();
                if let Some(crate_id) = roles.crate_of_node(usage.consumer_module) {
                    site_crates.insert(crate_id);
                }
                rep_ids.insert(roles.representative(fn_id));
            }
        }
        Ok(meta)
    }

    pub fn follow_trail(
        &self,
        start: NavigationTarget,
        steps: &[NavStep],
    ) -> Result<ContextView, ViewError> {
        let mut views = self.follow_trail_views(start, steps)?;
        Ok(views.pop().expect("a trail has its start view"))
    }

    /// Every view of a trail, in order: the view of `start`, then the view after each step. The
    /// last one is the [`Self::follow_trail`] result; the others are the views that the trail
    /// read on its way (a caller that reports the coverage of a trail reads all of them).
    pub fn follow_trail_views(
        &self,
        start: NavigationTarget,
        steps: &[NavStep],
    ) -> Result<Vec<ContextView>, ViewError> {
        self.follow_trail_views_indexed(start, steps)
            .map_err(|(_, error)| error)
    }

    /// Like [`Self::follow_trail_views`], carrying the exact 0-based failing step index (`Some(idx)`
    /// for `steps[idx]`, or `None` when resolving `start` itself fails) alongside [`ViewError`].
    ///
    /// Consecutive `TrailKind::Callers` steps climb outward across the call graph (`6A-2`):
    /// - Hop 1 runs identically to a single `callers` step (`callee: None`, `trail_frontier: []`)
    ///   and records the exact admitted caller `NodeId`s directly from graph `Usage` edges.
    /// - Hop `k >= 2` expands `hop_frontier = sorted_dedup(prev_caller_ids \ expanded)`, inserts
    ///   `hop_frontier` into `expanded`, and emits every admitted call site calling `hop_frontier`
    ///   (without filtering callers against `expanded`, preserving diamond/converging edges such as
    ///   `A -> B` alongside `A -> leaf`, `B -> leaf`, while `expanded` prevents re-expanding `A`
    ///   and guarantees clean cycle termination).
    /// - Any non-`Callers` step resets the run state.
    pub fn follow_trail_views_indexed(
        &self,
        start: NavigationTarget,
        steps: &[NavStep],
    ) -> Result<Vec<ContextView>, (Option<usize>, ViewError)> {
        let mut views = vec![self.goto_target(start).map_err(|error| (None, error))?];
        let mut callers_run: Option<(HashSet<NodeId>, Vec<NodeId>)> = None;
        for (idx, step) in steps.iter().enumerate() {
            let view = views.last().expect("a trail has its start view");
            let is_callers = matches!(
                step,
                NavStep::FollowTrail(TrailKind::Callers)
                    | NavStep::FollowTrailGrouped {
                        kind: TrailKind::Callers,
                        group_by_module: false,
                    }
            );
            let next = if is_callers {
                if let Some((expanded, next_frontier)) = callers_run.as_mut() {
                    self.follow_callers_hop(view, expanded, next_frontier)
                } else {
                    match self.follow_callers_hop1(view) {
                        Ok((hop1, state)) => {
                            callers_run = state;
                            Ok(hop1)
                        }
                        Err(err) => Err(err),
                    }
                }
            } else {
                callers_run = None;
                match step {
                    NavStep::Goto(target) => self.goto_target(target.clone()),
                    NavStep::ZoomIn => self.zoom_in(view),
                    NavStep::ZoomOut => self.zoom_out(view),
                    NavStep::ShowBody => self.show_body(view),
                    NavStep::ShowCallers(depth) => self.show_callers(view, *depth),
                    NavStep::FollowTrail(kind) => self.follow_hyperedge(view, *kind),
                    NavStep::FollowTrailGrouped {
                        kind,
                        group_by_module,
                    } => self.follow_hyperedge_with_options(view, *kind, *group_by_module),
                }
            }
            .map_err(|error| (Some(idx), error))?;
            views.push(next);
        }
        Ok(views)
    }

    /// Execute hop 1 of a `callers` run (byte-identical to single-step `follow_hyperedge`) and
    /// return the initialized `(expanded, next_frontier)` state built from the exact same filtered
    /// edge list that produced the displayed `NeighborSlot` rows.
    #[allow(clippy::type_complexity)]
    fn follow_callers_hop1(
        &self,
        view: &ContextView,
    ) -> Result<(ContextView, Option<(HashSet<NodeId>, Vec<NodeId>)>), ViewError> {
        let Some(target) = view.focus().node_id() else {
            return Ok((view.clone().with_trail(Vec::new()), None));
        };
        let roles = RoleMap::for_snapshot(self.snap)?;
        let (mut trail, excluded, next_frontier) = self.callers_trail_with_ids(target, &roles)?;
        sort_neighbor_slots(&mut trail);
        let next = view
            .clone()
            .with_filtered_trail(trail, Some((excluded, "caller_sites")));
        ensure_budget(&next, self.budget)?;
        let mut expanded = HashSet::new();
        expanded.insert(roles.representative(target));
        Ok((next, Some((expanded, next_frontier))))
    }

    /// Execute hop `k >= 2` of a contiguous `callers` run: expand unexpanded frontier nodes,
    /// emit all admitted call sites calling the frontier (preserving converging/diamond edges),
    /// and advance `next_frontier` to callers not yet in `expanded`.
    fn follow_callers_hop(
        &self,
        view: &ContextView,
        expanded: &mut HashSet<NodeId>,
        next_frontier: &mut Vec<NodeId>,
    ) -> Result<ContextView, ViewError> {
        let mut hop_frontier: Vec<NodeId> = next_frontier
            .iter()
            .copied()
            .filter(|id| !expanded.contains(id))
            .collect();
        hop_frontier.sort();
        hop_frontier.dedup();
        if hop_frontier.is_empty() {
            next_frontier.clear();
            let next = view.clone().with_climbed_trail(
                Vec::new(),
                Some((ExcludedByRole::default(), "caller_sites")),
                Vec::new(),
            );
            ensure_budget(&next, self.budget)?;
            return Ok(next);
        }
        for &id in &hop_frontier {
            expanded.insert(id);
        }
        let (mut trail, excluded, caller_ids) = self.callers_trail_frontier(&hop_frontier)?;
        sort_neighbor_slots(&mut trail);
        *next_frontier = caller_ids
            .into_iter()
            .filter(|id| !expanded.contains(id))
            .collect();
        let next =
            view.clone()
                .with_climbed_trail(trail, Some((excluded, "caller_sites")), hop_frontier);
        ensure_budget(&next, self.budget)?;
        Ok(next)
    }

    pub fn follow_hyperedge(
        &self,
        view: &ContextView,
        kind: TrailKind,
    ) -> Result<ContextView, ViewError> {
        self.follow_hyperedge_with_options(view, kind, false)
    }

    pub fn follow_hyperedge_with_options(
        &self,
        view: &ContextView,
        kind: TrailKind,
        group_by_module: bool,
    ) -> Result<ContextView, ViewError> {
        if group_by_module && kind != TrailKind::References {
            return Err(ViewError::InvalidOption(
                "group_by_module is only supported for TrailKind::References".to_string(),
            ));
        }
        let Some(target) = view.focus().node_id() else {
            return Ok(view.clone().with_trail(Vec::new()));
        };
        // A re-export trail keeps its from→to order; call trails are sorted by label;
        // reference, importer, and dependency trails use their own deterministic orderings.
        // On-point slice 5b (defect `13 I-2`): the callers, references and importers trails apply
        // the role filter of the request, as `show_callers` does, and count what it removed.
        let (trail, excluded) = match kind {
            TrailKind::ReExportChain => (self.re_export_trail(target)?, None),
            TrailKind::Callers => {
                let (mut trail, excluded) = self.callers_trail(target)?;
                sort_neighbor_slots(&mut trail);
                (trail, Some((excluded, "caller_sites")))
            }
            TrailKind::Callees => {
                let mut trail = self.callees_trail(target)?;
                sort_neighbor_slots(&mut trail);
                (trail, None)
            }
            TrailKind::References if group_by_module => {
                let (trail, excluded) = self.references_summary_trail(target)?;
                (trail, Some((excluded, "reference_sites")))
            }
            TrailKind::References => {
                let (trail, excluded) = self.references_trail(target)?;
                (trail, Some((excluded, "reference_sites")))
            }
            TrailKind::Importers => {
                let (trail, excluded) = self.importers_trail(target)?;
                (trail, Some((excluded, "importing_modules")))
            }
            TrailKind::Dependencies => (self.dependencies_trail(target)?, None),
        };
        let next = view.clone().with_filtered_trail(trail, excluded);
        ensure_budget(&next, self.budget)?;
        Ok(next)
    }

    fn first_crate_pick(&self) -> Result<ZoomPick, ViewError> {
        let mut metrics = self.snap.crate_dependency_metric()?;
        // On-point slice 3a: one candidate for a crate and its `cfg(test)` copy.
        let roles = RoleMap::for_snapshot(self.snap)?;
        metrics.retain(|metric| roles.crate_representative(metric.crate_id) == metric.crate_id);
        metrics.sort_by(|a, b| a.crate_name.cmp(&b.crate_name));
        if metrics.is_empty() {
            return Err(ViewError::NoZoomIn(ContextScale::Workspace));
        }
        Ok(ZoomPick {
            rule: ZOOM_RULE_WORKSPACE,
            candidates: metrics
                .into_iter()
                .map(|metric| {
                    ZoomCandidate::plain(Location::Crate(metric.crate_id), metric.crate_name, None)
                })
                .collect(),
        })
    }

    fn root_module_pick(&self, crate_id: NodeId) -> Result<ZoomPick, ViewError> {
        let module = self
            .snap
            .find_root_module_of(crate_id)?
            .ok_or(ViewError::NoZoomIn(ContextScale::Crate))?;
        Ok(ZoomPick {
            rule: ZOOM_RULE_CRATE,
            candidates: vec![ZoomCandidate::plain(
                Location::Module(module),
                self.node_name(module)?,
                None,
            )],
        })
    }

    fn node_name(&self, id: NodeId) -> Result<String, ViewError> {
        let txn = self.snap.read_txn()?;
        Ok(txn
            .node(id)?
            .map(|node| node.qualified_name)
            .unwrap_or_else(|| id.to_hex()))
    }

    /// Zoom into the module's most *salient* child rather than the
    /// alphabetically-first one, so `zoom in` lands on the primary type or
    /// function instead of, say, a leading `const`. Children are ranked
    /// most-salient-first by node class (named type/function > submodule >
    /// const/static), then public visibility, then distinct caller functions,
    /// then source size, with `(qualified_name, id)` as a deterministic final
    /// tie-break. The pick lists every child in that order ([`ZOOM_RULE_MODULE`]).
    fn most_salient_child_pick(&self, parent: NodeId) -> Result<ZoomPick, ViewError> {
        // Wide modules skip the caller-centrality pass to keep zoom-in cheap;
        // the other signals still order the pick.
        const CENTRALITY_MAX_CHILDREN: usize = 64;

        fn kind_rank(kind: NodeKind, item_kind: Option<ItemKind>) -> u8 {
            match kind {
                NodeKind::Item => match item_kind {
                    Some(k) if k.is_type() || k.is_callable() => 4,
                    Some(ItemKind::Const | ItemKind::Static) => 1,
                    Some(_) => 2,
                    None => 0,
                },
                NodeKind::Module => 3,
                _ => 0,
            }
        }
        fn visibility_rank(visibility: Option<&str>) -> u8 {
            match visibility {
                Some("pub") => 2,
                Some("pub(self)" | "private") => 0,
                Some(v) if v.starts_with("pub") => 1,
                _ => 0,
            }
        }
        struct Candidate {
            id: NodeId,
            node_kind: NodeKind,
            item_kind: Option<ItemKind>,
            visibility: Option<String>,
            kind_rank: u8,
            visibility_rank: u8,
            centrality: u32,
            /// `centrality` counts referrer functions (a type or another item), not callers.
            counts_referrers: bool,
            size: u32,
            qualified_name: String,
        }

        // Pass 1: collect module/item children under one read txn.
        let mut candidates: Vec<Candidate> = Vec::new();
        {
            let txn = self.snap.read_txn()?;
            let workspace_hash = &self.snap.manifest().workspace_hash;
            for child_id in child_ids(&txn, parent)? {
                let Some(node) = txn.node(child_id)? else {
                    continue;
                };
                if !matches!(node.kind, NodeKind::Module | NodeKind::Item) {
                    continue;
                }
                // On-point slice 4b (`11 I-1`): an out-of-line module's size is its own file,
                // not the length of its `mod x;` line.
                let own_size = crate::context::module_own_file(&txn, workspace_hash, &node)?
                    .map(|(_, len)| len);
                candidates.push(Candidate {
                    id: child_id,
                    node_kind: node.kind,
                    item_kind: node.item_kind,
                    visibility: node.visibility.clone(),
                    kind_rank: kind_rank(node.kind, node.item_kind),
                    visibility_rank: visibility_rank(node.visibility.as_deref()),
                    centrality: 0,
                    counts_referrers: false,
                    size: own_size.unwrap_or_else(|| {
                        node.span
                            .map_or(0, |(start, end)| end.saturating_sub(start))
                    }),
                    qualified_name: node.qualified_name,
                });
            }
        }
        if candidates.is_empty() {
            return Err(ViewError::NoZoomIn(ContextScale::Module));
        }

        // Pass 2: distinct caller functions as a secondary signal (bounded on
        // very wide modules). Runs after the read txn above is dropped so the
        // per-child `who_calls` query does not nest inside it.
        // A function counts its distinct caller functions; another item (a type, a const) counts
        // its distinct referrer functions, so that a type that the code names in many places
        // ranks above one that it names once (output-9 step 4).
        let centrality_counted = candidates.len() <= CENTRALITY_MAX_CHILDREN;
        if centrality_counted {
            for candidate in &mut candidates {
                if candidate.node_kind != NodeKind::Item {
                    continue;
                }
                if candidate.item_kind.is_some_and(|kind| kind.is_callable()) {
                    let call_sites = self.snap.who_calls(candidate.id)?;
                    candidate.centrality = distinct_caller_count(&call_sites);
                } else {
                    let referrers = self.snap.referrers_of(candidate.id)?;
                    candidate.centrality = u32::try_from(referrers.len()).unwrap_or(u32::MAX);
                    candidate.counts_referrers = true;
                }
            }
        }

        candidates.sort_by(|a, b| {
            b.kind_rank
                .cmp(&a.kind_rank)
                .then_with(|| b.visibility_rank.cmp(&a.visibility_rank))
                .then_with(|| b.centrality.cmp(&a.centrality))
                .then_with(|| b.size.cmp(&a.size))
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(ZoomPick {
            rule: ZOOM_RULE_MODULE,
            candidates: candidates
                .into_iter()
                .map(|candidate| ZoomCandidate {
                    location: match candidate.node_kind {
                        NodeKind::Module => Location::Module(candidate.id),
                        _ => Location::Item(candidate.id),
                    },
                    qualified_name: candidate.qualified_name,
                    item_kind: candidate.item_kind,
                    salience: Some(ZoomSalience {
                        kind_rank: candidate.kind_rank,
                        visibility: candidate.visibility,
                        callers: (centrality_counted && !candidate.counts_referrers)
                            .then_some(candidate.centrality),
                        referrers: (centrality_counted && candidate.counts_referrers)
                            .then_some(candidate.centrality),
                        size_bytes: candidate.size,
                    }),
                })
                .collect(),
        })
    }

    fn first_file_item_pick(&self, neighbors: &[NeighborSlot]) -> Result<ZoomPick, ViewError> {
        let candidates: Vec<ZoomCandidate> = neighbors
            .iter()
            .filter_map(|neighbor| match neighbor.loc() {
                Location::Item(id) => Some(ZoomCandidate::plain(
                    Location::Item(*id),
                    neighbor.label().to_string(),
                    neighbor.item_kind(),
                )),
                _ => None,
            })
            .collect();
        if candidates.is_empty() {
            return Err(ViewError::NoZoomIn(ContextScale::File));
        }
        Ok(ZoomPick {
            rule: ZOOM_RULE_FILE,
            candidates,
        })
    }

    fn parent_location(&self, id: NodeId) -> Result<Option<Location>, ViewError> {
        let txn = self.snap.read_txn()?;
        let Some(node) = txn.node(id)? else {
            return Ok(None);
        };
        let Some(parent_id) = node.parent_id else {
            // On-point slice 5b (defect `11 I-11`): a member of a trait impl has no parent node;
            // its parent is its self type, or the module of the impl.
            drop(txn);
            return Ok(impl_member_parent(self.snap, &node)?.map(
                |(parent_id, parent)| match parent.kind {
                    NodeKind::Crate => Location::Crate(parent_id),
                    NodeKind::Module => Location::Module(parent_id),
                    _ => Location::Item(parent_id),
                },
            ));
        };
        let Some(parent) = txn.node(parent_id)? else {
            return Ok(None);
        };
        Ok(match parent.kind {
            NodeKind::Workspace => Some(Location::Workspace),
            NodeKind::Crate => Some(Location::Crate(parent_id)),
            NodeKind::Module => Some(Location::Module(parent_id)),
            NodeKind::Item => Some(Location::Item(parent_id)),
            NodeKind::ExternalSymbol => None,
        })
    }

    /// The callers tree of `target`. It reuses the FE [`CallGraphNode`], so in this reverse tree
    /// the `callees` field of a node holds the functions that call it; the observe renderer gives
    /// that list the key `callers`.
    ///
    /// Uses path-local `on_path` cycle tracking rather than a shared visited set so diamond
    /// shapes and shorter paths are not falsely truncated or undercounted vs BFS
    /// `recursive_callers_count`. Enforces `self.budget` incrementally during expansion and caches
    /// per-node labels/referrers so layered fan-in DAGs fail fast instead of expanding
    /// exponentially before the post-build budget check.
    #[allow(clippy::too_many_arguments)]
    fn reverse_call_graph(
        &self,
        target: NodeId,
        depth: u32,
        roles: &RoleMap,
        role_filter: RoleFilter,
        caller_crate: Option<&str>,
        include_references: bool,
        base_tokens: usize,
    ) -> Result<CallGraphNode, ViewError> {
        let mut on_path = HashSet::new();
        let mut tokens_used = base_tokens;
        let mut labels_cache: HashMap<NodeId, (String, Option<String>)> = HashMap::new();
        let mut referrers_cache: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        let mut cfg_gaps = CfgGaps::new(self.snap, roles)?;
        self.reverse_call_graph_rec(
            roles.representative(target),
            depth,
            &mut on_path,
            roles,
            &mut cfg_gaps,
            role_filter,
            caller_crate,
            include_references,
            &mut tokens_used,
            &mut labels_cache,
            &mut referrers_cache,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn reverse_call_graph_rec(
        &self,
        target: NodeId,
        depth: u32,
        on_path: &mut HashSet<NodeId>,
        roles: &RoleMap,
        cfg_gaps: &mut CfgGaps<'_>,
        role_filter: RoleFilter,
        caller_crate: Option<&str>,
        include_references: bool,
        tokens_used: &mut usize,
        labels_cache: &mut HashMap<NodeId, (String, Option<String>)>,
        referrers_cache: &mut HashMap<NodeId, Vec<NodeId>>,
    ) -> Result<CallGraphNode, ViewError> {
        *tokens_used = tokens_used.saturating_add(CALLGRAPH_NODE_TOKENS);
        if *tokens_used > self.budget {
            return Err(ViewError::ViewTooLarge {
                tokens: *tokens_used,
                budget: self.budget,
            });
        }
        let (fn_qualified_name, crate_name) = match labels_cache.get(&target) {
            Some(cached) => cached.clone(),
            None => {
                let labels = self.node_callgraph_labels(target)?;
                labels_cache.insert(target, labels.clone());
                labels
            }
        };
        if !on_path.insert(target) {
            return Ok(CallGraphNode {
                fn_qualified_name,
                crate_name,
                callees: Vec::new(),
                truncated_at_cycle: true,
                truncated_at_depth: false,
            });
        }
        let referrers = match referrers_cache.get(&target) {
            Some(cached) => cached.clone(),
            None => {
                let mut fetched = self.referrers_of_target(
                    target,
                    roles,
                    cfg_gaps,
                    role_filter,
                    caller_crate,
                    include_references,
                )?;
                fetched.sort();
                referrers_cache.insert(target, fetched.clone());
                fetched
            }
        };
        if depth == 0 {
            on_path.remove(&target);
            return Ok(CallGraphNode {
                fn_qualified_name,
                crate_name,
                callees: Vec::new(),
                truncated_at_cycle: false,
                truncated_at_depth: !referrers.is_empty(),
            });
        }
        let mut callees = Vec::with_capacity(referrers.len());
        for referrer in referrers {
            callees.push(self.reverse_call_graph_rec(
                referrer,
                depth - 1,
                on_path,
                roles,
                cfg_gaps,
                role_filter,
                caller_crate,
                include_references,
                tokens_used,
                labels_cache,
                referrers_cache,
            )?);
        }
        on_path.remove(&target);
        callees.sort_by(|a, b| a.fn_qualified_name.cmp(&b.fn_qualified_name));
        Ok(CallGraphNode {
            fn_qualified_name,
            crate_name,
            callees,
            truncated_at_cycle: false,
            truncated_at_depth: false,
        })
    }

    /// Distinct functions referencing `target` (or any of its compilation copies), filtered by
    /// `include_references` (callable edges only when `false`), `role_filter` via
    /// [`RoleMap::site_role`] + [`CfgGaps`], and optional `caller_crate`, normalized to each
    /// caller's representative `NodeId`.
    fn referrers_of_target(
        &self,
        target: NodeId,
        roles: &RoleMap,
        cfg_gaps: &mut CfgGaps<'_>,
        role_filter: RoleFilter,
        caller_crate: Option<&str>,
        include_references: bool,
    ) -> Result<Vec<NodeId>, ViewError> {
        let txn = self.snap.read_txn()?;
        if include_references
            && txn
                .node(target)?
                .is_some_and(|node| node.kind == NodeKind::Module)
        {
            return Ok(Vec::new());
        }
        let mut raw = Vec::new();
        for copy in roles.copies_of(target) {
            for usage in self.snap.usages_for_target(&txn, copy)? {
                let usage = usage?;
                if !include_references && !usage.reference_kind.is_callable() {
                    continue;
                }
                let owner_id = if include_references {
                    crate::reference_owners::resolve_usage_owner(self.snap, &txn, roles, &usage)?.0
                } else {
                    let Some(referrer) = usage.consumer_function else {
                        continue;
                    };
                    referrer
                };
                if let Some(crate_qualified) = caller_crate
                    && !crate::reference_owners::owner_matches_crate(
                        &txn,
                        roles,
                        owner_id,
                        usage.consumer_module,
                        crate_qualified,
                    )?
                {
                    continue;
                }
                raw.push(usage);
            }
        }
        drop(txn);
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let mut admitted = Vec::new();
        for collapsed in collapse_usages(raw, roles) {
            let usage = collapsed.usage;
            let container = roles.role_of_span(&usage.file, (usage.start, usage.end));
            let role = roles.site_role(container, collapsed.crates, || {
                cfg_gaps.covers(&usage.file, Some((usage.start, usage.end)))
            });
            if role_filter.admits(role) {
                admitted.push(usage);
            }
        }
        if admitted.is_empty() {
            return Ok(Vec::new());
        }
        let txn = self.snap.read_txn()?;
        let mut referrers = HashSet::new();
        for usage in &admitted {
            let referrer = if include_references {
                Some(crate::reference_owners::resolve_usage_owner(self.snap, &txn, roles, usage)?.0)
            } else {
                usage.consumer_function
            };
            if let Some(referrer) = referrer {
                referrers.insert(roles.representative(referrer));
            }
        }
        Ok(referrers.into_iter().collect())
    }

    fn node_callgraph_labels(&self, target: NodeId) -> Result<(String, Option<String>), ViewError> {
        let txn = self.snap.read_txn()?;
        let Some(node) = txn.node(target)? else {
            return Ok((String::new(), None));
        };
        let crate_name = match node.crate_id {
            Some(crate_id) => txn.node(crate_id)?.map(|krate| krate.qualified_name),
            None => None,
        };
        Ok((node.qualified_name, crate_name))
    }

    /// Each re-export of `target` one time, in from→to order, with its `pub use` site
    /// ([`crate::reexport_trail`]).
    fn re_export_trail(&self, target: NodeId) -> Result<Vec<NeighborSlot>, ViewError> {
        crate::reexport_trail::re_export_steps(self.snap, target)
    }

    /// The callers of `target` and of its copies: the caller rows of `show_callers`, each call
    /// site once (its production copy), that the role filter of the request admits, and the
    /// callers that it removed (on-point slice 5b: the trail reuses `show_callers`, so the two
    /// lists agree, role filter included).
    fn callers_trail(
        &self,
        target: NodeId,
    ) -> Result<(Vec<NeighborSlot>, ExcludedByRole), ViewError> {
        let roles = RoleMap::for_snapshot(self.snap)?;
        let (rows, excluded, _) = self.callers_trail_with_ids(target, &roles)?;
        Ok((rows, excluded))
    }

    /// Single-pass caller trail builder returning both the displayed [`NeighborSlot`] rows and
    /// the sorted deduplicated representative caller `NodeId`s admitted by [`Self::callers_of_copies`],
    /// making display/traversal role disagreement structurally impossible.
    #[allow(clippy::type_complexity)]
    fn callers_trail_with_ids(
        &self,
        target: NodeId,
        roles: &RoleMap,
    ) -> Result<(Vec<NeighborSlot>, ExcludedByRole, Vec<NodeId>), ViewError> {
        let AdmittedCallers {
            sites: mut callers,
            excluded,
            caller_ids,
            ..
        } = self.callers_of_copies(target, roles, self.view_options.role_filter(), None, false)?;
        sort_call_sites(&mut callers);
        let rows = callers
            .iter()
            .map(|call| {
                let label = call
                    .caller_qualified_name
                    .as_deref()
                    .unwrap_or("<unknown caller>");
                self.call_site_neighbor(
                    call.caller_qualified_name.as_deref(),
                    label,
                    call,
                    NeighborKind::Caller,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((rows, excluded, caller_ids))
    }

    /// Emit all admitted call sites calling any node in `frontier` (`hop >= 2`), attaching
    /// `CallSiteRef::callee` to each row and returning the sorted deduplicated representative
    /// caller `NodeId`s for the subsequent hop (`6A-2`). Does NOT filter callers against
    /// `expanded`, so converging/diamond edges (`A -> B` when both `A` and `B` called `leaf`)
    /// are faithfully reported.
    #[allow(clippy::type_complexity)]
    fn callers_trail_frontier(
        &self,
        frontier: &[NodeId],
    ) -> Result<(Vec<NeighborSlot>, ExcludedByRole, Vec<NodeId>), ViewError> {
        let roles = RoleMap::for_snapshot(self.snap)?;
        let role_filter = self.view_options.role_filter();
        let mut cfg_gaps = CfgGaps::new(self.snap, &roles)?;
        let txn = self.snap.read_txn()?;
        let mut excluded = ExcludedByRole::default();
        let mut caller_ids = BTreeSet::new();
        let mut seen_rows: HashSet<(Option<NodeId>, String, u32, u32, String)> = HashSet::new();
        let mut rows = Vec::new();
        for &target in frontier {
            let callee_qname = txn
                .node(target)?
                .map(|node| node.qualified_name)
                .unwrap_or_default();
            let mut raw = Vec::new();
            for copy in roles.copies_of(target) {
                for entry in self.snap.usages_for_target(&txn, copy)? {
                    let usage = entry?;
                    if usage.consumer_function.is_some() && usage.reference_kind.is_callable() {
                        raw.push(usage);
                    }
                }
            }
            for collapsed in collapse_usages(raw, &roles) {
                let usage = collapsed.usage;
                let container = roles.role_of_span(&usage.file, (usage.start, usage.end));
                let role = roles.site_role(container, collapsed.crates, || {
                    cfg_gaps.covers(&usage.file, Some((usage.start, usage.end)))
                });
                if !role_filter.admits(role) {
                    excluded.record(role);
                    continue;
                }
                let caller_rep = usage.consumer_function.map(|id| roles.representative(id));
                if let Some(rep) = caller_rep {
                    caller_ids.insert(rep);
                }
                if !seen_rows.insert((
                    caller_rep,
                    usage.file.clone(),
                    usage.start,
                    usage.end,
                    callee_qname.clone(),
                )) {
                    continue;
                }
                let caller_node = match caller_rep {
                    Some(id) => txn.node(id)?,
                    None => None,
                };
                let label = caller_node
                    .as_ref()
                    .map(|node| node.qualified_name.clone())
                    .unwrap_or_else(|| "<unknown caller>".to_string());
                let loc = match (caller_rep, caller_node.as_ref()) {
                    (Some(id), Some(node)) => location_for_node(id, node),
                    _ => Location::File {
                        file: usage.file.clone(),
                        span: Some(Span::new(usage.start, usage.end)),
                    },
                };
                let item_kind = caller_node.as_ref().and_then(|node| node.item_kind);
                let call_site = CallSiteRef::new(usage.file, usage.start, usage.end)
                    .with_callee(callee_qname.clone());
                rows.push(
                    NeighborSlot::new(label, loc, NeighborKind::Caller, item_kind)
                        .with_call_site(call_site),
                );
            }
        }
        Ok((rows, excluded, caller_ids.into_iter().collect()))
    }

    /// The callees of `target` and of its copies (a `cfg(test)` block of a library function calls
    /// only in the test copy), each call site once (on-point slice 3a).
    fn callees_trail(&self, target: NodeId) -> Result<Vec<NeighborSlot>, ViewError> {
        let roles = RoleMap::for_snapshot(self.snap)?;
        let mut sites = Vec::new();
        for copy in roles.copies_of(target) {
            sites.extend(self.snap.calls_from(copy)?);
        }
        let mut callees: Vec<EnrichedCallSite> =
            collapse_call_sites(sites, &roles, CallSide::Callee)
                .into_iter()
                .map(|row| row.site)
                .collect();
        sort_call_sites(&mut callees);
        callees
            .iter()
            .map(|call| {
                self.call_site_neighbor(
                    Some(&call.callee_qualified_name),
                    &call.callee_qualified_name,
                    call,
                    NeighborKind::Callee,
                )
            })
            .collect()
    }

    /// The references of `target` and of its copies, each reference site once per consumer module
    /// class (the copy of the production module, on-point slice 3a), whose site the role filter
    /// admits via [`RoleMap::site_role`] over its participating compilations and non-test
    /// `UnknownCfg` gaps.
    fn admitted_usages(
        &self,
        target: NodeId,
        roles: &RoleMap,
    ) -> Result<(Vec<rmc_graph_model::Usage>, ExcludedByRole), ViewError> {
        let role_filter = self.view_options.role_filter();
        let mut raw = Vec::new();
        for copy in roles.copies_of(target) {
            raw.extend(self.snap.usages_of(copy)?);
        }
        if raw.is_empty() {
            return Ok((Vec::new(), ExcludedByRole::default()));
        }
        let mut cfg_gaps = CfgGaps::new(self.snap, roles)?;
        let mut excluded = ExcludedByRole::default();
        let mut kept = Vec::new();
        for collapsed in collapse_usages(raw, roles) {
            let usage = collapsed.usage;
            let container = roles.role_of_span(&usage.file, (usage.start, usage.end));
            let role = roles.site_role(container, collapsed.crates, || {
                cfg_gaps.covers(&usage.file, Some((usage.start, usage.end)))
            });
            if role_filter.admits(role) {
                kept.push(usage);
            } else {
                excluded.record(role);
            }
        }
        Ok((kept, excluded))
    }

    /// The references of `target` and of its copies that the role filter admits
    /// ([`Self::admitted_usages`]), and the sites that it removed.
    fn references_trail(
        &self,
        target: NodeId,
    ) -> Result<(Vec<NeighborSlot>, ExcludedByRole), ViewError> {
        let roles = RoleMap::for_snapshot(self.snap)?;
        let (mut kept, excluded) = self.admitted_usages(target, &roles)?;
        crate::reference_owners::recover_enclosing_callables(self.snap, &roles, &mut kept)?;
        let mut usages = self.snap.enrich_usages(kept, false)?;
        usages.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.start.cmp(&b.start))
                .then_with(|| a.end.cmp(&b.end))
                .then_with(|| a.consumer_module.cmp(&b.consumer_module))
                .then_with(|| a.consumer_function.cmp(&b.consumer_function))
                .then_with(|| a.category.cmp(b.category))
                .then_with(|| a.reference_kind.cmp(b.reference_kind))
        });
        let rows = usages
            .into_iter()
            .map(|usage| {
                let label = usage
                    .consumer_function
                    .clone()
                    .or_else(|| usage.consumer_module.clone())
                    .or_else(|| usage.file.clone())
                    .unwrap_or_else(|| "<usage>".to_string());
                let loc = usage
                    .consumer_function
                    .as_deref()
                    .or(usage.consumer_module.as_deref())
                    .and_then(|name| {
                        NavigationTarget::QualifiedName(name.to_string())
                            .resolve(self.snap)
                            .ok()
                    })
                    .or_else(|| {
                        usage.file.as_ref().map(|file| Location::File {
                            file: file.clone(),
                            span: usage.start.zip(usage.end).map(|(s, e)| Span::new(s, e)),
                        })
                    })
                    .unwrap_or(Location::Workspace);
                let item_kind = match loc.node_id() {
                    Some(id) => self.node_item_kind(id)?,
                    None => None,
                };
                Ok(
                    NeighborSlot::new(label, loc, NeighborKind::Reference, item_kind)
                        .with_reference_site(ReferenceSite {
                            file: usage.file,
                            span: usage.start.zip(usage.end).map(|(s, e)| [s, e]),
                            category: usage.category.to_string(),
                            reference_kind: usage.reference_kind.to_string(),
                            consumer_module: usage.consumer_module,
                            consumer_function: usage.consumer_function,
                        }),
                )
            })
            .collect::<Result<Vec<_>, ViewError>>()?;
        Ok((rows, excluded))
    }

    /// The references of `target` and of its copies grouped by consumer module: one group for
    /// each module, whatever the number of its compilations (on-point slice 3a, defect `13 I-3`),
    /// counting each reference site once. Only the sites that the role filter admits count
    /// (slice 5b), so a test module is a group only with `include_tests`.
    fn references_summary_trail(
        &self,
        target: NodeId,
    ) -> Result<(Vec<NeighborSlot>, ExcludedByRole), ViewError> {
        let roles = RoleMap::for_snapshot(self.snap)?;
        let (kept, excluded) = self.admitted_usages(target, &roles)?;
        let mut groups: std::collections::BTreeMap<
            NodeId,
            (usize, std::collections::BTreeMap<String, usize>),
        > = std::collections::BTreeMap::new();
        for usage in kept {
            let group = groups
                .entry(roles.representative(usage.consumer_module))
                .or_default();
            group.0 += 1;
            *group
                .1
                .entry(usage_category_label(usage.category).to_string())
                .or_default() += 1;
        }
        let txn = self.snap.read_txn()?;
        let mut rows = Vec::with_capacity(groups.len());
        for (module, (total_count, category_breakdown)) in groups {
            let (consumer_qualified_name, consumer_crate) = match txn.node(module)? {
                Some(node) => {
                    let krate = match node.crate_id {
                        Some(crate_id) => txn.node(crate_id)?.map(|krate| krate.qualified_name),
                        None => None,
                    };
                    (node.qualified_name, krate)
                }
                None => (String::new(), None),
            };
            rows.push((
                module,
                UsageSummaryRow {
                    consumer_qualified_name,
                    consumer_crate,
                    total_count,
                    category_breakdown,
                },
            ));
        }
        drop(txn);
        rows.sort_by(|(_, a), (_, b)| {
            b.total_count
                .cmp(&a.total_count)
                .then_with(|| a.consumer_qualified_name.cmp(&b.consumer_qualified_name))
                .then_with(|| a.consumer_crate.cmp(&b.consumer_crate))
                .then_with(|| a.category_breakdown.cmp(&b.category_breakdown))
        });
        let rows = rows
            .into_iter()
            .map(|(module, row)| {
                let loc = Location::Module(module);
                let item_kind = self.node_item_kind(module)?;
                Ok(NeighborSlot::new(
                    row.consumer_qualified_name,
                    loc,
                    NeighborKind::Reference,
                    item_kind,
                )
                .with_usage_summary(UsageSummaryDetail {
                    consumer_crate: row.consumer_crate,
                    total_count: row.total_count,
                    category_breakdown: row.category_breakdown,
                }))
            })
            .collect::<Result<Vec<_>, ViewError>>()?;
        Ok((rows, excluded))
    }

    /// The imports of `target` and of its copies, each importing module once (on-point slice 3a),
    /// whose module the role filter admits (slice 5b: a `#[cfg(test)]` module imports only with
    /// `include_tests`), and the importing modules that it removed.
    ///
    /// Track 6 (`13 I-7`): resolves each admitted binding's proven `use` site directly from the
    /// schema-45 `BINDING_SITES_BY_ID` side table (`BindingSite::line_start`, zero runtime disk
    /// I/O, zero `syn` reparsing, fail-closed `None` on intra-compilation duplicate collisions or
    /// virtual files).
    fn importers_trail(
        &self,
        target: NodeId,
    ) -> Result<(Vec<NeighborSlot>, ExcludedByRole), ViewError> {
        let roles = RoleMap::for_snapshot(self.snap)?;
        let role_filter = self.view_options.role_filter();
        let mut raw = Vec::new();
        for copy in roles.copies_of(target) {
            raw.extend(self.snap.who_imports(copy)?);
        }
        let mut excluded = ExcludedByRole::default();
        let mut admitted = Vec::new();
        for binding in collapse_bindings(raw, &roles) {
            let role = roles.role_of_node(roles.representative(binding.from_module));
            if role_filter.admits(role) {
                admitted.push(binding);
            } else {
                excluded.record(role);
            }
        }
        let txn = self.snap.read_txn()?;
        let sites: Vec<Option<ReexportSite>> = admitted
            .iter()
            .map(|binding| self.binding_reexport_site(&txn, binding))
            .collect::<Result<Vec<_>, _>>()?;
        drop(txn);
        let bindings = self.snap.enrich_bindings(admitted)?;
        let mut pairs: Vec<(EnrichedBinding, Option<ReexportSite>)> =
            bindings.into_iter().zip(sites).collect();
        pairs.sort_by(|(a, _), (b, _)| {
            a.from_module
                .cmp(&b.from_module)
                .then_with(|| a.visible_name.cmp(&b.visible_name))
                .then_with(|| a.namespace.cmp(b.namespace))
                .then_with(|| a.kind.cmp(b.kind))
                .then_with(|| a.target.cmp(&b.target))
        });
        let rows = pairs
            .into_iter()
            .map(|(binding, site)| {
                let label = binding
                    .from_module
                    .clone()
                    .unwrap_or_else(|| binding.visible_name.clone());
                let loc = binding
                    .from_module
                    .as_deref()
                    .and_then(|name| {
                        NavigationTarget::QualifiedName(name.to_string())
                            .resolve(self.snap)
                            .ok()
                    })
                    .unwrap_or(Location::Workspace);
                let item_kind = match loc.node_id() {
                    Some(id) => self.node_item_kind(id)?,
                    None => None,
                };
                Ok(
                    NeighborSlot::new(label, loc, NeighborKind::Importer, item_kind)
                        .with_site(site)
                        .with_binding(binding),
                )
            })
            .collect::<Result<Vec<_>, ViewError>>()?;
        Ok((rows, excluded))
    }

    fn binding_reexport_site(
        &self,
        txn: &rmc_graph_store::GraphReadTxn<'_>,
        binding: &rmc_graph_model::Binding,
    ) -> Result<Option<ReexportSite>, ViewError> {
        let binding_id = rmc_graph_store::binding_id_for(binding);
        let Some(site) = txn.binding_site(binding_id)? else {
            return Ok(None);
        };
        let Some(source_file) = txn.source_file(site.file)? else {
            return Ok(None);
        };
        if source_file.kind != rmc_graph_model::SourceFileKind::Workspace {
            return Ok(None);
        }
        if site.line_start == 0 {
            return Ok(None);
        }
        Ok(Some(ReexportSite::new(
            source_file.path,
            site.line_start,
            site.use_path,
        )))
    }

    fn dependencies_trail(&self, target: NodeId) -> Result<Vec<NeighborSlot>, ViewError> {
        let txn = self.snap.read_txn()?;
        let node_kind = txn.node(target)?.map(|n| n.kind);
        drop(txn);
        let module_id = match node_kind {
            Some(NodeKind::Module) => target,
            Some(NodeKind::Crate) => match self.snap.find_root_module_of(target)? {
                Some(root_module) => root_module,
                None => return Ok(Vec::new()),
            },
            _ => return Ok(Vec::new()),
        };

        let deps = self.snap.module_dependencies(module_id)?;
        let raw_imports = self.snap.imports_of(module_id)?;
        let enriched_imports = self.snap.enrich_bindings(raw_imports.clone())?;

        let txn = self.snap.read_txn()?;
        let (nodes, crate_names) = self.snap.node_maps(&txn)?;
        let module_node = nodes.get(&module_id);
        let module_qname = module_node
            .map(|n| n.qualified_name.clone())
            .unwrap_or_else(|| module_id.to_hex());
        let module_crate = module_node
            .and_then(|n| n.crate_id)
            .and_then(|cid| crate_names.get(&cid).cloned());

        let mut imports_by_target: HashMap<(String, String), Vec<EnrichedBinding>> = HashMap::new();
        let mut self_imports: Vec<EnrichedBinding> = Vec::new();
        for (raw, enriched) in raw_imports.iter().zip(enriched_imports.into_iter()) {
            match dependency_node_for(&nodes, raw.target) {
                Some((dep_id, dep_node)) if dep_id != module_id => {
                    let key = (
                        dep_node.qualified_name.clone(),
                        node_kind_label(dep_node, item_kind_display_label),
                    );
                    imports_by_target.entry(key).or_default().push(enriched);
                }
                _ => self_imports.push(enriched),
            }
        }
        drop(txn);

        let sort_bindings = |bindings: &mut Vec<EnrichedBinding>| {
            bindings.sort_by(|a, b| {
                a.visible_name
                    .cmp(&b.visible_name)
                    .then_with(|| a.namespace.cmp(b.namespace))
                    .then_with(|| a.kind.cmp(b.kind))
                    .then_with(|| a.target.cmp(&b.target))
            });
        };

        let mut out = Vec::with_capacity(deps.len() + usize::from(!self_imports.is_empty()));
        for dep in deps {
            let mut dep_imports = imports_by_target
                .remove(&(dep.target_module.clone(), dep.target_kind.clone()))
                .unwrap_or_default();
            sort_bindings(&mut dep_imports);
            let loc = crate::context::resolve_dependency_node(
                self.snap,
                &dep.target_module,
                &dep.target_kind,
            )?
            .map(|(id, node)| crate::context::location_for_node(id, &node))
            .unwrap_or(Location::Workspace);
            let item_kind = match loc.node_id() {
                Some(id) => self.node_item_kind(id)?,
                None => None,
            };
            out.push(
                NeighborSlot::new(dep.target_module, loc, NeighborKind::Dependency, item_kind)
                    .with_dependency(ModuleDependencyDetail {
                        target_kind: dep.target_kind,
                        target_crate: dep.target_crate,
                        import_count: dep.import_count,
                        usage_count: dep.usage_count,
                        symbols: dep.symbols,
                        imports: dep_imports,
                        self_module: false,
                    }),
            );
        }
        for (_, leftover) in imports_by_target {
            self_imports.extend(leftover);
        }
        if !self_imports.is_empty() {
            sort_bindings(&mut self_imports);
            let import_count = self_imports.len();
            out.push(
                NeighborSlot::new(
                    module_qname,
                    Location::Module(module_id),
                    NeighborKind::Dependency,
                    None,
                )
                .with_dependency(ModuleDependencyDetail {
                    target_kind: "module".to_string(),
                    target_crate: module_crate,
                    import_count,
                    usage_count: 0,
                    symbols: Vec::new(),
                    imports: self_imports,
                    self_module: true,
                }),
            );
        }
        Ok(out)
    }

    fn call_site_neighbor(
        &self,
        qualified_name: Option<&str>,
        label: &str,
        call: &EnrichedCallSite,
        kind: NeighborKind,
    ) -> Result<NeighborSlot, ViewError> {
        let loc = qualified_name
            .and_then(|name| {
                NavigationTarget::QualifiedName(name.to_string())
                    .resolve(self.snap)
                    .ok()
            })
            .unwrap_or_else(|| Location::File {
                file: call.file.clone(),
                span: Some(Span::new(call.start, call.end)),
            });
        let item_kind = match loc.node_id() {
            Some(id) => self.node_item_kind(id)?,
            None => None,
        };
        Ok(
            NeighborSlot::new(label, loc, kind, item_kind).with_call_site(CallSiteRef::new(
                call.file.clone(),
                call.start,
                call.end,
            )),
        )
    }

    fn node_item_kind(&self, target: NodeId) -> Result<Option<ItemKind>, ViewError> {
        let txn = self.snap.read_txn()?;
        Ok(txn.node(target)?.and_then(|node| node.item_kind))
    }
}

#[derive(Debug, Hash, PartialEq, Eq)]
enum CallerKey<'a> {
    Qualified(&'a str),
    CallSite {
        file: &'a str,
        start: u32,
        end: u32,
        callee_qualified_name: &'a str,
        category: &'a str,
    },
}

fn distinct_caller_count(call_sites: &[EnrichedCallSite]) -> u32 {
    let mut callers = HashSet::new();
    for call in call_sites {
        callers.insert(match call.caller_qualified_name.as_deref() {
            Some(caller) => CallerKey::Qualified(caller),
            None => CallerKey::CallSite {
                file: &call.file,
                start: call.start,
                end: call.end,
                callee_qualified_name: &call.callee_qualified_name,
                category: &call.category,
            },
        });
    }
    callers.len() as u32
}

fn sort_call_sites(calls: &mut [EnrichedCallSite]) {
    // Production-first stable order so limited pages surface lib/bin callers
    // before test/example compilations (RW-17).
    rmc_graph_query::model::sort_call_sites_production_first(calls);
}

fn sort_neighbor_slots(slots: &mut [NeighborSlot]) {
    slots.sort_by(|a, b| {
        a.label()
            .cmp(b.label())
            .then_with(|| {
                a.call_site()
                    .map(|c| (c.file(), c.span(), c.callee()))
                    .cmp(&b.call_site().map(|c| (c.file(), c.span(), c.callee())))
            })
            .then_with(|| format!("{:?}", a.loc()).cmp(&format!("{:?}", b.loc())))
    });
}

#[cfg(test)]
#[path = "../tests/navigate_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/call_roles_tests.rs"]
mod call_roles_tests;
