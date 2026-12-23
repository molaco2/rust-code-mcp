//! Builds the crate and module map around the current focus.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use rmc_graph_model::{BindingKind, Node, NodeId, NodeKind};
use rmc_graph_roles::{CodeRole, RoleFilter, RoleMap};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};
use rmc_workspace_fs::RootIdentity;

use super::child_ids;
use super::{
    CratePin, Location, MAP_CRATE_PIN_LIMIT, MAP_MODULE_PIN_LIMIT, MapPane, ModulePin, ViewOptions,
};
use crate::navigate::ViewError;

pub(super) fn build_map_pane(
    snap: &OpenedSnapshot,
    focus: &Location,
    view_options: &ViewOptions,
) -> Result<MapPane, ViewError> {
    let roles = RoleMap::for_snapshot(snap)?;
    let graph = RoleCrateGraph::for_snapshot(snap, &roles, view_options.role_filter())?;
    let focused_crate =
        focused_crate_id(snap, focus)?.map(|crate_id| roles.base_compilation(crate_id));
    let scoped_crates = scoped_crate_ids(focus, &graph, focused_crate);
    let MapCrates {
        crates,
        target_kinds,
        hidden_by_target_kind,
        over_cap,
    } = scoped_map_crates(&graph, view_options, focused_crate, &scoped_crates);

    let current_path = current_path(snap, focus)?;
    let modules = modules_for_focus(snap, focus)?;
    Ok(MapPane {
        crates,
        modules,
        clusters: Vec::new(),
        current_path,
        target_kinds,
        crates_hidden_by_target_kind: hidden_by_target_kind,
        crates_over_cap: over_cap,
    })
}

/// The crate pins of a pane, effective target kinds, and hidden counts.
struct MapCrates {
    crates: Vec<CratePin>,
    target_kinds: Vec<String>,
    hidden_by_target_kind: usize,
    over_cap: usize,
}

/// Bounded LRU capacity for per-`(snapshot, RoleFilter)` map-pane crate graphs.
const ROLE_CRATE_GRAPH_CACHE_CAPACITY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoleCrateGraphKey {
    workspace_identity: RootIdentity,
    workspace_root: PathBuf,
    graph_id: String,
    semantic_model_digest: String,
    fingerprint: String,
    filter: RoleFilter,
}

impl RoleCrateGraphKey {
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
}

struct RoleCrateGraphCache {
    capacity: usize,
    entries: Mutex<Vec<(RoleCrateGraphKey, Arc<RoleCrateGraph>)>>,
}

impl RoleCrateGraphCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    fn shared() -> &'static Self {
        static SHARED: OnceLock<RoleCrateGraphCache> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(ROLE_CRATE_GRAPH_CACHE_CAPACITY))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(RoleCrateGraphKey, Arc<RoleCrateGraph>)>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get(&self, key: &RoleCrateGraphKey) -> Option<Arc<RoleCrateGraph>> {
        let mut entries = self.lock();
        let pos = entries.iter().position(|(cached, _)| cached == key)?;
        let entry = entries.remove(pos);
        let value = Arc::clone(&entry.1);
        entries.push(entry);
        Some(value)
    }

    fn insert(&self, key: RoleCrateGraphKey, graph: Arc<RoleCrateGraph>) -> Arc<RoleCrateGraph> {
        if self.capacity == 0 {
            return graph;
        }
        let mut evicted: Vec<Arc<RoleCrateGraph>> = Vec::new();
        let result = {
            let mut entries = self.lock();
            if let Some(pos) = entries.iter().position(|(cached, _)| cached == &key) {
                let entry = entries.remove(pos);
                let existing = Arc::clone(&entry.1);
                entries.push(entry);
                evicted.push(graph);
                existing
            } else {
                while entries.len() >= self.capacity {
                    let (_, old) = entries.remove(0);
                    evicted.push(old);
                }
                entries.push((key, Arc::clone(&graph)));
                graph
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

/// Role-filtered base crate dependency graph matching `workspace_overview` and `crate_metrics`.
///
/// Compact (`O(crates + crate_edges)`): never retains the full workspace node table.
#[derive(Debug, Default, PartialEq, Eq)]
struct RoleCrateGraph {
    crates: BTreeMap<NodeId, (String, Option<String>)>,
    admitted: HashSet<NodeId>,
    edges: BTreeSet<(NodeId, NodeId)>,
    efferent: HashMap<NodeId, u32>,
    afferent: HashMap<NodeId, u32>,
}

impl RoleCrateGraph {
    fn for_snapshot(
        snap: &OpenedSnapshot,
        roles: &RoleMap,
        filter: RoleFilter,
    ) -> Result<Arc<Self>, ViewError> {
        let key = RoleCrateGraphKey::for_snapshot(snap, filter);
        if let Some(hit) = RoleCrateGraphCache::shared().get(&key) {
            return Ok(hit);
        }
        let built = Arc::new(Self::build(snap, roles, filter)?);
        Ok(RoleCrateGraphCache::shared().insert(key, built))
    }

    fn build(
        snap: &OpenedSnapshot,
        roles: &RoleMap,
        filter: RoleFilter,
    ) -> Result<Self, ViewError> {
        let txn = snap.read_txn()?;
        let nodes: BTreeMap<NodeId, Node> = txn.nodes()?.collect::<Result<_, _>>()?;
        drop(txn);

        let (crates, admitted) = collect_base_crates(&nodes, roles, filter);
        let sites = roles.cross_crate_sites(snap, &nodes, |consumer, _, producer, _| {
            admitted.contains(&consumer) && admitted.contains(&producer)
        })?;
        drop(nodes);
        let mut edges = BTreeSet::new();
        for site in sites {
            if filter.admits(site.role) {
                edges.insert((site.consumer, site.producer));
            }
        }
        let mut efferent = HashMap::new();
        let mut afferent = HashMap::new();
        for &(consumer, producer) in &edges {
            *efferent.entry(consumer).or_insert(0) += 1;
            *afferent.entry(producer).or_insert(0) += 1;
        }
        Ok(Self {
            crates,
            admitted,
            edges,
            efferent,
            afferent,
        })
    }
}

fn collect_base_crates(
    nodes: &BTreeMap<NodeId, Node>,
    roles: &RoleMap,
    filter: RoleFilter,
) -> (BTreeMap<NodeId, (String, Option<String>)>, HashSet<NodeId>) {
    let mut crates = BTreeMap::new();
    let mut admitted = HashSet::new();
    for (&id, node) in nodes {
        if node.kind != NodeKind::Crate {
            continue;
        }
        let role = match roles.compilation(id) {
            Some(comp) if comp.base != id => continue,
            Some(comp) => comp.role,
            None => CodeRole::Unknown,
        };
        crates.insert(
            id,
            (node.qualified_name.clone(), node.crate_target_kind.clone()),
        );
        if filter.admits(role) {
            admitted.insert(id);
        }
    }
    (crates, admitted)
}

fn focused_crate_id(snap: &OpenedSnapshot, focus: &Location) -> Result<Option<NodeId>, ViewError> {
    let Some(mut current) = focus.node_id() else {
        return Ok(None);
    };
    let txn = snap.read_txn()?;
    while let Some(node) = txn.node(current)? {
        match node.kind {
            NodeKind::Crate => return Ok(Some(current)),
            NodeKind::Workspace => return Ok(None),
            _ => {
                if let Some(parent) = node.parent_id {
                    current = parent;
                } else {
                    return Ok(None);
                }
            }
        }
    }
    Ok(None)
}

fn scoped_crate_ids(
    focus: &Location,
    graph: &RoleCrateGraph,
    focused_crate: Option<NodeId>,
) -> Vec<NodeId> {
    let mut ids = HashSet::new();
    if focused_crate.is_none() && !matches!(focus, Location::Workspace | Location::File { .. }) {
        return Vec::new();
    }
    if let Some(focus_id) = focused_crate {
        ids.insert(focus_id);
        if focus != &Location::Workspace {
            for &(consumer, producer) in &graph.edges {
                if consumer == focus_id {
                    ids.insert(producer);
                }
                if producer == focus_id {
                    ids.insert(consumer);
                }
            }
        }
        return ids.into_iter().collect();
    }
    graph.admitted.iter().copied().collect()
}

fn scoped_map_crates(
    graph: &RoleCrateGraph,
    view_options: &ViewOptions,
    focused_crate_id: Option<NodeId>,
    scoped_crates: &[NodeId],
) -> MapCrates {
    let mut crates = Vec::new();
    let mut hidden_by_target_kind = 0usize;
    let mut has_unknown_kind = false;
    for &crate_id in scoped_crates {
        let Some((name, target_kind)) = graph.crates.get(&crate_id) else {
            continue;
        };
        if Some(crate_id) != focused_crate_id
            && !view_options.includes_target_kind(target_kind.as_deref())
        {
            hidden_by_target_kind += 1;
            continue;
        }
        if target_kind.as_deref().is_none_or(|kind| kind == "unknown") {
            has_unknown_kind = true;
        }
        crates.push(CratePin {
            id: crate_id,
            name: name.clone(),
            efferent: graph.efferent.get(&crate_id).copied().unwrap_or(0),
            afferent: graph.afferent.get(&crate_id).copied().unwrap_or(0),
        });
    }
    crates.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    let over_cap = crates.len().saturating_sub(MAP_CRATE_PIN_LIMIT);
    crates.truncate(MAP_CRATE_PIN_LIMIT);
    let mut target_kinds = view_options.include_target_kinds().to_vec();
    if !view_options.has_explicit_target_kinds()
        && has_unknown_kind
        && !target_kinds.iter().any(|kind| kind == "unknown")
    {
        target_kinds.push("unknown".to_owned());
    }
    MapCrates {
        crates,
        target_kinds,
        hidden_by_target_kind,
        over_cap,
    }
}

fn current_path(snap: &OpenedSnapshot, focus: &Location) -> Result<Vec<NodeId>, ViewError> {
    let Some(mut current) = focus.node_id() else {
        return Ok(Vec::new());
    };
    let txn = snap.read_txn()?;
    let mut reversed = Vec::new();
    while let Some(node) = txn.node(current)? {
        reversed.push(current);
        let Some(parent) = node.parent_id else {
            break;
        };
        current = parent;
    }
    reversed.reverse();
    Ok(reversed)
}

fn modules_for_focus(snap: &OpenedSnapshot, focus: &Location) -> Result<Vec<ModulePin>, ViewError> {
    let Some(crate_id) = focused_crate_id(snap, focus)? else {
        return Ok(Vec::new());
    };

    let path = current_path(snap, focus)?;
    let txn = snap.read_txn()?;
    let Some(root_id) = snap.find_root_module_of(crate_id)? else {
        return Ok(Vec::new());
    };

    let mut current_module_id = None;
    for id in path.iter().rev() {
        let Some(node) = txn.node(*id)? else {
            continue;
        };
        if node.kind == NodeKind::Module {
            current_module_id = Some(*id);
            break;
        }
    }
    if current_module_id.is_none() && matches!(focus, Location::Crate(_)) {
        current_module_id = Some(root_id);
    }

    let mut module_ids = HashSet::new();
    module_ids.insert(root_id);
    for id in path.iter() {
        if let Some(node) = txn.node(*id)?
            && node.kind == NodeKind::Module
        {
            module_ids.insert(*id);
        }
    }

    if let Some(current_module_id) = current_module_id {
        module_ids.insert(current_module_id);
        if let Some(parent) = module_parent_module(&txn, current_module_id)? {
            module_ids.insert(parent);
        }

        module_children(&txn, current_module_id)?
            .into_iter()
            .for_each(|id| {
                module_ids.insert(id);
            });
        module_sibling_modules(&txn, current_module_id)?
            .into_iter()
            .for_each(|id| {
                module_ids.insert(id);
            });

        for module_id in module_imported_modules(snap, current_module_id)? {
            if module_ids.len() >= MAP_MODULE_PIN_LIMIT {
                break;
            }
            module_ids.insert(module_id);
        }
    }

    let mut modules = Vec::new();
    for module_id in module_ids {
        if let Some(module) = module_pin(&txn, module_id)? {
            modules.push(module);
        }
    }
    modules.sort_by(|a, b| {
        a.qualified_name
            .cmp(&b.qualified_name)
            .then_with(|| a.id.cmp(&b.id))
    });
    modules.truncate(MAP_MODULE_PIN_LIMIT);
    Ok(modules)
}

fn module_parent_module(
    txn: &GraphReadTxn<'_>,
    module_id: NodeId,
) -> Result<Option<NodeId>, ViewError> {
    let Some(node) = txn.node(module_id)? else {
        return Ok(None);
    };
    Ok(match node.parent_id {
        Some(parent) => {
            let Some(parent_node) = txn.node(parent)? else {
                return Ok(None);
            };
            (parent_node.kind == NodeKind::Module).then_some(parent)
        }
        None => None,
    })
}

fn module_children(txn: &GraphReadTxn<'_>, module_id: NodeId) -> Result<Vec<NodeId>, ViewError> {
    let mut modules = Vec::new();
    for child_id in child_ids(txn, module_id)? {
        if let Some(child) = txn.node(child_id)?
            && child.kind == NodeKind::Module
        {
            modules.push(child_id);
        }
    }
    Ok(modules)
}

fn module_sibling_modules(
    txn: &GraphReadTxn<'_>,
    module_id: NodeId,
) -> Result<Vec<NodeId>, ViewError> {
    let Some(module) = txn.node(module_id)? else {
        return Ok(Vec::new());
    };
    let Some(parent_id) = module.parent_id else {
        return Ok(Vec::new());
    };
    let mut modules = Vec::new();
    for sibling_id in child_ids(txn, parent_id)? {
        if sibling_id == module_id {
            continue;
        }
        if let Some(sibling) = txn.node(sibling_id)?
            && sibling.kind == NodeKind::Module
        {
            modules.push(sibling_id);
        }
    }
    Ok(modules)
}

fn module_pin(txn: &GraphReadTxn<'_>, module_id: NodeId) -> Result<Option<ModulePin>, ViewError> {
    let Some(node) = txn.node(module_id)? else {
        return Ok(None);
    };
    if node.kind != NodeKind::Module {
        return Ok(None);
    }
    let child_ids = child_ids(txn, module_id)?;
    let child_count = child_ids.len().min(u32::MAX as usize) as u32;
    Ok(Some(ModulePin {
        id: module_id,
        qualified_name: node.qualified_name,
        display_name: node.display_name,
        depth: module_depth(txn, module_id)?,
        child_count,
    }))
}

fn module_depth(txn: &GraphReadTxn<'_>, module_id: NodeId) -> Result<u8, ViewError> {
    let mut depth = 0u8;
    let mut current = module_id;
    while let Some(node) = txn.node(current)? {
        let Some(parent_id) = node.parent_id else {
            break;
        };
        let Some(parent) = txn.node(parent_id)? else {
            break;
        };
        if parent.kind != NodeKind::Module {
            break;
        }
        depth = depth.saturating_add(1);
        current = parent_id;
    }
    Ok(depth)
}

fn module_imported_modules(
    snap: &OpenedSnapshot,
    module_id: NodeId,
) -> Result<Vec<NodeId>, ViewError> {
    let txn = snap.read_txn()?;
    let mut targets: BTreeSet<(String, &'static str)> = BTreeSet::new();
    for entry in txn.bindings_for_from_module(module_id)? {
        let binding = entry?;
        if binding.kind == BindingKind::Declared {
            continue;
        }
        let Some((dependency_id, dependency_node)) = dependency_node_for_txn(&txn, binding.target)?
        else {
            continue;
        };
        if dependency_id == module_id {
            continue;
        }
        let kind = match dependency_node.kind {
            NodeKind::Module => "Module",
            NodeKind::Crate => "Crate",
            NodeKind::ExternalSymbol => "ExternalSymbol",
            NodeKind::Workspace | NodeKind::Item => continue,
        };
        targets.insert((dependency_node.qualified_name, kind));
    }
    drop(txn);

    let mut imports = Vec::new();
    for (target_module, target_kind) in targets {
        let Some((target_id, target_node)) =
            super::neighbors::resolve_dependency_node(snap, &target_module, target_kind)?
        else {
            continue;
        };
        if target_node.kind == NodeKind::Module {
            imports.push(target_id);
        }
    }
    imports.sort();
    imports.dedup();
    Ok(imports)
}

fn dependency_node_for_txn(
    txn: &GraphReadTxn<'_>,
    target: NodeId,
) -> Result<Option<(NodeId, Node)>, ViewError> {
    let mut current = target;
    for _ in 0..=32 {
        let Some(node) = txn.node(current)? else {
            return Ok(None);
        };
        match node.kind {
            NodeKind::Module | NodeKind::Crate | NodeKind::ExternalSymbol => {
                return Ok(Some((current, node)));
            }
            NodeKind::Workspace => return Ok(None),
            NodeKind::Item => {
                let Some(parent) = node.parent_id else {
                    return Ok(None);
                };
                current = parent;
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "../tests/context_map_tests.rs"]
mod tests;
