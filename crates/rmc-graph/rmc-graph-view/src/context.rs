//! Context-view types, rendering slices, and stable map-scope keys.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::cluster_stub::ClusterPin;
use super::cost;
use super::location::{ContextScale, Location, Span, Visibility};
use super::navigate::ViewError;
use rmc_graph_model::NodeId;
use rmc_graph_model::{ItemKind, Node, NodeKind};
use rmc_graph_query::model::{
    CallGraphNode, EnrichedBinding, EnrichedCallSite, ModuleDependencySymbol,
    filter_call_sites_by_target_kinds,
};
use rmc_graph_roles::{ExcludedByRole, RoleFilter};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use rmc_graph_store::GraphReadTxn;

#[path = "context_map.rs"]
mod map;
#[path = "context_neighbors.rs"]
mod neighbors;

pub use neighbors::{EXPORTS_ORDER_BY, impl_member_module, neighbors_order_by};
pub(crate) use neighbors::{
    build_context_view, collect_file_neighbors, impl_member_parent, location_for_node,
    resolve_dependency_node,
};

const MAP_CRATE_PIN_LIMIT: usize = 32;
const MAP_MODULE_PIN_LIMIT: usize = 64;
const DEFAULT_TARGET_KINDS: [&str; 2] = ["lib", "bin"];

/// Which exports to collect for a module or crate focus.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportsKind {
    /// All exports visible from the module (declared items + re-exports).
    #[default]
    All,
    /// Only explicit `pub use` re-exports declared directly in the module (consumer-independent).
    Declared,
    /// Only re-exported bindings visible to the consumer.
    Reexports,
}

/// Read-view options that affect map-pane assembly and export queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewOptions {
    include_target_kinds: Vec<String>,
    explicit_target_kinds: bool,
    known_map_pane_key: Option<String>,
    /// The roles of the code that the call lists and map-pane crate metrics show: production and
    /// unknown code by default; test, test-support, example, and bench code only on request.
    role_filter: RoleFilter,
    exports_consumer: Option<String>,
    exports_kind: ExportsKind,
}

impl Default for ViewOptions {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl ViewOptions {
    #[must_use]
    pub fn new(
        include_target_kinds: Option<Vec<String>>,
        known_map_pane_key: Option<String>,
    ) -> Self {
        let explicit_target_kinds = include_target_kinds.is_some();
        let include_target_kinds = include_target_kinds.unwrap_or_else(|| {
            DEFAULT_TARGET_KINDS
                .iter()
                .map(|kind| kind.to_string())
                .collect()
        });
        Self {
            include_target_kinds,
            explicit_target_kinds,
            known_map_pane_key,
            role_filter: RoleFilter::PRODUCTION,
            exports_consumer: None,
            exports_kind: ExportsKind::All,
        }
    }

    /// The same options with the role filter of the call lists.
    #[must_use]
    pub fn with_role_filter(mut self, role_filter: RoleFilter) -> Self {
        self.role_filter = role_filter;
        self
    }

    /// The same options with a role filter that admits test code and example or bench code when
    /// asked.
    #[must_use]
    pub fn with_roles(self, include_tests: bool, include_examples: bool) -> Self {
        self.with_role_filter(RoleFilter {
            include_tests,
            include_examples,
        })
    }

    /// Filter module/crate exports to bindings visible from the named consumer module or crate.
    #[must_use]
    pub fn with_exports_consumer(mut self, exports_consumer: Option<String>) -> Self {
        self.exports_consumer = exports_consumer;
        self
    }

    /// Select which exports (`all`, `declared`, or `reexports`) to collect on a module/crate focus.
    #[must_use]
    pub fn with_exports_kind(mut self, exports_kind: ExportsKind) -> Self {
        self.exports_kind = exports_kind;
        self
    }

    #[must_use]
    pub fn role_filter(&self) -> RoleFilter {
        self.role_filter
    }

    #[must_use]
    pub fn exports_consumer(&self) -> Option<&str> {
        self.exports_consumer.as_deref()
    }

    #[must_use]
    pub fn exports_kind(&self) -> ExportsKind {
        self.exports_kind
    }

    /// The crate target kinds that the map pane lists (the request's `include_target_kinds`, or
    /// the default `lib`, `bin`).
    #[must_use]
    pub fn include_target_kinds(&self) -> &[String] {
        &self.include_target_kinds
    }

    /// Whether the caller explicitly supplied `include_target_kinds`.
    #[must_use]
    pub(crate) fn has_explicit_target_kinds(&self) -> bool {
        self.explicit_target_kinds
    }

    #[must_use]
    pub fn known_map_pane_key(&self) -> Option<&str> {
        self.known_map_pane_key.as_deref()
    }

    #[must_use]
    pub(crate) fn includes_target_kind(&self, raw_target_kind: Option<&str>) -> bool {
        let kind = raw_target_kind.unwrap_or("unknown");
        if !self.explicit_target_kinds && kind == "unknown" {
            return true;
        }
        self.include_target_kinds
            .iter()
            .any(|allowed| allowed == kind)
    }
}

/// Return a stable key for the scope part of a map pane.
pub fn map_pane_scope_key(map_pane: &MapPane, options: &ViewOptions) -> String {
    let mut kinds = if map_pane.target_kinds().is_empty() || options.has_explicit_target_kinds() {
        options.include_target_kinds().to_vec()
    } else {
        map_pane.target_kinds().to_vec()
    };
    kinds.sort_unstable();

    let mut crate_pins: Vec<(String, u32, u32)> = map_pane
        .crates()
        .iter()
        .map(|crate_pin| {
            (
                crate_pin.id().to_hex(),
                crate_pin.efferent(),
                crate_pin.afferent(),
            )
        })
        .collect();
    crate_pins.sort_unstable();

    let mut module_ids: Vec<String> = map_pane
        .modules()
        .iter()
        .map(|module_pin| module_pin.id().to_hex())
        .collect();
    module_ids.sort_unstable();

    let mut cluster_ids: Vec<String> = map_pane
        .clusters()
        .iter()
        .map(|cluster_pin| cluster_id_to_hex(cluster_pin.id().as_bytes()))
        .collect();
    cluster_ids.sort_unstable();

    let roles = options.role_filter();
    let mut payload = String::new();
    let _ = write!(
        &mut payload,
        "mp|v2|crate_cap:{}|module_cap:{}|tests:{}|examples:{}|",
        MAP_CRATE_PIN_LIMIT, MAP_MODULE_PIN_LIMIT, roles.include_tests, roles.include_examples,
    );
    for kind in kinds {
        let _ = write!(&mut payload, "kind:{kind}|");
    }
    for (crate_id, efferent, afferent) in crate_pins {
        let _ = write!(&mut payload, "crate:{crate_id}:{efferent}:{afferent}|");
    }
    for module_id in module_ids {
        let _ = write!(&mut payload, "module:{module_id}|");
    }
    for cluster_id in cluster_ids {
        let _ = write!(&mut payload, "cluster:{cluster_id}|");
    }

    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    let digest = hasher.finalize();
    digest_to_hex(&digest[..])
}

/// Deterministic read-side context for a navigation focus.
#[derive(Debug, Clone, Serialize)]
pub struct ContextView {
    focus: Location,
    map_pane: MapPane,
    focal_node: Option<NodePin>,
    neighbors: Vec<NeighborSlot>,
    trail: Vec<NeighborSlot>,
    callgraph: Option<CallSlice>,
    exports: Vec<EnrichedBinding>,
    body: Option<BodySlice>,
    /// On-point slice 5b (defect `13 I-2`): the rows of the trail that the role filter removed,
    /// by role, and what one row is (`reference_sites`, `importing_modules`, `caller_sites`).
    #[serde(skip)]
    trail_excluded: Option<(ExcludedByRole, &'static str)>,
    /// Track 6 (`6A-2`): the exact frontier `NodeId`s expanded at hop `k >= 2` of consecutive
    /// `callers` trail steps, used by coverage rendering to audit `possible_caller` gaps across
    /// the frontier rather than only the initial focus. Empty on hop 1 and non-climbed trails.
    #[serde(skip)]
    trail_frontier: Vec<NodeId>,
    token_cost: usize,
}

impl ContextView {
    pub(crate) fn new(
        focus: Location,
        map_pane: MapPane,
        focal_node: Option<NodePin>,
        neighbors: Vec<NeighborSlot>,
        exports: Vec<EnrichedBinding>,
    ) -> Self {
        let token_cost = cost::estimate(
            &focal_node,
            &neighbors,
            &[],
            &map_pane,
            None,
            None,
            &exports,
        );
        Self {
            focus,
            map_pane,
            focal_node,
            neighbors,
            trail: Vec::new(),
            callgraph: None,
            exports,
            body: None,
            trail_excluded: None,
            trail_frontier: Vec::new(),
            token_cost,
        }
    }

    /// The trail rows that the role filter removed, by role, and the unit of one row; `None`
    /// when the trail kind has no role filter (a re-export chain, a dependency list) or the view
    /// has no trail.
    #[must_use]
    pub fn trail_excluded(&self) -> Option<(ExcludedByRole, &'static str)> {
        self.trail_excluded
    }

    /// Frontier `NodeId`s expanded to produce a climbed multi-hop `callers` trail (`hop >= 2`).
    /// Empty for hop-1 trails and non-callers views.
    #[must_use]
    pub fn trail_frontier(&self) -> &[NodeId] {
        &self.trail_frontier
    }

    #[must_use]
    pub fn focus(&self) -> &Location {
        &self.focus
    }

    #[must_use]
    pub fn scale(&self) -> ContextScale {
        self.focus.scale()
    }

    #[must_use]
    pub fn map_pane(&self) -> &MapPane {
        &self.map_pane
    }

    #[must_use]
    pub fn focal_node(&self) -> Option<&NodePin> {
        self.focal_node.as_ref()
    }

    #[must_use]
    pub fn neighbors(&self) -> &[NeighborSlot] {
        &self.neighbors
    }

    #[must_use]
    pub fn trail(&self) -> &[NeighborSlot] {
        &self.trail
    }

    #[must_use]
    pub fn callgraph(&self) -> Option<&CallSlice> {
        self.callgraph.as_ref()
    }

    #[must_use]
    pub fn exports(&self) -> &[EnrichedBinding] {
        &self.exports
    }

    #[must_use]
    pub fn body(&self) -> Option<&BodySlice> {
        self.body.as_ref()
    }

    #[must_use]
    pub fn token_cost(&self) -> usize {
        self.token_cost
    }

    pub(crate) fn with_body(mut self, focus: Location, body: BodySlice) -> Self {
        self.focus = focus;
        self.body = Some(body);
        self.token_cost = cost::estimate(
            &self.focal_node,
            &self.neighbors,
            &self.trail,
            &self.map_pane,
            self.body.as_ref(),
            self.callgraph.as_ref(),
            &self.exports,
        );
        self
    }

    pub(crate) fn with_trail(self, trail: Vec<NeighborSlot>) -> Self {
        self.with_filtered_trail(trail, None)
    }

    /// [`Self::with_trail`], with the rows that the role filter removed (on-point slice 5b).
    pub(crate) fn with_filtered_trail(
        mut self,
        trail: Vec<NeighborSlot>,
        excluded: Option<(ExcludedByRole, &'static str)>,
    ) -> Self {
        self.trail = trail;
        self.trail_excluded = excluded;
        self.trail_frontier = Vec::new();
        self.token_cost = cost::estimate(
            &self.focal_node,
            &self.neighbors,
            &self.trail,
            &self.map_pane,
            self.body.as_ref(),
            self.callgraph.as_ref(),
            &self.exports,
        );
        self
    }

    /// Attach a climbed multi-hop `callers` trail together with its role exclusions and expanded
    /// frontier nodes (`6A-2`).
    pub(crate) fn with_climbed_trail(
        mut self,
        trail: Vec<NeighborSlot>,
        excluded: Option<(ExcludedByRole, &'static str)>,
        frontier: Vec<NodeId>,
    ) -> Self {
        self.trail = trail;
        self.trail_excluded = excluded;
        self.trail_frontier = frontier;
        self.token_cost = cost::estimate(
            &self.focal_node,
            &self.neighbors,
            &self.trail,
            &self.map_pane,
            self.body.as_ref(),
            self.callgraph.as_ref(),
            &self.exports,
        );
        self
    }

    pub(crate) fn base_tokens_without_callgraph(&self) -> usize {
        cost::estimate(
            &self.focal_node,
            &self.neighbors,
            &self.trail,
            &self.map_pane,
            self.body.as_ref(),
            None,
            &self.exports,
        )
    }

    pub(crate) fn with_callgraph(mut self, callgraph: CallSlice) -> Self {
        self.callgraph = Some(callgraph);
        self.token_cost = cost::estimate(
            &self.focal_node,
            &self.neighbors,
            &self.trail,
            &self.map_pane,
            self.body.as_ref(),
            self.callgraph.as_ref(),
            &self.exports,
        );
        self
    }

    /// Filter attached callers/callees by Cargo target kind before render caps
    /// (RW-17). Empty allow-lists leave that side unfiltered.
    #[must_use]
    pub fn filter_callgraph_target_kinds(
        mut self,
        caller_kinds: Option<&BTreeSet<String>>,
        callee_kinds: Option<&BTreeSet<String>>,
    ) -> Self {
        if caller_kinds.is_none() && callee_kinds.is_none() {
            return self;
        }
        if let Some(callgraph) = self.callgraph.as_mut() {
            callgraph.apply_target_kind_filters(caller_kinds, callee_kinds);
            self.token_cost = cost::estimate(
                &self.focal_node,
                &self.neighbors,
                &self.trail,
                &self.map_pane,
                self.body.as_ref(),
                self.callgraph.as_ref(),
                &self.exports,
            );
        }
        self
    }
}

/// On-point slice 4b (proposal 10, change 3): the path and byte length of an out-of-line module's
/// own source file (`x.rs` of `mod x;`). `None` for an inline module and a crate root (their node
/// is where they are written), for any other node, and for a module file with no source fact.
pub(crate) fn module_own_file(
    txn: &GraphReadTxn<'_>,
    workspace_hash: &str,
    node: &Node,
) -> Result<Option<(String, u32)>, ViewError> {
    if node.kind != NodeKind::Module {
        return Ok(None);
    }
    let Some(own) = node.module_source_file.as_deref() else {
        return Ok(None);
    };
    if node.file.as_deref() == Some(own) {
        return Ok(None);
    }
    let id = rmc_graph_model::SourceFileId::from_components(&[workspace_hash, "source-file", own]);
    Ok(txn
        .source_file(id)?
        .filter(|fact| !fact.is_virtual())
        .map(|fact| (own.to_owned(), fact.byte_len)))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodePin {
    id: NodeId,
    qualified_name: String,
    display_name: String,
    kind: NodeKind,
    item_kind: Option<ItemKind>,
    file: Option<String>,
    span: Option<Span>,
    visibility: Option<Visibility>,
    signature: Option<String>,
    attributes: Vec<String>,
    /// An out-of-line module: the file and span of its `mod` item (its `file` and `span` are its
    /// own file).
    #[serde(skip_serializing_if = "Option::is_none")]
    declared_at: Option<(String, Span)>,
}

impl NodePin {
    pub(crate) fn from_node(
        id: NodeId,
        node: Node,
        signature: Option<String>,
        attributes: Vec<String>,
    ) -> Self {
        Self {
            id,
            qualified_name: node.qualified_name,
            display_name: node.display_name,
            kind: node.kind,
            item_kind: node.item_kind,
            file: node.file,
            span: node.span.map(|(start, end)| Span::new(start, end)),
            visibility: node.visibility.as_deref().map(Visibility::parse),
            signature,
            attributes,
            declared_at: None,
        }
    }

    /// On-point slice 4b (proposal 10, change 3; `09 I-9`, `11 I-6`): an out-of-line module
    /// (`mod x;`) is its own file `x.rs`, the whole of it, `len` bytes. The pin keeps its `mod`
    /// item as [`Self::declared_at`].
    #[must_use]
    pub(crate) fn with_module_file(mut self, file: String, len: u32) -> Self {
        self.declared_at = self.file.take().zip(self.span.take());
        self.file = Some(file);
        self.span = Some(Span::new(0, len));
        self
    }

    /// The file and span of the `mod` item of an out-of-line module; `None` for any other node.
    #[must_use]
    pub fn declared_at(&self) -> Option<(&str, Span)> {
        self.declared_at
            .as_ref()
            .map(|(file, span)| (file.as_str(), *span))
    }

    #[must_use]
    pub fn id(&self) -> NodeId {
        self.id
    }

    #[must_use]
    pub fn qualified_name(&self) -> &str {
        &self.qualified_name
    }

    #[must_use]
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    #[must_use]
    pub fn kind(&self) -> NodeKind {
        self.kind
    }

    #[must_use]
    pub fn item_kind(&self) -> Option<ItemKind> {
        self.item_kind
    }

    #[must_use]
    pub fn file(&self) -> Option<&str> {
        self.file.as_deref()
    }

    #[must_use]
    pub fn span(&self) -> Option<Span> {
        self.span
    }

    #[must_use]
    pub fn signature(&self) -> Option<&str> {
        self.signature.as_deref()
    }

    #[must_use]
    pub fn attributes(&self) -> &[String] {
        &self.attributes
    }

    #[must_use]
    pub fn visibility(&self) -> Option<Visibility> {
        self.visibility.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MapPane {
    crates: Vec<CratePin>,
    modules: Vec<ModulePin>,
    clusters: Vec<ClusterPin>,
    current_path: Vec<NodeId>,
    /// Effective crate target kinds reflected by `crates` (default `lib`, `bin`; adds `unknown`
    /// only when an unclassified crate is present).
    target_kinds: Vec<String>,
    /// The crates of the focus's edge neighbourhood that the target-kind filter left out
    /// (on-point slice 1, proposal 7.6.3).
    crates_hidden_by_target_kind: usize,
    /// The crates left out by the pin cap ([`MAP_CRATE_PIN_LIMIT`]).
    crates_over_cap: usize,
}

impl MapPane {
    #[must_use]
    pub fn crates(&self) -> &[CratePin] {
        &self.crates
    }

    /// Effective crate target kinds reflected by `crates`.
    #[must_use]
    pub fn target_kinds(&self) -> &[String] {
        &self.target_kinds
    }

    /// The crates of the edge neighbourhood that the target-kind filter left out.
    #[must_use]
    pub fn crates_hidden_by_target_kind(&self) -> usize {
        self.crates_hidden_by_target_kind
    }

    /// The crates that the pin cap of the pane left out.
    #[must_use]
    pub fn crates_over_cap(&self) -> usize {
        self.crates_over_cap
    }

    #[must_use]
    pub fn modules(&self) -> &[ModulePin] {
        &self.modules
    }

    #[must_use]
    pub fn clusters(&self) -> &[ClusterPin] {
        &self.clusters
    }

    #[must_use]
    pub fn current_path(&self) -> &[NodeId] {
        &self.current_path
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CratePin {
    id: NodeId,
    name: String,
    efferent: u32,
    afferent: u32,
}

impl CratePin {
    #[must_use]
    pub fn id(&self) -> NodeId {
        self.id
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn efferent(&self) -> u32 {
        self.efferent
    }

    #[must_use]
    pub fn afferent(&self) -> u32 {
        self.afferent
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModulePin {
    id: NodeId,
    qualified_name: String,
    display_name: String,
    depth: u8,
    child_count: u32,
}

impl ModulePin {
    #[must_use]
    pub fn id(&self) -> NodeId {
        self.id
    }

    #[must_use]
    pub fn qualified_name(&self) -> &str {
        &self.qualified_name
    }

    #[must_use]
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    #[must_use]
    pub fn depth(&self) -> u8 {
        self.depth
    }

    #[must_use]
    pub fn child_count(&self) -> u32 {
        self.child_count
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NeighborKind {
    Sibling,
    Parent,
    Child,
    Caller,
    Callee,
    Import,
    Reexport,
    EnumVariant,
    FileItem,
    Cluster,
    Reference,
    Importer,
    Dependency,
    /// On-point slice 6b (proposal 12, richer answers; defect `09 I-3`): a field of a struct or
    /// union focus, read from its source (the graph has no field nodes).
    Field,
    /// On-point slice 6b (proposal 12, richer answers): an `impl` of a trait focus, from the
    /// graph's trait implementation sets of the trait's members.
    Implementor,
    /// Track 6 (`11 I-11`): a trait-impl member whose proven nominal self type is this type focus,
    /// read from the schema-44 `TRAIT_IMPL_MEMBERS_BY_SELF_TYPE` side table.
    TraitImplMember,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NeighborSlot {
    label: String,
    loc: Location,
    kind: NeighborKind,
    item_kind: Option<ItemKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<ReexportSite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_site: Option<CallSiteRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference_site: Option<ReferenceSite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_summary: Option<UsageSummaryDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding: Option<EnrichedBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dependency: Option<ModuleDependencyDetail>,
}

/// Non-import reference site attached to a `TrailKind::References` trail row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReferenceSite {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<[u32; 2]>,
    pub category: String,
    pub reference_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumer_module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumer_function: Option<String>,
}

/// Per-module usage rollup attached to a grouped `TrailKind::References` trail row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageSummaryDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumer_crate: Option<String>,
    pub total_count: usize,
    pub category_breakdown: BTreeMap<String, usize>,
}

/// Module dependency and import details attached to a `TrailKind::Dependencies` trail row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModuleDependencyDetail {
    pub target_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_crate: Option<String>,
    pub import_count: usize,
    pub usage_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<ModuleDependencySymbol>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub imports: Vec<EnrichedBinding>,
    #[serde(skip_serializing_if = "is_false")]
    pub self_module: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The call site of a callers or callees trail row: the file and the byte span of the call, so that
/// two rows with the same label (two calls of one function) can be told apart. Climbed multi-hop
/// `callers` rows (`hop >= 2`) also carry the intermediate `callee` qualified name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallSiteRef {
    file: String,
    span: [u32; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    callee: Option<String>,
}

impl CallSiteRef {
    pub(crate) fn new(file: String, start: u32, end: u32) -> Self {
        Self {
            file,
            span: [start, end],
            callee: None,
        }
    }

    pub(crate) fn with_callee(mut self, callee: String) -> Self {
        self.callee = Some(callee);
        self
    }

    #[must_use]
    pub fn file(&self) -> &str {
        &self.file
    }

    /// The byte span `[start, end]` of the call in `file`.
    #[must_use]
    pub fn span(&self) -> [u32; 2] {
        self.span
    }

    /// The intermediate callee qualified name on climbed multi-hop `callers` rows (`hop >= 2`),
    /// or `None` on hop 1.
    #[must_use]
    pub fn callee(&self) -> Option<&str> {
        self.callee.as_deref()
    }
}

/// The `pub use` of one re-export step: the source file of the re-exporting module, the line of
/// the re-exported name, and the `use` path as written (`domain::SessionId`, `a::X as Y`, `a::*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReexportSite {
    file: String,
    line: u32,
    use_path: String,
}

impl ReexportSite {
    pub(crate) fn new(file: String, line: u32, use_path: String) -> Self {
        Self {
            file,
            line,
            use_path,
        }
    }

    #[must_use]
    pub fn file(&self) -> &str {
        &self.file
    }

    #[must_use]
    pub fn line(&self) -> u32 {
        self.line
    }

    #[must_use]
    pub fn use_path(&self) -> &str {
        &self.use_path
    }
}

impl NeighborSlot {
    pub(crate) fn new(
        label: impl Into<String>,
        loc: Location,
        kind: NeighborKind,
        item_kind: Option<ItemKind>,
    ) -> Self {
        Self {
            label: label.into(),
            loc,
            kind,
            item_kind,
            site: None,
            call_site: None,
            reference_site: None,
            usage_summary: None,
            binding: None,
            dependency: None,
        }
    }

    pub(crate) fn with_site(mut self, site: Option<ReexportSite>) -> Self {
        self.site = site;
        self
    }

    pub(crate) fn with_call_site(mut self, call_site: CallSiteRef) -> Self {
        self.call_site = Some(call_site);
        self
    }

    pub(crate) fn with_reference_site(mut self, reference_site: ReferenceSite) -> Self {
        self.reference_site = Some(reference_site);
        self
    }

    pub(crate) fn with_usage_summary(mut self, usage_summary: UsageSummaryDetail) -> Self {
        self.usage_summary = Some(usage_summary);
        self
    }

    pub(crate) fn with_binding(mut self, binding: EnrichedBinding) -> Self {
        self.binding = Some(binding);
        self
    }

    pub(crate) fn with_dependency(mut self, dependency: ModuleDependencyDetail) -> Self {
        self.dependency = Some(dependency);
        self
    }

    /// The call of a callers or callees trail row.
    #[must_use]
    pub fn call_site(&self) -> Option<&CallSiteRef> {
        self.call_site.as_ref()
    }

    /// The non-import reference site of a `references` trail row.
    #[must_use]
    pub fn reference_site(&self) -> Option<&ReferenceSite> {
        self.reference_site.as_ref()
    }

    /// The per-module usage summary of a grouped `references` trail row.
    #[must_use]
    pub fn usage_summary(&self) -> Option<&UsageSummaryDetail> {
        self.usage_summary.as_ref()
    }

    /// The enriched import binding of an `importers` trail row.
    #[must_use]
    pub fn binding(&self) -> Option<&EnrichedBinding> {
        self.binding.as_ref()
    }

    /// The module dependency detail of a `dependencies` trail row.
    #[must_use]
    pub fn dependency(&self) -> Option<&ModuleDependencyDetail> {
        self.dependency.as_ref()
    }

    /// The `pub use` of a re-export step, when the source could be read.
    #[must_use]
    pub fn site(&self) -> Option<&ReexportSite> {
        self.site.as_ref()
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn loc(&self) -> &Location {
        &self.loc
    }

    #[must_use]
    pub fn kind(&self) -> NeighborKind {
        self.kind
    }

    #[must_use]
    pub fn item_kind(&self) -> Option<ItemKind> {
        self.item_kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallSlice {
    callers: Vec<EnrichedCallSite>,
    callees: Vec<EnrichedCallSite>,
    callers_tree: Option<CallGraphNode>,
    callees_tree: Option<CallGraphNode>,
    depth: u32,
    /// The role filter of the callers list, and the callers that it removed, by role.
    role_filter: RoleFilter,
    excluded_callers: ExcludedByRole,
    /// On-point slice 3a: the caller target kinds of each caller row whose copies are in more than
    /// one kind (a call in a library is compiled in the library and in its cargo-test copy). A row
    /// that is not here has the one kind of its `caller_target_kind`.
    #[serde(skip)]
    caller_kinds: std::collections::HashMap<crate::copies::CallRowKey, Vec<String>>,
}

impl CallSlice {
    pub(crate) fn new(
        callers: Vec<EnrichedCallSite>,
        callees: Vec<EnrichedCallSite>,
        callers_tree: Option<CallGraphNode>,
        callees_tree: Option<CallGraphNode>,
        depth: u32,
    ) -> Self {
        Self {
            callers,
            callees,
            callers_tree,
            callees_tree,
            depth,
            role_filter: RoleFilter::ALL,
            excluded_callers: ExcludedByRole::default(),
            caller_kinds: std::collections::HashMap::new(),
        }
    }

    /// The same slice with the caller target kinds of the rows whose copies are in more than one
    /// kind (on-point slice 3a).
    #[must_use]
    pub(crate) fn with_caller_kinds(
        mut self,
        caller_kinds: std::collections::HashMap<crate::copies::CallRowKey, Vec<String>>,
    ) -> Self {
        self.caller_kinds = caller_kinds;
        self
    }

    /// The caller target kinds of `row`, a row of [`Self::callers`], when its copies are in more
    /// than one kind (sorted); empty when the row has the one kind of its `caller_target_kind`.
    #[must_use]
    pub fn caller_target_kinds(&self, row: &EnrichedCallSite) -> &[String] {
        self.caller_kinds
            .get(&crate::copies::call_row_key(row))
            .map_or(&[], Vec::as_slice)
    }

    /// The home target kinds of `row`, a row of [`Self::callers`] (on-point slice 3b): the kinds
    /// of the production copies of its site, or `test` when the caller exists only in test builds.
    /// The `caller_target_kinds` filter matches these; the row still shows every kind.
    #[must_use]
    pub fn caller_home_kinds(&self, row: &EnrichedCallSite) -> Vec<String> {
        match self.caller_kinds.get(&crate::copies::call_row_key(row)) {
            Some(kinds) => crate::copies::home_kinds(kinds),
            None => vec![
                row.caller_target_kind
                    .as_deref()
                    .unwrap_or("unknown")
                    .to_ascii_lowercase(),
            ],
        }
    }

    /// The same slice with the role filter that chose its callers and the callers that the filter
    /// removed.
    #[must_use]
    pub(crate) fn with_role_filter(
        mut self,
        role_filter: RoleFilter,
        excluded_callers: ExcludedByRole,
    ) -> Self {
        self.role_filter = role_filter;
        self.excluded_callers = excluded_callers;
        self
    }

    #[must_use]
    pub fn role_filter(&self) -> RoleFilter {
        self.role_filter
    }

    /// The caller sites that the role filter removed, by the role of the code that holds them.
    #[must_use]
    pub fn excluded_callers(&self) -> ExcludedByRole {
        self.excluded_callers
    }

    #[must_use]
    pub fn callers(&self) -> &[EnrichedCallSite] {
        &self.callers
    }

    #[must_use]
    pub fn callees(&self) -> &[EnrichedCallSite] {
        &self.callees
    }

    #[must_use]
    pub fn callers_tree(&self) -> Option<&CallGraphNode> {
        self.callers_tree.as_ref()
    }

    #[must_use]
    pub fn callees_tree(&self) -> Option<&CallGraphNode> {
        self.callees_tree.as_ref()
    }

    #[must_use]
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// Drop call sites whose caller/callee target kinds fall outside the
    /// optional allow-lists. Used by observe before callsite caps (RW-17).
    ///
    /// `caller_kinds` filters only the callers list (by the kind of each caller), and
    /// `callee_kinds` only the callees list (by the kind of each callee). The other side of each
    /// row is the focus itself, so a filter on it would remove the whole list (output-9 step 4).
    ///
    /// On-point slice 3b: a caller row stands for every copy of its site, and it matches when one
    /// of its home kinds ([`Self::caller_home_kinds`]) is allowed: the kinds of its production
    /// copies, or `test` for a caller that exists only in test builds. So `["test"]` selects test
    /// code only and `["lib"]` library code only. (Slice 3a matched any kind of the union, so
    /// `["test"]` kept every library caller through its cargo-test copy.)
    pub fn apply_target_kind_filters(
        &mut self,
        caller_kinds: Option<&BTreeSet<String>>,
        callee_kinds: Option<&BTreeSet<String>>,
    ) {
        if let Some(allowed) = caller_kinds {
            let home: Vec<bool> = self
                .callers
                .iter()
                .map(|row| {
                    self.caller_home_kinds(row)
                        .iter()
                        .any(|kind| allowed.contains(kind))
                })
                .collect();
            let mut keep = home.into_iter();
            self.callers.retain(|_| keep.next().unwrap_or(false));
        }
        if callee_kinds.is_some() {
            self.callees = filter_call_sites_by_target_kinds(
                std::mem::take(&mut self.callees),
                None,
                callee_kinds,
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BodySlice {
    file: String,
    bytes: Span,
    line_start: u32,
    line_end: u32,
    text: String,
}

impl BodySlice {
    pub(crate) fn new(
        file: String,
        bytes: Span,
        line_start: u32,
        line_end: u32,
        text: String,
    ) -> Self {
        Self {
            file,
            bytes,
            line_start,
            line_end,
            text,
        }
    }

    #[must_use]
    pub fn file(&self) -> &str {
        &self.file
    }

    #[must_use]
    pub fn bytes(&self) -> Span {
        self.bytes
    }

    #[must_use]
    pub fn line_start(&self) -> u32 {
        self.line_start
    }

    #[must_use]
    pub fn line_end(&self) -> u32 {
        self.line_end
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

pub(crate) fn child_ids(txn: &GraphReadTxn<'_>, parent: NodeId) -> Result<Vec<NodeId>, ViewError> {
    let mut out = txn.children(parent)?.collect::<Result<Vec<_>, _>>()?;
    out.sort();
    Ok(out)
}

fn digest_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn cluster_id_to_hex(id: &[u8; 16]) -> String {
    let mut out = String::with_capacity(id.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in id {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
#[path = "../tests/context_tests.rs"]
mod tests;
