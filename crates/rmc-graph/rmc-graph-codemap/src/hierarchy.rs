//! Filtered module-tree projection used by `build_codemap`.
//!
//! Projects canonical per-crate module trees bottom-up from the retained set
//! via [`RoleMap`]:
//! - A target and its `cfg(test)` compilation merge into one canonical crate
//!   tree via [`RoleMap::crate_representative`] and [`RoleMap::representative`],
//!   so `#[cfg(test)]`-only items appear under their base crate without being
//!   dropped.
//! - Parentless trait-impl members (`parent_id == None`) attach under their
//!   same-crate nominal self type (`rtxn.trait_impl_self_type`) when present,
//!   or otherwise under their canonical crate root, so they never float as
//!   detached workspace roots or cross crate boundaries.
//! - Distinct targets sharing a crate name (e.g., `[lib]` + `[[bin]]`) keep
//!   separate crate trees because their root modules differ.
//! - Returns both the [`ModuleTreeNode`] and the exact `(NodeId, depth)`
//!   pre-order of retained nodes so `render_outline` binds nodes by identity.

use std::collections::{HashMap, HashSet, VecDeque};

use rmc_graph_model::labels::{item_kind_display_label, node_kind_label};
use rmc_graph_model::{Node, NodeId, NodeKind};
use rmc_graph_query::model::{ModuleTreeNode, crate_target_kind_rank};
use rmc_graph_query::shared::declared_visibility_map;
use rmc_graph_roles::RoleMap;
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};

use crate::seeds::canonical_node_id;

const MAX_ANCESTOR_STEPS: usize = 64;

struct AncestorGraph {
    nodes: HashMap<NodeId, Node>,
    children_by_parent: HashMap<NodeId, HashSet<NodeId>>,
    roots: HashSet<NodeId>,
    tree_nodes: HashSet<NodeId>,
}

/// Project a hierarchy [`ModuleTreeNode`] and exact retained `(NodeId, depth)`
/// pre-order over `retained`.
///
/// If exactly one root tree is represented, return it directly; otherwise wrap
/// all root trees under a synthetic `<workspace>` root and shift depths by `+1`.
pub(crate) fn project_hierarchy(
    snap: &OpenedSnapshot,
    roles: &RoleMap,
    retained: &HashSet<NodeId>,
) -> anyhow::Result<(ModuleTreeNode, Vec<(NodeId, usize)>)> {
    let rtxn = snap.read_txn()?;
    let canonical_retained: HashSet<NodeId> = retained
        .iter()
        .map(|&id| canonical_node_id(roles, id))
        .collect();
    let graph = collect_ancestor_graph(snap, &rtxn, roles, &canonical_retained)?;
    let item_visibility = collect_item_visibility(snap, &rtxn, &graph)?;

    let pruned_roots = prune_linked_roots(&graph.roots, &graph.children_by_parent);
    let mut ordered_roots: Vec<NodeId> = pruned_roots.into_iter().collect();
    ordered_roots
        .sort_by(|a, b| root_sort_key(&graph.nodes, *a).cmp(&root_sort_key(&graph.nodes, *b)));

    let mut filtered_trees: Vec<ModuleTreeNode> = Vec::with_capacity(ordered_roots.len());
    let mut outline_order: Vec<(NodeId, usize)> = Vec::with_capacity(canonical_retained.len());
    for root_id in ordered_roots {
        let mut active = HashSet::new();
        if let Some(tree) = build_subtree(
            root_id,
            0,
            &graph,
            &item_visibility,
            &canonical_retained,
            &mut active,
            &mut outline_order,
        ) {
            filtered_trees.push(tree);
        }
    }

    if filtered_trees.len() == 1 {
        let single = filtered_trees.into_iter().next().expect("len == 1");
        Ok((single, outline_order))
    } else {
        for (_, depth) in &mut outline_order {
            *depth += 1;
        }
        let workspace = ModuleTreeNode {
            qualified_name: "<workspace>".to_string(),
            display_name: "workspace".to_string(),
            kind: "Workspace".to_string(),
            item_kind: None,
            visibility: None,
            children: filtered_trees,
        };
        Ok((workspace, outline_order))
    }
}

fn collect_ancestor_graph(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    retained: &HashSet<NodeId>,
) -> anyhow::Result<AncestorGraph> {
    let mut graph = AncestorGraph {
        nodes: HashMap::new(),
        children_by_parent: HashMap::new(),
        roots: HashSet::new(),
        tree_nodes: HashSet::new(),
    };
    for &start in retained {
        walk_ancestors(snap, rtxn, roles, start, &mut graph)?;
    }
    Ok(graph)
}

fn walk_ancestors(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    start: NodeId,
    graph: &mut AncestorGraph,
) -> anyhow::Result<()> {
    let mut cur = start;
    let mut visited: HashSet<NodeId> = HashSet::new();
    loop {
        if !visited.insert(cur) {
            graph.roots.insert(cur);
            return Ok(());
        }
        let Some(kind) = load_node(snap, rtxn, &mut graph.nodes, cur)?.map(|n| n.kind) else {
            return Ok(());
        };
        if kind == NodeKind::Workspace {
            return Ok(());
        }
        graph.tree_nodes.insert(cur);
        if visited.len() >= MAX_ANCESTOR_STEPS {
            graph.roots.insert(cur);
            return Ok(());
        }
        let Some(parent) = resolve_parent_step(snap, rtxn, roles, &mut graph.nodes, cur)? else {
            graph.roots.insert(cur);
            return Ok(());
        };
        graph
            .children_by_parent
            .entry(parent)
            .or_default()
            .insert(cur);
        cur = parent;
    }
}

/// Resolve the canonical parent of `cur`: explicit `parent_id` first, then for
/// parentless non-crate nodes (such as trait-impl members) try their same-crate
/// nominal `trait_impl_self_type`, then fall back to their canonical crate root.
fn resolve_parent_step(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    nodes: &mut HashMap<NodeId, Node>,
    cur: NodeId,
) -> anyhow::Result<Option<NodeId>> {
    let Some((kind, parent_id, crate_id)) =
        load_node(snap, rtxn, nodes, cur)?.map(|node| (node.kind, node.parent_id, node.crate_id))
    else {
        return Ok(None);
    };
    if let Some(raw_parent) = parent_id {
        return canonical_non_workspace_parent(snap, rtxn, roles, nodes, cur, raw_parent);
    }
    if kind == NodeKind::Crate {
        return Ok(None);
    }
    let Some(cur_crate) = crate_id.map(|cid| roles.crate_representative(cid)) else {
        return Ok(None);
    };
    if let Some(self_ty) =
        same_crate_trait_impl_self_type(snap, rtxn, roles, nodes, cur, cur_crate)?
    {
        return Ok(Some(self_ty));
    }
    if cur_crate != cur && load_node(snap, rtxn, nodes, cur_crate)?.is_some() {
        return Ok(Some(cur_crate));
    }
    Ok(None)
}

fn canonical_non_workspace_parent(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    nodes: &mut HashMap<NodeId, Node>,
    cur: NodeId,
    raw_parent: NodeId,
) -> anyhow::Result<Option<NodeId>> {
    let Some(parent_kind) = load_node(snap, rtxn, nodes, raw_parent)?.map(|p| p.kind) else {
        return Ok(None);
    };
    if parent_kind == NodeKind::Workspace {
        return Ok(None);
    }
    let parent_canon = canonical_node_id(roles, raw_parent);
    if parent_canon == cur || load_node(snap, rtxn, nodes, parent_canon)?.is_none() {
        return Ok(None);
    }
    Ok(Some(parent_canon))
}

fn same_crate_trait_impl_self_type(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    nodes: &mut HashMap<NodeId, Node>,
    cur: NodeId,
    cur_crate: NodeId,
) -> anyhow::Result<Option<NodeId>> {
    let Some(raw_self_ty) = rtxn.trait_impl_self_type(cur)? else {
        return Ok(None);
    };
    let self_ty = canonical_node_id(roles, raw_self_ty);
    if self_ty == cur {
        return Ok(None);
    }
    let Some(st_node) = load_node(snap, rtxn, nodes, self_ty)? else {
        return Ok(None);
    };
    let same_crate = st_node.kind != NodeKind::Workspace
        && st_node.crate_id.map(|cid| roles.crate_representative(cid)) == Some(cur_crate);
    Ok(same_crate.then_some(self_ty))
}

/// Remove any root that is already attached as a child of another node, while
/// keeping one deterministic lowest-`NodeId` root for any disconnected cycle.
fn prune_linked_roots(
    roots: &HashSet<NodeId>,
    children_by_parent: &HashMap<NodeId, HashSet<NodeId>>,
) -> HashSet<NodeId> {
    let linked_children: HashSet<NodeId> = children_by_parent.values().flatten().copied().collect();
    let mut kept: HashSet<NodeId> = roots
        .iter()
        .copied()
        .filter(|id| !linked_children.contains(id))
        .collect();
    if kept.len() == roots.len() {
        return kept;
    }

    let mut reachable: HashSet<NodeId> = HashSet::new();
    for &root in &kept {
        mark_reachable(root, children_by_parent, &mut reachable);
    }
    let mut deferred: Vec<NodeId> = roots.difference(&kept).copied().collect();
    deferred.sort();
    for candidate in deferred {
        if !reachable.contains(&candidate) {
            kept.insert(candidate);
            mark_reachable(candidate, children_by_parent, &mut reachable);
        }
    }
    kept
}

fn mark_reachable(
    start: NodeId,
    children_by_parent: &HashMap<NodeId, HashSet<NodeId>>,
    reachable: &mut HashSet<NodeId>,
) {
    let mut queue = VecDeque::from([start]);
    while let Some(id) = queue.pop_front() {
        if !reachable.insert(id) {
            continue;
        }
        if let Some(children) = children_by_parent.get(&id) {
            queue.extend(children.iter().copied());
        }
    }
}

fn collect_item_visibility(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    graph: &AncestorGraph,
) -> anyhow::Result<HashMap<NodeId, String>> {
    let declared_targets: HashSet<NodeId> = graph
        .tree_nodes
        .iter()
        .copied()
        .filter(|id| {
            graph
                .nodes
                .get(id)
                .is_some_and(|node| matches!(node.kind, NodeKind::Item | NodeKind::Module))
        })
        .collect();
    if declared_targets.is_empty() {
        return Ok(HashMap::new());
    }
    declared_visibility_map(snap, rtxn, &declared_targets)
}

fn load_node<'a>(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    cache: &'a mut HashMap<NodeId, Node>,
    id: NodeId,
) -> anyhow::Result<Option<&'a Node>> {
    if !cache.contains_key(&id) {
        let Some(node) = snap.node(rtxn, id)? else {
            return Ok(None);
        };
        cache.insert(id, node);
    }
    Ok(cache.get(&id))
}

fn root_sort_key(nodes: &HashMap<NodeId, Node>, id: NodeId) -> (&str, u8, NodeId) {
    let node = nodes.get(&id);
    let qn = node.map_or("", |n| n.qualified_name.as_str());
    let target_rank = crate_target_kind_rank(node.and_then(|n| n.crate_target_kind.as_deref()));
    (qn, target_rank, id)
}

fn child_sort_key(nodes: &HashMap<NodeId, Node>, id: NodeId) -> (&str, &str, NodeId) {
    let node = nodes.get(&id);
    let display = node.map_or("", |n| n.display_name.as_str());
    let qn = node.map_or("", |n| n.qualified_name.as_str());
    (display, qn, id)
}

fn build_subtree(
    node_id: NodeId,
    depth: usize,
    graph: &AncestorGraph,
    item_visibility: &HashMap<NodeId, String>,
    retained: &HashSet<NodeId>,
    active: &mut HashSet<NodeId>,
    outline_order: &mut Vec<(NodeId, usize)>,
) -> Option<ModuleTreeNode> {
    let node = graph.nodes.get(&node_id)?;
    if !active.insert(node_id) {
        return None;
    }
    if retained.contains(&node_id) {
        outline_order.push((node_id, depth));
    }
    let mut child_ids: Vec<NodeId> = graph
        .children_by_parent
        .get(&node_id)
        .into_iter()
        .flatten()
        .copied()
        .collect();
    child_ids
        .sort_by(|a, b| child_sort_key(&graph.nodes, *a).cmp(&child_sort_key(&graph.nodes, *b)));
    let children: Vec<ModuleTreeNode> = child_ids
        .into_iter()
        .filter_map(|child_id| {
            build_subtree(
                child_id,
                depth + 1,
                graph,
                item_visibility,
                retained,
                active,
                outline_order,
            )
        })
        .collect();
    active.remove(&node_id);

    let item_kind_label = node
        .item_kind
        .map(|k| format!("Item.{}", item_kind_display_label(k)));
    let visibility = match node.kind {
        NodeKind::Item | NodeKind::Module => item_visibility.get(&node_id).cloned(),
        _ => node.visibility.clone(),
    };
    Some(ModuleTreeNode {
        qualified_name: node.qualified_name.clone(),
        display_name: node.display_name.clone(),
        kind: node_kind_label(node, item_kind_display_label),
        item_kind: item_kind_label,
        visibility,
        children,
    })
}

#[cfg(test)]
#[path = "../tests/hierarchy-tests.rs"]
mod tests;
