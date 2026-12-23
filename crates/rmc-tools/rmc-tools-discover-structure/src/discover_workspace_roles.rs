//! Role-aware workspace aggregates: one row for each crate, production code by default.
//!
//! The graph has one compilation for each Cargo target and one more for its `cfg(test)` copy.
//! Both hold the same source, so an aggregate that counts compilations reports every crate two
//! times and counts every shared source site two times. Here:
//! - a crate is a base compilation (a `lib`, `bin`, build script, integration test, example, or
//!   bench) with its `cfg(test)` copy merged in;
//! - a reference site (a usage, or an import binding) counts one time, also when the base and the
//!   copy both hold it;
//! - an item counts one time for each crate that compiles it (its copies are one item);
//! - the role filter (`include_tests`, `include_examples`) admits code by role, as in search, and
//!   every removed site, item, finding, or crate is counted in an `excluded_by_role` block. Code
//!   whose role is unknown always stays, marked `unknown`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use rmc_graph_model::labels::{binding_kind_label, item_kind_display_label, node_kind_label};
use rmc_graph_model::{BindingKind, ItemKind, Node, NodeId, NodeKind};
use rmc_graph_query::declaration_completeness::DeclarationScope;
use rmc_graph_query::model::{
    CrateDeadPub, CrateEdge, CrateMetric, DeadPubFinding, EdgeSymbol, WorkspaceStats,
};
use rmc_graph_query::prelude::SnapshotModulesExt;
use rmc_graph_roles::{
    CodeRole, CrossCrateSite, CrossCrateSiteKind, ExcludedByRole, RoleFilter, RoleMap,
};
use rmc_graph_store::{OpenedSnapshot, is_synthetic_extern_prelude};
use rmc_workspace_fs::RootIdentity;
use serde::Serialize;

use crate::discover::DiscoverDiagnostic;
use crate::discover::declarations::{DeclarationCheck, ScopeCompilation, compilations_label};
use crate::params::CrateTargetKind;

/// One crate of a role-aware aggregate: a base compilation and its `cfg(test)` copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleCrate {
    /// The base compilation (crate node).
    pub id: NodeId,
    pub name: String,
    pub target_kind: CrateTargetKind,
    /// The role of the code that only this crate's own target holds: `production` for a `lib`,
    /// `bin`, or build script, `test_support` for a support library, `test` for an integration
    /// test, `example_bench` for an example or a bench, `unknown` otherwise.
    pub role: CodeRole,
    /// The workspace-relative package directory, when the target root follows the Cargo layout.
    pub package_dir: Option<String>,
}

impl RoleCrate {
    /// The crate name, with its target kind when it is not a library: `it (test)`.
    pub fn label(&self) -> String {
        if self.target_kind == CrateTargetKind::Lib {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.target_kind)
        }
    }
}

/// The snapshot facts that every role-aware aggregate reads: the nodes, the role map, and the
/// crates.
pub struct RoleContext {
    pub roles: Arc<RoleMap>,
    pub nodes: BTreeMap<NodeId, Node>,
    /// The crates by base compilation.
    pub crates: BTreeMap<NodeId, RoleCrate>,
    /// The number of `cfg(test)` copies that were merged into their base crate.
    pub test_copies: usize,
}

impl RoleContext {
    pub fn new(snap: &OpenedSnapshot) -> Result<Self> {
        let roles = RoleMap::for_snapshot(snap)?;
        Self::new_with_roles(snap, roles)
    }

    fn new_with_roles(snap: &OpenedSnapshot, roles: Arc<RoleMap>) -> Result<Self> {
        let rtxn = snap.read_txn()?;
        let nodes = rtxn.nodes()?.collect::<Result<BTreeMap<NodeId, Node>>>()?;
        let mut crates = BTreeMap::new();
        let mut test_copies = 0;
        for (id, node) in &nodes {
            if node.kind != NodeKind::Crate {
                continue;
            }
            let Some(compilation) = roles.compilation(*id) else {
                // Not classified: its own crate, of unknown role.
                crates.insert(*id, unknown_crate(*id, node));
                continue;
            };
            if compilation.base != *id {
                test_copies += 1;
                continue;
            }
            crates.insert(
                *id,
                RoleCrate {
                    id: *id,
                    name: node.qualified_name.clone(),
                    target_kind: CrateTargetKind::from_graph_kind(
                        node.crate_target_kind.as_deref(),
                    ),
                    role: compilation.role,
                    package_dir: compilation.package_dir.clone(),
                },
            );
        }
        Ok(Self {
            roles,
            nodes,
            crates,
            test_copies,
        })
    }

    /// The crate whose row the compilation `crate_id` joins.
    pub fn base(&self, crate_id: NodeId) -> NodeId {
        self.roles.base_compilation(crate_id)
    }

    /// The role of the node `id` of the crate `krate` when `filter` admits both; `None` when it
    /// removes one of them.
    fn admitted_role(
        &self,
        filter: RoleFilter,
        admitted: &HashSet<NodeId>,
        krate: NodeId,
        id: NodeId,
    ) -> Option<CodeRole> {
        let role = self.roles.role_of_node(id);
        (admitted.contains(&krate) && filter.admits(role)).then_some(role)
    }

    /// The role that a removed node counts under: its own role when the filter removes it, else
    /// the role of its removed crate.
    fn removed_role(&self, filter: RoleFilter, krate: NodeId, id: NodeId) -> CodeRole {
        let role = self.roles.role_of_node(id);
        if filter.admits(role) {
            self.crates
                .get(&krate)
                .map_or(CodeRole::Unknown, |krate| krate.role)
        } else {
            role
        }
    }

    /// The crates that `filter` admits, and the crates that it removes, by role.
    pub fn admitted_crates(&self, filter: RoleFilter) -> (Vec<&RoleCrate>, ExcludedByRole) {
        self.admitted_crates_in(filter, &AggregateScope::default())
    }

    /// The crates of `scope` that `filter` admits, and the crates of `scope` that it removes.
    pub fn admitted_crates_in(
        &self,
        filter: RoleFilter,
        scope: &AggregateScope,
    ) -> (Vec<&RoleCrate>, ExcludedByRole) {
        let mut excluded = ExcludedByRole::default();
        let mut admitted = Vec::new();
        for krate in self.crates.values() {
            if !scope.admits_crate(krate) {
                continue;
            }
            if filter.admits(krate.role) {
                admitted.push(krate);
            } else {
                excluded.record(krate.role);
            }
        }
        (admitted, excluded)
    }

    /// Sorted labels of the crate targets in `scope` that `filter` removes.
    #[must_use]
    pub fn excluded_crate_labels(&self, filter: RoleFilter, scope: &AggregateScope) -> Vec<String> {
        let mut labels: Vec<String> = self
            .crates
            .values()
            .filter(|krate| scope.admits_crate(krate) && !filter.admits(krate.role))
            .map(RoleCrate::label)
            .collect();
        labels.sort();
        labels
    }

    /// A node of the crate `krate` (a base compilation) with the qualified name `qualified_name`
    /// is in `scope`.
    fn in_scope(&self, scope: &AggregateScope, krate: NodeId, qualified_name: &str) -> bool {
        !scope.is_scoped()
            || (self
                .crates
                .get(&krate)
                .is_some_and(|krate| scope.admits_crate(krate))
                && scope.admits_path(qualified_name))
    }
}

/// The request scope of a role-aware aggregate (`structural_summary`): a crate (every target with
/// that crate name) and a module path. The default scope is the whole workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AggregateScope {
    pub crate_name: Option<String>,
    pub module: Option<String>,
    pub crate_names: Option<BTreeSet<String>>,
}

impl AggregateScope {
    pub fn new(crate_name: Option<&str>, module: Option<&str>) -> Self {
        Self {
            crate_name: crate_name.map(str::to_string),
            module: module.map(str::to_string),
            crate_names: None,
        }
    }

    /// Multi-crate incident-edge scope (`consumer ∈ crate_names || producer ∈ crate_names`).
    pub fn with_crates(crate_names: impl IntoIterator<Item = String>) -> Self {
        Self {
            crate_name: None,
            module: None,
            crate_names: Some(crate_names.into_iter().collect()),
        }
    }

    /// The scope has a crate, a crate set, or a module.
    pub fn is_scoped(&self) -> bool {
        self.crate_name.is_some() || self.crate_names.is_some() || self.module.is_some()
    }

    /// The crate is in the scope: it has the scope crate name, and the module path (whose first
    /// segment is a crate name) starts in it.
    pub fn admits_crate(&self, krate: &RoleCrate) -> bool {
        self.admits_crate_name(&krate.name)
    }

    fn admits_crate_name(&self, name: &str) -> bool {
        self.crate_name
            .as_deref()
            .is_none_or(|crate_name| name == crate_name)
            && self
                .crate_names
                .as_ref()
                .is_none_or(|names| names.contains(name))
            && self
                .module
                .as_deref()
                .is_none_or(|module| module.split("::").next() == Some(name))
    }

    /// The qualified name is the scope module or a path inside it. Every name is in a scope with
    /// no module.
    pub fn admits_path(&self, qualified_name: &str) -> bool {
        self.module.as_deref().is_none_or(|module| {
            qualified_name == module
                || qualified_name
                    .strip_prefix(module)
                    .is_some_and(|rest| rest.starts_with("::"))
        })
    }
}

fn unknown_crate(id: NodeId, node: &Node) -> RoleCrate {
    RoleCrate {
        id,
        name: node.qualified_name.clone(),
        target_kind: CrateTargetKind::from_graph_kind(node.crate_target_kind.as_deref()),
        role: CodeRole::Unknown,
        package_dir: None,
    }
}

// ----- crate edges -----

/// One consumer → producer edge between two crates, over the reference sites that the role
/// filter admits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEdge {
    pub consumer: RoleCrate,
    pub producer: RoleCrate,
    /// The counts and symbols, with the crate names.
    pub edge: CrateEdge,
    /// The admitted reference sites of the edge, by role.
    pub refs_by_role: BTreeMap<CodeRole, usize>,
}

impl RoleEdge {
    pub fn unknown_refs(&self) -> usize {
        self.refs_by_role
            .get(&CodeRole::Unknown)
            .copied()
            .unwrap_or(0)
    }
}

/// The crate edges of a snapshot under one role filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleEdges {
    pub edges: Vec<RoleEdge>,
    /// The cross-crate reference sites (usages and imports) that the role filter removed.
    pub excluded_by_role: ExcludedByRole,
    /// The admitted reference sites whose role is unknown.
    pub unknown_role_refs: usize,
}

impl RoleContext {
    /// The crate edges under `filter`. A site counts for the crate pair of its compilations'
    /// bases; a site inside one crate (a target and its own `cfg(test)` copy) is no edge.
    pub fn edges(&self, snap: &OpenedSnapshot, filter: RoleFilter) -> Result<RoleEdges> {
        self.edges_in(snap, filter, &AggregateScope::default())
    }

    /// The crate edges under `filter` over the reference sites of `scope`: a site whose consumer
    /// side (its crate, and the module that holds it) or whose producer side (its crate, and the
    /// target item) is in the scope. The removed-by-role counts count only the sites of the scope.
    pub fn edges_in(
        &self,
        snap: &OpenedSnapshot,
        filter: RoleFilter,
        scope: &AggregateScope,
    ) -> Result<RoleEdges> {
        let sites = self.roles.cross_crate_sites(
            snap,
            &self.nodes,
            |consumer, consumer_module, producer, target| {
                self.site_in_scope(scope, consumer, consumer_module, producer, target)
            },
        )?;
        let direct_cargo_pairs = if scope.module.is_some() {
            self.direct_cargo_pairs(snap, filter, &sites)?
        } else {
            HashSet::new()
        };
        Ok(self
            .merge_sites_with_pair_counts(sites, filter, scope.module.is_none(), direct_cargo_pairs)
            .0)
    }

    /// Direct `Cargo.toml` dependency pairs for admitted non-prelude `sites`,
    /// collected from owning-crate synthetic extern-prelude bindings before module filtering.
    fn direct_cargo_pairs(
        &self,
        snap: &OpenedSnapshot,
        filter: RoleFilter,
        sites: &[CrossCrateSite],
    ) -> Result<HashSet<(NodeId, NodeId)>> {
        let needed: HashSet<(NodeId, NodeId)> = sites
            .iter()
            .filter(|s| {
                !matches!(s.kind, CrossCrateSiteKind::ManifestPrelude) && filter.admits(s.role)
            })
            .map(|s| (s.consumer, s.producer))
            .collect();
        if needed.is_empty() {
            return Ok(HashSet::new());
        }
        let rtxn = snap.read_txn()?;
        let mut preludes: HashMap<(NodeId, NodeId, NodeId), BTreeSet<NodeId>> = HashMap::new();
        for row in rtxn.bindings()? {
            let (binding_id, binding) = row?;
            if binding.kind != BindingKind::ExternCrateImport {
                continue;
            }
            let (Some(from), Some(target)) = (
                self.nodes.get(&binding.from_module),
                self.nodes.get(&binding.target),
            ) else {
                continue;
            };
            let (Some(comp), Some(prod_comp)) = (from.crate_id, target.crate_id) else {
                continue;
            };
            let pair = (self.base(comp), self.base(prod_comp));
            if needed.contains(&pair)
                && is_synthetic_extern_prelude(&rtxn, binding_id, &binding, from.parent_id)?
            {
                let module = self.roles.representative(binding.from_module);
                preludes
                    .entry((pair.0, pair.1, module))
                    .or_default()
                    .insert(comp);
            }
        }
        Ok(preludes
            .into_iter()
            .filter_map(|((consumer, producer, module), copies)| {
                let role = self
                    .roles
                    .site_role(self.roles.role_of_node(module), copies, || false);
                filter.admits(role).then_some((consumer, producer))
            })
            .collect())
    }

    /// A reference site is in `scope` when its consumer crate and the module that holds it, or its
    /// producer crate and its target, are in the scope.
    fn site_in_scope(
        &self,
        scope: &AggregateScope,
        consumer: NodeId,
        consumer_module: NodeId,
        producer: NodeId,
        target: NodeId,
    ) -> bool {
        if !scope.is_scoped() {
            return true;
        }
        if let Some(crate_names) = scope.crate_names.as_ref() {
            let matches = |krate: NodeId| {
                self.crates
                    .get(&krate)
                    .is_some_and(|k| crate_names.contains(&k.name))
            };
            return matches(consumer) || matches(producer);
        }
        let side = |krate: NodeId, node: NodeId| {
            self.nodes
                .get(&node)
                .is_some_and(|node| self.in_scope(scope, krate, &node.qualified_name))
        };
        side(consumer, consumer_module) || side(producer, target)
    }

    /// Sum admitted sites into crate edges and record per-`(consumer, producer)` excluded/unknown
    /// totals so crate-scoped callers can slice the cached unscoped edges in `O(edges)`.
    #[allow(clippy::type_complexity)]
    fn merge_sites_with_pair_counts(
        &self,
        sites: Vec<CrossCrateSite>,
        filter: RoleFilter,
        synthesize_manifest_only: bool,
        mut direct_cargo_pairs: HashSet<(NodeId, NodeId)>,
    ) -> (
        RoleEdges,
        BTreeMap<(NodeId, NodeId), ExcludedByRole>,
        BTreeMap<(NodeId, NodeId), usize>,
    ) {
        let mut out = RoleEdges::default();
        let mut per_pair_excluded: BTreeMap<(NodeId, NodeId), ExcludedByRole> = BTreeMap::new();
        let mut per_pair_unknown: BTreeMap<(NodeId, NodeId), usize> = BTreeMap::new();
        // (consumer, producer) → (target → (binding kind, imports, usages), sites by role)
        type Symbols = BTreeMap<NodeId, (Option<BindingKind>, usize, usize)>;
        let mut per_edge: BTreeMap<(NodeId, NodeId), (Symbols, BTreeMap<CodeRole, usize>)> =
            BTreeMap::new();
        for site in sites {
            let import_kind = match site.kind {
                CrossCrateSiteKind::ManifestPrelude => {
                    if filter.admits(site.role) {
                        direct_cargo_pairs.insert((site.consumer, site.producer));
                        if synthesize_manifest_only {
                            per_edge.entry((site.consumer, site.producer)).or_default();
                        }
                    }
                    continue;
                }
                CrossCrateSiteKind::Import(kind) => Some(kind),
                CrossCrateSiteKind::Usage => None,
            };
            if !filter.admits(site.role) {
                out.excluded_by_role.record(site.role);
                if !matches!(site.role, CodeRole::Production | CodeRole::Unknown) {
                    per_pair_excluded
                        .entry((site.consumer, site.producer))
                        .or_default()
                        .record(site.role);
                }
                continue;
            }
            if site.role == CodeRole::Unknown {
                out.unknown_role_refs += 1;
                *per_pair_unknown
                    .entry((site.consumer, site.producer))
                    .or_insert(0) += 1;
            }
            let (symbols, by_role) = per_edge.entry((site.consumer, site.producer)).or_default();
            *by_role.entry(site.role).or_insert(0) += 1;
            let symbol = symbols.entry(site.target).or_insert((None, 0, 0));
            if let Some(kind) = import_kind {
                symbol.1 += 1;
                if symbol.0.is_none() {
                    symbol.0 = Some(kind);
                }
            } else {
                symbol.2 += 1;
            }
        }
        for ((consumer_id, producer_id), (symbols, refs_by_role)) in per_edge {
            let (Some(consumer), Some(producer)) =
                (self.crates.get(&consumer_id), self.crates.get(&producer_id))
            else {
                continue;
            };
            let mut symbols: Vec<EdgeSymbol> = symbols
                .into_iter()
                .map(|(target, (kind, import_count, usage_count))| {
                    let node = self.nodes.get(&target);
                    EdgeSymbol {
                        target_qualified: node
                            .map(|node| node.qualified_name.clone())
                            .unwrap_or_default(),
                        target_kind: node
                            .map(|node| node_kind_label(node, item_kind_display_label))
                            .unwrap_or_default(),
                        binding_kind: kind.map(|kind| binding_kind_label(kind).to_string()),
                        import_count,
                        usage_count,
                    }
                })
                .collect();
            symbols.sort_by(|a, b| {
                (b.import_count + b.usage_count)
                    .cmp(&(a.import_count + a.usage_count))
                    .then_with(|| a.target_qualified.cmp(&b.target_qualified))
            });
            let edge = CrateEdge {
                consumer_crate: consumer.name.clone(),
                producer_crate: producer.name.clone(),
                unique_symbols: symbols.len(),
                total_refs_via_imports: symbols.iter().map(|s| s.import_count).sum(),
                total_refs_via_usages: symbols.iter().map(|s| s.usage_count).sum(),
                direct_cargo_dep: direct_cargo_pairs.contains(&(consumer_id, producer_id)),
                symbols,
            };
            out.edges.push(RoleEdge {
                consumer: consumer.clone(),
                producer: producer.clone(),
                edge,
                refs_by_role,
            });
        }
        (out, per_pair_excluded, per_pair_unknown)
    }
}

// ----- crate metrics -----

/// The dependency metrics of one crate under one role filter.
#[derive(Debug, Clone, PartialEq)]
pub struct RoleCrateMetric {
    pub krate: RoleCrate,
    /// `crate_id` is the base compilation; `item_count` counts each admitted item one time.
    pub metric: CrateMetric,
    /// The admitted modules of the crate, each module one time.
    pub module_count: u32,
}

/// The crate metrics of a snapshot under one role filter. Items and modules count one time for
/// each crate that compiles them (the copies of one item in a target and its `cfg(test)` copy are
/// one item).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoleMetrics {
    pub metrics: Vec<RoleCrateMetric>,
    /// Items that the role filter removed, also the items of removed crates.
    pub excluded_by_role: ExcludedByRole,
    /// Crates that the role filter removed.
    pub excluded_crates_by_role: ExcludedByRole,
    /// Admitted items whose role is unknown.
    pub unknown_role_items: usize,
    /// Admitted items: the sum of the rows' `item_count`.
    pub items: usize,
    /// Admitted modules.
    pub modules: usize,
}

impl RoleContext {
    /// Martin's instability and abstractness for each admitted crate, from the admitted `edges`
    /// and the admitted items. Afferent and efferent coupling count distinct crates.
    pub fn metrics(&self, filter: RoleFilter, edges: &RoleEdges) -> RoleMetrics {
        self.metrics_in(filter, edges, &AggregateScope::default())
    }

    /// The metrics of the crates of `scope`. The coupling still counts every admitted crate (pass
    /// the edges of the whole workspace); the items and the removed-by-role counts are the ones
    /// of the scope crates.
    pub fn metrics_in(
        &self,
        filter: RoleFilter,
        edges: &RoleEdges,
        scope: &AggregateScope,
    ) -> RoleMetrics {
        self.metrics_with_crate_counts(filter, edges, scope).0
    }

    #[allow(clippy::type_complexity)]
    fn metrics_with_crate_counts(
        &self,
        filter: RoleFilter,
        edges: &RoleEdges,
        scope: &AggregateScope,
    ) -> (
        RoleMetrics,
        BTreeMap<NodeId, ExcludedByRole>,
        BTreeMap<NodeId, usize>,
    ) {
        let (every_admitted, _) = self.admitted_crates(filter);
        let admitted_ids: HashSet<NodeId> = every_admitted.iter().map(|krate| krate.id).collect();
        let (admitted, excluded_crates_by_role) = self.admitted_crates_in(filter, scope);
        let mut out = RoleMetrics {
            excluded_crates_by_role,
            ..RoleMetrics::default()
        };
        let mut per_crate_excluded: BTreeMap<NodeId, ExcludedByRole> = BTreeMap::new();
        let mut per_crate_unknown: BTreeMap<NodeId, usize> = BTreeMap::new();

        let mut efferent: HashMap<NodeId, BTreeSet<NodeId>> = HashMap::new();
        let mut afferent: HashMap<NodeId, BTreeSet<NodeId>> = HashMap::new();
        for edge in &edges.edges {
            let (consumer, producer) = (edge.consumer.id, edge.producer.id);
            if !admitted_ids.contains(&consumer) || !admitted_ids.contains(&producer) {
                continue;
            }
            efferent.entry(consumer).or_default().insert(producer);
            afferent.entry(producer).or_default().insert(consumer);
        }

        // (items, traits, pub type aliases) by crate, each item one time for each crate.
        let mut counts: HashMap<NodeId, (u32, u32, u32)> = HashMap::new();
        let mut module_counts: HashMap<NodeId, u32> = HashMap::new();
        let mut seen: HashSet<(NodeId, NodeId)> = HashSet::new();
        for (id, node) in &self.nodes {
            if !matches!(node.kind, NodeKind::Item | NodeKind::Module) {
                continue;
            }
            let Some(krate) = node.crate_id.map(|compilation| self.base(compilation)) else {
                continue;
            };
            if !self.in_scope(scope, krate, &node.qualified_name) {
                continue;
            }
            if !seen.insert((krate, self.roles.representative(*id))) {
                continue;
            }
            let Some(role) = self.admitted_role(filter, &admitted_ids, krate, *id) else {
                if node.kind == NodeKind::Item {
                    let removed = self.removed_role(filter, krate, *id);
                    out.excluded_by_role.record(removed);
                    if !matches!(removed, CodeRole::Production | CodeRole::Unknown) {
                        per_crate_excluded.entry(krate).or_default().record(removed);
                    }
                }
                continue;
            };
            if node.kind == NodeKind::Module {
                out.modules += 1;
                *module_counts.entry(krate).or_insert(0) += 1;
                continue;
            }
            out.items += 1;
            if role == CodeRole::Unknown {
                out.unknown_role_items += 1;
                *per_crate_unknown.entry(krate).or_insert(0) += 1;
            }
            let entry = counts.entry(krate).or_insert((0, 0, 0));
            entry.0 += 1;
            match node.item_kind {
                Some(ItemKind::Trait) => entry.1 += 1,
                Some(ItemKind::TypeAlias) if node.visibility.as_deref() == Some("pub") => {
                    entry.2 += 1
                }
                _ => {}
            }
        }

        for krate in admitted {
            let efferent = efferent.get(&krate.id).map_or(0, BTreeSet::len) as u32;
            let afferent = afferent.get(&krate.id).map_or(0, BTreeSet::len) as u32;
            let (items, traits, aliases) = counts.get(&krate.id).copied().unwrap_or((0, 0, 0));
            let instability = if efferent + afferent == 0 {
                0.0
            } else {
                f64::from(efferent) / f64::from(efferent + afferent)
            };
            let abstractness = if items == 0 {
                0.0
            } else {
                f64::from(traits + aliases) / f64::from(items)
            };
            out.metrics.push(RoleCrateMetric {
                module_count: module_counts.get(&krate.id).copied().unwrap_or(0),
                krate: krate.clone(),
                metric: CrateMetric {
                    crate_id: krate.id,
                    crate_name: krate.name.clone(),
                    efferent,
                    afferent,
                    instability,
                    abstractness,
                    item_count: items,
                },
            });
        }
        (out, per_crate_excluded, per_crate_unknown)
    }
}

// ----- bounded immutable-snapshot summary cache -----

/// Bounded LRU capacity for per-`(snapshot, RoleFilter)` workspace summaries.
pub const WORKSPACE_SUMMARY_CACHE_CAPACITY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceSummaryKey {
    workspace_identity: RootIdentity,
    workspace_root: PathBuf,
    graph_id: String,
    semantic_model_digest: String,
    fingerprint: String,
    filter: RoleFilter,
}

impl WorkspaceSummaryKey {
    fn for_snapshot(snap: &OpenedSnapshot, filter: RoleFilter) -> Self {
        let manifest = snap.manifest();
        Self {
            workspace_identity: snap.workspace().identity(),
            workspace_root: snap.workspace_root().to_path_buf(),
            graph_id: snap.graph_id().to_owned(),
            semantic_model_digest: manifest.semantic_model_digest.clone(),
            fingerprint: snap.fingerprint().to_owned(),
            filter,
        }
    }

    fn matches_snapshot(&self, snap: &OpenedSnapshot) -> bool {
        let manifest = snap.manifest();
        self.workspace_identity == snap.workspace().identity()
            && self.workspace_root == snap.workspace_root()
            && self.graph_id == snap.graph_id()
            && self.semantic_model_digest == manifest.semantic_model_digest
            && self.fingerprint == snap.fingerprint()
    }
}

/// Cached workspace-wide declaration completeness proof for one `(snapshot, RoleFilter)`.
///
/// Only populated when declaration completeness reads succeed (fail-closed: read failures are
/// never cached).
#[derive(Debug, Clone)]
pub struct CachedWorkspaceDeclarations {
    check: DeclarationCheck,
    scope_label: String,
    incomplete_crates: Vec<String>,
}

impl CachedWorkspaceDeclarations {
    /// Materialize the `declarations_incomplete` diagnostic for `mode` and `meaning`, or `None`
    /// when every admitted compilation is proved complete.
    pub fn diagnostic(&self, mode: &'static str, meaning: &str) -> Option<DiscoverDiagnostic> {
        self.check.diagnostic(
            mode,
            self.scope_label.clone(),
            false,
            self.incomplete_crates.clone(),
            meaning,
        )
    }
}

/// Compact, immutable per-`(snapshot, RoleFilter)` summary shared by `workspace_overview`,
/// `crate_metrics`, `crate_edges`, and `forbidden_dependencies`.
///
/// Retains strictly `O(crates + edges + edge_symbols)` state (`crates`, `crate_nodes`, aggregated
/// `edges` and `metrics`, per-pair/per-crate role-exclusion totals, lazy `WorkspaceStats`, and
/// workspace declaration completeness) — never retaining the full `BTreeMap<NodeId, Node>` or
/// `Arc<RoleMap>` of workspace items/modules.
pub struct CachedWorkspaceSummary {
    key: WorkspaceSummaryKey,
    /// Base compilations (`NodeKind::Crate` with `cfg(test)` copies merged), `O(crates)`.
    pub crates: BTreeMap<NodeId, RoleCrate>,
    /// `NodeKind::Crate` nodes for base crates only (`O(crates)` — never items/modules).
    pub crate_nodes: BTreeMap<NodeId, Node>,
    /// Effective role filter this summary was built for.
    pub filter: RoleFilter,
    /// Unscoped role-filtered cross-crate edges.
    pub edges: RoleEdges,
    per_pair_excluded: BTreeMap<(NodeId, NodeId), ExcludedByRole>,
    per_pair_unknown: BTreeMap<(NodeId, NodeId), usize>,
    /// Unscoped role-filtered crate metrics.
    pub metrics: RoleMetrics,
    per_crate_excluded: BTreeMap<NodeId, ExcludedByRole>,
    per_crate_unknown: BTreeMap<NodeId, usize>,
    /// Cached workspace-wide declaration check (`None` if declaration read errored).
    pub declarations: Option<CachedWorkspaceDeclarations>,
    /// Lazily populated `snap.workspace_stats()` (computed outside lock, errors never cached).
    stats: Mutex<Option<Arc<WorkspaceStats>>>,
}

impl CachedWorkspaceSummary {
    /// Fetch or build the compact cached summary for `(snap, filter)`.
    ///
    /// Computes on cache miss strictly outside the LRU mutex, drops transient workspace-wide
    /// `nodes` and `RoleMap` handles before insertion, never caches errors, and drops evicted
    /// `Arc`s outside the lock.
    pub fn for_snapshot(snap: &OpenedSnapshot, filter: RoleFilter) -> Result<Arc<Self>> {
        let key = WorkspaceSummaryKey::for_snapshot(snap, filter);
        if let Some(hit) = WorkspaceSummaryCache::shared().get(&key) {
            return Ok(hit);
        }
        let built = Arc::new(Self::build(snap, filter, key.clone())?);
        Ok(WorkspaceSummaryCache::shared().insert(key, built))
    }

    fn build(snap: &OpenedSnapshot, filter: RoleFilter, key: WorkspaceSummaryKey) -> Result<Self> {
        let roles = RoleMap::for_snapshot(snap)?;
        let context = RoleContext::new_with_roles(snap, roles)?;
        let crate_nodes: BTreeMap<NodeId, Node> = context
            .crates
            .keys()
            .filter_map(|id| context.nodes.get(id).map(|node| (*id, node.clone())))
            .collect();
        let sites = context
            .roles
            .cross_crate_sites(snap, &context.nodes, |_, _, _, _| true)?;
        let (edges, per_pair_excluded, per_pair_unknown) =
            context.merge_sites_with_pair_counts(sites, filter, true, HashSet::new());
        let (metrics, per_crate_excluded, per_crate_unknown) =
            context.metrics_with_crate_counts(filter, &edges, &AggregateScope::default());
        let declarations =
            build_workspace_declarations(snap, &context.nodes, &context.roles, filter);
        let RoleContext {
            roles,
            nodes,
            crates,
            test_copies: _,
        } = context;
        // Release workspace-wide item/module maps before caching the compact summary.
        drop(nodes);
        drop(roles);
        Ok(Self {
            key,
            crates,
            crate_nodes,
            filter,
            edges,
            per_pair_excluded,
            per_pair_unknown,
            metrics,
            per_crate_excluded,
            per_crate_unknown,
            declarations,
            stats: Mutex::new(None),
        })
    }

    /// Return the snapshot's [`WorkspaceStats`], computing once outside the mutex and never
    /// caching errors.
    pub fn workspace_stats(&self, snap: &OpenedSnapshot) -> Result<Arc<WorkspaceStats>> {
        if !self.key.matches_snapshot(snap) {
            return Ok(Arc::new(snap.workspace_stats()?));
        }
        {
            let guard = self
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(stats) = guard.as_ref() {
                return Ok(Arc::clone(stats));
            }
        }
        let computed = Arc::new(snap.workspace_stats()?);
        let mut stale = None;
        let result = {
            let mut guard = self
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.as_ref() {
                stale = Some(computed);
                Arc::clone(existing)
            } else {
                *guard = Some(Arc::clone(&computed));
                computed
            }
        };
        drop(stale);
        Ok(result)
    }

    /// Sorted labels of crate targets in `scope` removed by `self.filter`.
    #[must_use]
    pub fn excluded_crate_labels(&self, scope: &AggregateScope) -> Vec<String> {
        let mut labels: Vec<String> = self
            .crates
            .values()
            .filter(|krate| scope.admits_crate(krate) && !self.filter.admits(krate.role))
            .map(RoleCrate::label)
            .collect();
        labels.sort();
        labels
    }

    /// Slice unscoped metrics to a crate-level `scope` (`scope.module` must be `None`) in
    /// `O(crates)` memory time with zero database reads.
    #[must_use]
    pub(crate) fn metrics_in_crate_scope(&self, scope: &AggregateScope) -> RoleMetrics {
        debug_assert!(scope.module.is_none());
        if !scope.is_scoped() {
            return self.metrics.clone();
        }
        let mut excluded_crates_by_role = ExcludedByRole::default();
        for krate in self.crates.values() {
            if scope.admits_crate(krate) && !self.filter.admits(krate.role) {
                excluded_crates_by_role.record(krate.role);
            }
        }
        let crate_in_scope = |id: &NodeId| {
            self.crates
                .get(id)
                .is_some_and(|krate| scope.admits_crate(krate))
        };
        let mut excluded_by_role = ExcludedByRole::default();
        for (id, counts) in &self.per_crate_excluded {
            if crate_in_scope(id) {
                add_excluded(&mut excluded_by_role, *counts);
            }
        }
        let unknown_role_items: usize = self
            .per_crate_unknown
            .iter()
            .filter(|(id, _)| crate_in_scope(id))
            .map(|(_, count)| *count)
            .sum();
        let metrics: Vec<RoleCrateMetric> = self
            .metrics
            .metrics
            .iter()
            .filter(|row| scope.admits_crate(&row.krate))
            .cloned()
            .collect();
        let items = metrics
            .iter()
            .map(|row| row.metric.item_count as usize)
            .sum();
        let modules = metrics.iter().map(|row| row.module_count as usize).sum();
        RoleMetrics {
            metrics,
            excluded_by_role,
            excluded_crates_by_role,
            unknown_role_items,
            items,
            modules,
        }
    }

    /// Borrow edges and exact exclusion/unknown totals for a crate-level `scope`
    /// (`scope.module` must be `None`) in `O(edges)` with zero `RoleEdge` clones.
    #[must_use]
    pub(crate) fn edge_refs_in_crate_scope<'a>(
        &'a self,
        scope: &AggregateScope,
    ) -> (Vec<&'a RoleEdge>, ExcludedByRole, usize) {
        debug_assert!(scope.module.is_none());
        if !scope.is_scoped() {
            return (
                self.edges.edges.iter().collect(),
                self.edges.excluded_by_role,
                self.edges.unknown_role_refs,
            );
        }
        let pair_in_scope = |consumer: NodeId, producer: NodeId| {
            let matches = |id: NodeId| {
                self.crates
                    .get(&id)
                    .is_some_and(|krate| scope.admits_crate(krate))
            };
            matches(consumer) || matches(producer)
        };
        let edges = self
            .edges
            .edges
            .iter()
            .filter(|edge| pair_in_scope(edge.consumer.id, edge.producer.id))
            .collect();
        let mut excluded = ExcludedByRole::default();
        for (&(consumer, producer), counts) in &self.per_pair_excluded {
            if pair_in_scope(consumer, producer) {
                add_excluded(&mut excluded, *counts);
            }
        }
        let unknown = self
            .per_pair_unknown
            .iter()
            .filter(|((consumer, producer), _)| pair_in_scope(*consumer, *producer))
            .map(|(_, count)| *count)
            .sum();
        (edges, excluded, unknown)
    }

    /// Owned crate-scoped [`RoleEdges`] slice (`scope.module` must be `None`).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn edges_in_crate_scope(&self, scope: &AggregateScope) -> RoleEdges {
        let (edges, excluded_by_role, unknown_role_refs) = self.edge_refs_in_crate_scope(scope);
        RoleEdges {
            edges: edges.into_iter().cloned().collect(),
            excluded_by_role,
            unknown_role_refs,
        }
    }
}

struct WorkspaceSummaryCache {
    capacity: usize,
    entries: Mutex<Vec<(WorkspaceSummaryKey, Arc<CachedWorkspaceSummary>)>>,
}

impl WorkspaceSummaryCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    fn shared() -> &'static Self {
        static SHARED: OnceLock<WorkspaceSummaryCache> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(WORKSPACE_SUMMARY_CACHE_CAPACITY))
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<(WorkspaceSummaryKey, Arc<CachedWorkspaceSummary>)>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get(&self, key: &WorkspaceSummaryKey) -> Option<Arc<CachedWorkspaceSummary>> {
        let mut entries = self.lock();
        let pos = entries.iter().position(|(cached, _)| cached == key)?;
        let entry = entries.remove(pos);
        let value = Arc::clone(&entry.1);
        entries.push(entry);
        Some(value)
    }

    fn insert(
        &self,
        key: WorkspaceSummaryKey,
        summary: Arc<CachedWorkspaceSummary>,
    ) -> Arc<CachedWorkspaceSummary> {
        if self.capacity == 0 {
            return summary;
        }
        let mut evicted: Vec<Arc<CachedWorkspaceSummary>> = Vec::new();
        let result = {
            let mut entries = self.lock();
            if let Some(pos) = entries.iter().position(|(cached, _)| cached == &key) {
                let entry = entries.remove(pos);
                let existing = Arc::clone(&entry.1);
                entries.push(entry);
                evicted.push(summary);
                existing
            } else {
                while entries.len() >= self.capacity {
                    let (_, old) = entries.remove(0);
                    evicted.push(old);
                }
                entries.push((key, Arc::clone(&summary)));
                summary
            }
        };
        // Leaf-lock discipline: drop evicted/duplicate Arcs strictly outside the mutex.
        drop(evicted);
        result
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

fn add_excluded(dst: &mut ExcludedByRole, src: ExcludedByRole) {
    dst.test += src.test;
    dst.test_support += src.test_support;
    dst.example_bench += src.example_bench;
}

fn build_workspace_declarations(
    snap: &OpenedSnapshot,
    nodes: &BTreeMap<NodeId, Node>,
    roles: &RoleMap,
    filter: RoleFilter,
) -> Option<CachedWorkspaceDeclarations> {
    let crates: Vec<(NodeId, &Node)> = nodes
        .iter()
        .filter(|(_, node)| node.kind == NodeKind::Crate)
        .map(|(id, node)| (*id, node))
        .collect();
    let by_id: HashMap<NodeId, &Node> = crates.iter().copied().collect();
    let mut admitted = Vec::new();
    for (id, node) in &crates {
        let base = roles.base_compilation(*id);
        let role = roles
            .compilation(base)
            .map_or(CodeRole::Unknown, |compilation| compilation.role);
        if !filter.admits(role) || (*id != base && !filter.include_tests) {
            continue;
        }
        let base_label = by_id
            .get(&base)
            .map(|base_node| ScopeCompilation::of(base, base_node).label)
            .unwrap_or_else(|| ScopeCompilation::of(*id, node).label);
        let label = if *id == base {
            base_label
        } else {
            format!("{base_label} (cfg(test) copy)")
        };
        admitted.push(ScopeCompilation {
            id: *id,
            name: node.qualified_name.clone(),
            label,
        });
    }
    admitted.sort_by(|a, b| a.label.cmp(&b.label).then(a.id.cmp(&b.id)));
    let names: Vec<&str> = admitted.iter().map(|c| c.name.as_str()).collect();
    let scope_label = compilations_label(&names, true);
    let scopes: Vec<DeclarationScope> = admitted
        .iter()
        .map(|compilation| DeclarationScope::Compilation(compilation.id))
        .collect();
    let check = if scopes.is_empty() {
        DeclarationCheck::failed(0, "no compilation matches the request scope".to_string())
    } else {
        let read = DeclarationCheck::read(snap, &scopes);
        // Fail-closed: never cache a snapshot declaration read error (`state == "unknown"`).
        if matches!(
            read.diagnostic("workspace_summary", String::new(), false, Vec::new(), ""),
            Some(DiscoverDiagnostic::DeclarationsIncomplete {
                state: "unknown",
                ..
            })
        ) {
            return None;
        }
        read
    };
    let incomplete_crates = check
        .not_proved()
        .iter()
        .filter_map(|index| admitted.get(*index))
        .map(|compilation| compilation.label.clone())
        .collect();
    Some(CachedWorkspaceDeclarations {
        check,
        scope_label,
        incomplete_crates,
    })
}

// ----- name collisions -----

/// One location of a type name in one crate.
///
/// Serializes in native envelope-v2 shape: flattened `byte_start`/`byte_end` and `snake_case`
/// `item_kind`, preserving Cargo `target_kind`.
#[derive(Debug, Clone)]
pub struct RoleTypeLocation {
    pub crate_name: String,
    pub target_kind: CrateTargetKind,
    pub qualified_name: String,
    pub item_kind: String,
    pub role: CodeRole,
    /// On-point slice 6b (proposal 12, richer answers; defect `07 I-7`): where the type is
    /// declared. The response adds its lines.
    pub file: Option<String>,
    pub span: Option<(u32, u32)>,
}

impl Serialize for RoleTypeLocation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("crate_name", &self.crate_name)?;
        if !is_lib(&self.target_kind) {
            map.serialize_entry("target_kind", &self.target_kind)?;
        }
        map.serialize_entry("qualified_name", &self.qualified_name)?;
        map.serialize_entry(
            "item_kind",
            &rmc_tools_common::wire_shape::snake_name(&self.item_kind),
        )?;
        if !is_production(&self.role) {
            map.serialize_entry("role", &self.role)?;
        }
        if let Some(file) = &self.file {
            map.serialize_entry("file", file)?;
        }
        if let Some((start, end)) = self.span {
            map.serialize_entry("byte_start", &start)?;
            map.serialize_entry("byte_end", &end)?;
        }
        map.end()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RoleTypeCollision {
    pub name: String,
    pub locations: Vec<RoleTypeLocation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoleModuleShadow {
    pub crate_name: String,
    #[serde(skip_serializing_if = "is_lib")]
    pub target_kind: CrateTargetKind,
    #[serde(rename = "qualified_name")]
    pub module_qualified: String,
    pub shadowed_crate: String,
    #[serde(skip_serializing_if = "is_production")]
    pub role: CodeRole,
}

/// One location of a within-crate duplicate type name (`07 I-7`).
///
/// Serializes in native envelope-v2 shape: flattened `byte_start`/`byte_end`, `snake_case`
/// `item_kind`, and optional non-production `role`. `LineLocator` adds `line_start`/`line_end`.
#[derive(Debug, Clone)]
pub struct RoleDuplicateLocation {
    pub qualified_name: String,
    pub item_kind: String,
    pub role: CodeRole,
    pub file: Option<String>,
    pub span: Option<(u32, u32)>,
}

impl Serialize for RoleDuplicateLocation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("qualified_name", &self.qualified_name)?;
        map.serialize_entry(
            "item_kind",
            &rmc_tools_common::wire_shape::snake_name(&self.item_kind),
        )?;
        if !is_production(&self.role) {
            map.serialize_entry("role", &self.role)?;
        }
        if let Some(file) = &self.file {
            map.serialize_entry("file", file)?;
        }
        if let Some((start, end)) = self.span {
            map.serialize_entry("byte_start", &start)?;
            map.serialize_entry("byte_end", &end)?;
        }
        map.end()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RoleWithinCrateDuplicate {
    pub crate_name: String,
    #[serde(skip_serializing_if = "is_lib")]
    pub target_kind: CrateTargetKind,
    pub name: String,
    pub qualified_names: Vec<String>,
    pub locations: Vec<RoleDuplicateLocation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoleCommonFnName {
    pub name: String,
    /// Crate labels (`name`, or `name (kind)` for a target that is not a library).
    pub crates: Vec<String>,
}

/// Name collisions over the admitted items, one entry for each item (its copies are one).
#[derive(Debug, Clone, Default)]
pub struct RoleOverlaps {
    /// Admitted crates inside `scope` (matching `overlap_scope`) that this scan audited.
    pub crate_count: usize,
    pub cross_crate_type_collisions: Vec<RoleTypeCollision>,
    pub module_shadows: Vec<RoleModuleShadow>,
    pub within_crate_type_duplicates: Vec<RoleWithinCrateDuplicate>,
    pub common_fn_names: Vec<RoleCommonFnName>,
    /// Types, functions, and modules of the admitted crates that the role filter removed.
    pub excluded_by_role: ExcludedByRole,
    pub excluded_crates_by_role: ExcludedByRole,
    /// Admitted locations whose role is unknown.
    pub unknown_role_items: usize,
}

fn is_lib(kind: &CrateTargetKind) -> bool {
    *kind == CrateTargetKind::Lib
}

fn is_production(role: &CodeRole) -> bool {
    *role == CodeRole::Production
}

impl RoleContext {
    /// The rules of the graph's `overlaps` query (type names in two or more crates, modules named
    /// like a crate, type names two or more times in one crate, function names in four or more
    /// crates), over the admitted crates and items. An item and its own `cfg(test)` copy are one
    /// item, so they never collide.
    pub fn overlaps(&self, filter: RoleFilter) -> RoleOverlaps {
        self.overlaps_in(filter, &AggregateScope::default())
    }

    /// The name collisions that a crate of `scope` takes part in. A collision is found over every
    /// admitted crate (its other side can be outside the scope); the removed-by-role and
    /// unknown-role counts are the ones of the scope crates. A `common_fn_names` row has crate
    /// labels and no paths, so a module scope cannot select it: the caller refuses a module
    /// scope for this aggregate.
    pub fn overlaps_in(&self, filter: RoleFilter, scope: &AggregateScope) -> RoleOverlaps {
        self.overlaps_in_scope(filter, scope, rmc_graph_query::model::OverlapScope::All)
    }

    /// Name collisions filtered by an explicit [`rmc_graph_query::model::OverlapScope`] (`all`,
    /// `local`, or `local_no_vendor` excluding crates rooted under `vendor/`).
    pub fn overlaps_in_scope(
        &self,
        filter: RoleFilter,
        scope: &AggregateScope,
        overlap_scope: rmc_graph_query::model::OverlapScope,
    ) -> RoleOverlaps {
        let is_vendor = |path: &str| {
            path == "vendor"
                || path.starts_with("vendor/")
                || path.contains("/vendor/")
                || path.ends_with("/vendor")
        };
        let vendor_crates: HashSet<NodeId> =
            if overlap_scope == rmc_graph_query::model::OverlapScope::LocalNoVendor {
                let mut set: HashSet<NodeId> = self
                    .crates
                    .values()
                    .filter(|krate| krate.package_dir.as_deref().is_some_and(is_vendor))
                    .map(|krate| krate.id)
                    .collect();
                for node in self.nodes.values() {
                    if let Some(comp) = node.crate_id
                        && node.file.as_deref().is_some_and(is_vendor)
                    {
                        set.insert(self.base(comp));
                    }
                }
                set
            } else {
                HashSet::new()
            };
        let (admitted, _) = self.admitted_crates(filter);
        let (_, excluded_crates_by_role) = self.admitted_crates_in(filter, scope);
        let admitted: BTreeMap<NodeId, &RoleCrate> = admitted
            .into_iter()
            .filter(|krate| match overlap_scope {
                rmc_graph_query::model::OverlapScope::All => true,
                rmc_graph_query::model::OverlapScope::Local => {
                    matches!(
                        krate.target_kind,
                        CrateTargetKind::Lib | CrateTargetKind::Bin
                    )
                }
                rmc_graph_query::model::OverlapScope::LocalNoVendor => {
                    matches!(
                        krate.target_kind,
                        CrateTargetKind::Lib | CrateTargetKind::Bin
                    ) && !vendor_crates.contains(&krate.id)
                }
            })
            .map(|krate| (krate.id, krate))
            .collect();
        let crate_names: HashSet<&str> =
            admitted.values().map(|krate| krate.name.as_str()).collect();
        let mut out = RoleOverlaps {
            crate_count: admitted
                .values()
                .filter(|krate| scope.admits_crate(krate))
                .count(),
            excluded_crates_by_role,
            ..RoleOverlaps::default()
        };

        let mut seen: HashSet<(NodeId, NodeId)> = HashSet::new();
        let mut types: BTreeMap<&str, Vec<(NodeId, &Node, CodeRole)>> = BTreeMap::new();
        let mut within: BTreeMap<(NodeId, &str), BTreeSet<&str>> = BTreeMap::new();
        let mut within_locations: BTreeMap<(NodeId, &str), Vec<(&Node, CodeRole)>> =
            BTreeMap::new();
        let mut within_count: BTreeMap<(NodeId, &str), usize> = BTreeMap::new();
        let mut functions: BTreeMap<&str, BTreeSet<NodeId>> = BTreeMap::new();
        let mut shadows: BTreeSet<(String, CrateTargetKind, String, String, CodeRole)> =
            BTreeSet::new();
        let admitted_ids: HashSet<NodeId> = admitted.keys().copied().collect();
        for (id, node) in &self.nodes {
            let Some(krate) = node.crate_id.map(|compilation| self.base(compilation)) else {
                continue;
            };
            let relevant = match node.kind {
                NodeKind::Module => true,
                NodeKind::Item => matches!(
                    node.item_kind,
                    Some(
                        ItemKind::Struct
                            | ItemKind::Enum
                            | ItemKind::Trait
                            | ItemKind::TypeAlias
                            | ItemKind::Function
                    )
                ),
                _ => false,
            };
            if !relevant || !seen.insert((krate, self.roles.representative(*id))) {
                continue;
            }
            let counted = self.in_scope(scope, krate, &node.qualified_name);
            let (Some(role), Some(owner)) = (
                self.admitted_role(filter, &admitted_ids, krate, *id),
                admitted.get(&krate),
            ) else {
                if counted {
                    out.excluded_by_role
                        .record(self.removed_role(filter, krate, *id));
                }
                continue;
            };
            if node.kind == NodeKind::Module {
                if crate_names.contains(node.display_name.as_str())
                    && node.display_name != owner.name
                {
                    shadows.insert((
                        owner.name.clone(),
                        owner.target_kind,
                        node.qualified_name.clone(),
                        node.display_name.clone(),
                        role,
                    ));
                }
                continue;
            }
            if role == CodeRole::Unknown && counted {
                out.unknown_role_items += 1;
            }
            if node.item_kind == Some(ItemKind::Function) {
                functions
                    .entry(&node.display_name)
                    .or_default()
                    .insert(krate);
                continue;
            }
            types
                .entry(&node.display_name)
                .or_default()
                .push((krate, node, role));
            within
                .entry((krate, &node.display_name))
                .or_default()
                .insert(&node.qualified_name);
            within_locations
                .entry((krate, &node.display_name))
                .or_default()
                .push((node, role));
            *within_count.entry((krate, &node.display_name)).or_insert(0) += 1;
        }

        for (name, group) in types {
            let distinct: BTreeSet<NodeId> = group.iter().map(|(krate, _, _)| *krate).collect();
            if distinct.len() < 2 {
                continue;
            }
            let mut locations: Vec<RoleTypeLocation> = group
                .into_iter()
                .map(|(krate, node, role)| RoleTypeLocation {
                    crate_name: admitted[&krate].name.clone(),
                    target_kind: admitted[&krate].target_kind,
                    qualified_name: node.qualified_name.clone(),
                    item_kind: node
                        .item_kind
                        .map(item_kind_display_label)
                        .unwrap_or("?")
                        .to_string(),
                    role,
                    file: node.file.clone(),
                    span: node.span,
                })
                .collect();
            locations.sort_by(|a, b| {
                a.crate_name
                    .cmp(&b.crate_name)
                    .then_with(|| a.target_kind.cmp(&b.target_kind))
                    .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            });
            out.cross_crate_type_collisions.push(RoleTypeCollision {
                name: name.to_string(),
                locations,
            });
        }
        for ((krate, name), count) in within_count {
            if count < 2 {
                continue;
            }
            let mut locations: Vec<RoleDuplicateLocation> = within_locations
                .remove(&(krate, name))
                .unwrap_or_default()
                .into_iter()
                .map(|(node, role)| RoleDuplicateLocation {
                    qualified_name: node.qualified_name.clone(),
                    item_kind: node
                        .item_kind
                        .map(item_kind_display_label)
                        .unwrap_or("?")
                        .to_string(),
                    role,
                    file: node.file.clone(),
                    span: node.span,
                })
                .collect();
            locations.sort_by(|a, b| {
                a.qualified_name
                    .cmp(&b.qualified_name)
                    .then_with(|| a.file.cmp(&b.file))
                    .then_with(|| a.span.cmp(&b.span))
            });
            out.within_crate_type_duplicates
                .push(RoleWithinCrateDuplicate {
                    crate_name: admitted[&krate].name.clone(),
                    target_kind: admitted[&krate].target_kind,
                    name: name.to_string(),
                    qualified_names: within[&(krate, name)]
                        .iter()
                        .map(|name| (*name).to_string())
                        .collect(),
                    locations,
                });
        }
        out.within_crate_type_duplicates.sort_by(|a, b| {
            a.crate_name
                .cmp(&b.crate_name)
                .then_with(|| a.target_kind.cmp(&b.target_kind))
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut common: Vec<RoleCommonFnName> = functions
            .into_iter()
            .filter(|(_, crates)| {
                crates.len() >= 4
                    && crates.iter().any(|krate| {
                        admitted
                            .get(krate)
                            .is_some_and(|krate| scope.admits_crate(krate))
                    })
            })
            .map(|(name, crates)| {
                let mut labels: Vec<String> =
                    crates.iter().map(|krate| admitted[krate].label()).collect();
                labels.sort();
                RoleCommonFnName {
                    name: name.to_string(),
                    crates: labels,
                }
            })
            .collect();
        common.sort_by(|a, b| {
            b.crates
                .len()
                .cmp(&a.crates.len())
                .then_with(|| a.name.cmp(&b.name))
        });
        out.common_fn_names = common;
        out.module_shadows = shadows
            .into_iter()
            .map(
                |(crate_name, target_kind, module_qualified, shadowed_crate, role)| {
                    RoleModuleShadow {
                        crate_name,
                        target_kind,
                        module_qualified,
                        shadowed_crate,
                        role,
                    }
                },
            )
            .collect();
        if scope.is_scoped() {
            let in_scope = |crate_name: &str, path: &str| {
                scope.admits_crate_name(crate_name) && scope.admits_path(path)
            };
            out.cross_crate_type_collisions.retain(|collision| {
                collision
                    .locations
                    .iter()
                    .any(|location| in_scope(&location.crate_name, &location.qualified_name))
            });
            out.module_shadows
                .retain(|shadow| in_scope(&shadow.crate_name, &shadow.module_qualified));
            out.within_crate_type_duplicates.retain(|duplicate| {
                duplicate
                    .qualified_names
                    .iter()
                    .any(|name| in_scope(&duplicate.crate_name, name))
            });
        }
        out
    }
}

// ----- dead pub -----

/// One `pub` item that no other crate uses, with its role.
#[derive(Debug, Clone)]
pub struct RoleDeadPubFinding {
    pub finding: DeadPubFinding,
    pub role: CodeRole,
}

#[derive(Debug, Clone)]
pub struct RoleDeadPubCrate {
    pub krate: RoleCrate,
    pub findings: Vec<RoleDeadPubFinding>,
}

/// The dead-pub report of a snapshot under one role filter, one row for each admitted crate.
#[derive(Debug, Clone, Default)]
pub struct RoleDeadPub {
    pub crates: Vec<RoleDeadPubCrate>,
    /// Findings that the role filter removed (also the findings of removed crates).
    pub excluded_by_role: ExcludedByRole,
    pub excluded_crates_by_role: ExcludedByRole,
    /// Admitted findings whose role is unknown.
    pub unknown_role_items: usize,
}

impl RoleContext {
    /// Merge the graph's per-compilation dead-pub `report` into one row for each crate.
    ///
    /// A finding is an item of a crate. When the crate's own target compiles the item, that copy
    /// decides: the item is dead only when that copy is dead. A copy in the `cfg(test)` copy is
    /// dead by construction (no crate links a `cfg(test)` copy), so it decides only for an item
    /// that exists only there.
    pub fn dead_pub(&self, filter: RoleFilter, report: &[CrateDeadPub]) -> RoleDeadPub {
        self.dead_pub_in(filter, report, &AggregateScope::default())
    }

    /// The dead-pub rows of the crates of `scope`, and only the findings inside the scope module
    /// when the scope has one. The counts are the ones of the scope.
    pub fn dead_pub_in(
        &self,
        filter: RoleFilter,
        report: &[CrateDeadPub],
        scope: &AggregateScope,
    ) -> RoleDeadPub {
        let mut findings: HashMap<(NodeId, NodeId), Vec<(NodeId, &DeadPubFinding)>> =
            HashMap::new();
        for crate_report in report {
            let krate = self.base(crate_report.crate_id);
            for finding in &crate_report.findings {
                if !self.in_scope(scope, krate, &finding.qualified_name) {
                    continue;
                }
                findings
                    .entry((krate, self.roles.representative(finding.target)))
                    .or_default()
                    .push((crate_report.crate_id, finding));
            }
        }
        // The copy of each found item that the crate's own target compiles.
        let mut base_copies: HashMap<(NodeId, NodeId), NodeId> = HashMap::new();
        for (id, node) in &self.nodes {
            let Some(compilation) = node.crate_id else {
                continue;
            };
            let key = (self.base(compilation), self.roles.representative(*id));
            if key.0 == compilation && findings.contains_key(&key) {
                base_copies.insert(key, *id);
            }
        }

        let mut by_crate: BTreeMap<NodeId, Vec<RoleDeadPubFinding>> = BTreeMap::new();
        let mut excluded_by_role = ExcludedByRole::default();
        let mut unknown_role_items = 0;
        for (key, copies) in findings {
            let chosen = match base_copies.get(&key) {
                Some(base_copy) => copies
                    .iter()
                    .find(|(_, finding)| finding.target == *base_copy),
                None => copies.first(),
            };
            let Some((_, finding)) = chosen else {
                // The crate's own copy is used by another crate: not dead.
                continue;
            };
            let role = self.roles.role_of_node(finding.target);
            let crate_admitted = self
                .crates
                .get(&key.0)
                .is_some_and(|krate| filter.admits(krate.role));
            if !crate_admitted || !filter.admits(role) {
                excluded_by_role.record(role);
                continue;
            }
            if role == CodeRole::Unknown {
                unknown_role_items += 1;
            }
            by_crate.entry(key.0).or_default().push(RoleDeadPubFinding {
                finding: (*finding).clone(),
                role,
            });
        }

        let (admitted, excluded_crates_by_role) = self.admitted_crates_in(filter, scope);
        let mut crates: Vec<RoleDeadPubCrate> = admitted
            .into_iter()
            .map(|krate| {
                let mut findings = by_crate.remove(&krate.id).unwrap_or_default();
                findings.sort_by(|a, b| a.finding.qualified_name.cmp(&b.finding.qualified_name));
                RoleDeadPubCrate {
                    krate: krate.clone(),
                    findings,
                }
            })
            .collect();
        crates.sort_by(|a, b| {
            a.krate
                .name
                .cmp(&b.krate.name)
                .then_with(|| a.krate.target_kind.cmp(&b.krate.target_kind))
        });
        RoleDeadPub {
            crates,
            excluded_by_role,
            excluded_crates_by_role,
            unknown_role_items,
        }
    }
}

#[cfg(test)]
#[path = "../tests/discover_workspace_roles_tests.rs"]
mod tests;
