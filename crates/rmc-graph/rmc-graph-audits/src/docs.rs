//! Phase 8 — `missing_docs_audit`.
//!
//! Pure read-side query: enumerate `pub` Items whose `node.attributes` carry
//! no `///` doc-comment line. Visibility lives on the declaring `Binding`
//! (not on the Item Node), so we pre-build a target → BindingVisibility map
//! by walking `bindings_by_id` once, mirroring the pattern in
//! `queries::module_tree_for_crate`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;

use rmc_graph_model::{BindingKind, BindingVisibility, ItemKind, Node, NodeId, NodeKind};
use rmc_graph_roles::{CodeRole, RoleMap};
use rmc_graph_store::OpenedSnapshot;

use crate::syntax::{coalesce_source_instances, narrow_to_admitted, selected_compilation_ids};

#[derive(Debug, Clone)]
pub struct DocsAuditOpts {
    pub crate_id_filter: Option<NodeId>,
    pub kind_filter: HashSet<ItemKind>,
    pub skip_test_items: bool,
    /// Read only the compilations of the crate filter that this set holds (`None`: all of them).
    pub admitted: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, Clone)]
pub struct MissingDocsFinding {
    pub target: NodeId,
    pub qualified_name: String,
    pub item_kind: ItemKind,
    pub visibility: String,
    pub file: Option<String>,
    pub span: Option<(u32, u32)>,
}

/// Co-located sort order label for [`missing_docs_audit`] (`15 I-13`).
pub const ORDER_BY: &str = "file_then_span";

pub fn missing_docs_audit(
    snap: &OpenedSnapshot,
    opts: DocsAuditOpts,
) -> Result<Vec<MissingDocsFinding>> {
    let role_map = RoleMap::for_snapshot(snap)?;
    let rtxn = snap.read_txn()?;
    let nodes = rtxn.nodes()?.collect::<Result<BTreeMap<NodeId, Node>>>()?;
    let selected_compilations = narrow_to_admitted(
        selected_compilation_ids(&nodes, opts.crate_id_filter)?,
        opts.admitted.as_ref(),
    );

    // Pass 1: collect candidate Items (NodeKind::Item, optional crate filter,
    // kind filter, optional test-role filter). Drop the iterator borrow before
    // walking bindings_by_id.
    let mut candidates: Vec<(NodeId, Node)> = Vec::new();
    for (id, node) in &nodes {
        if node.kind != NodeKind::Item {
            continue;
        }
        if !node
            .crate_id
            .is_some_and(|crate_id| selected_compilations.contains(&crate_id))
        {
            continue;
        }
        let Some(kind) = node.item_kind else {
            continue;
        };
        if !opts.kind_filter.contains(&kind) {
            continue;
        }
        if opts.skip_test_items
            && matches!(
                role_map.role_of_node(*id),
                CodeRole::Test | CodeRole::TestSupport
            )
        {
            continue;
        }
        candidates.push((*id, node.clone()));
    }
    let candidates = coalesce_source_instances(&rtxn, &nodes, candidates)?;

    // Pass 2: pre-build a target → BindingVisibility map for the candidate
    // set by walking bindings_by_id once and keeping Declared rows.
    let candidate_ids: HashSet<NodeId> = candidates.iter().map(|(id, _)| *id).collect();
    let mut item_parents: HashMap<NodeId, NodeId> = HashMap::new();
    for (id, node) in &candidates {
        if let Some(parent) = node.parent_id {
            item_parents.insert(*id, parent);
        }
    }
    let mut item_vis: HashMap<NodeId, (BindingVisibility, bool)> = HashMap::new();
    for entry in rtxn.bindings()? {
        let (_id, binding) = entry?;
        if binding.kind != BindingKind::Declared {
            continue;
        }
        if !candidate_ids.contains(&binding.target) {
            continue;
        }
        let parent_match = item_parents
            .get(&binding.target)
            .map(|p| *p == binding.from_module)
            .unwrap_or(false);
        match item_vis.get(&binding.target) {
            None => {
                item_vis.insert(binding.target, (binding.visibility, parent_match));
            }
            Some((_, existing_parent_match)) => {
                if !existing_parent_match && parent_match {
                    item_vis.insert(binding.target, (binding.visibility, parent_match));
                }
            }
        }
    }

    // Pass 3: predicate + finding emission.
    let mut out: Vec<MissingDocsFinding> = Vec::new();
    for (id, mut node) in candidates {
        let vis = match item_vis.get(&id).map(|(v, _)| *v) {
            Some(v) => v,
            // On-point slice 5 (defect `06 I-4`): a method or an associated item of an inherent
            // `impl` has no Declared binding; its written visibility is on the node. A member of a
            // trait or of a trait impl has none (it takes the trait's), so it is not audited.
            None if is_inherent_member(&nodes, &node)
                && node.visibility.as_deref() == Some("pub") =>
            {
                BindingVisibility::Public
            }
            None => continue,
        };
        // Only pure-`pub` (BindingVisibility::Public) is in scope; pub(crate)
        // and friends are internal API per §10 and skipped.
        let vis_str = match vis {
            BindingVisibility::Public => "pub".to_string(),
            BindingVisibility::Private => continue,
            BindingVisibility::Crate(_) => continue,
            BindingVisibility::RestrictedTo(_) => continue,
        };
        node.visibility = Some(vis_str.clone());

        if !is_undocumented_pub_item(&node, &opts.kind_filter) {
            continue;
        }
        let Some(kind) = node.item_kind else {
            continue;
        };
        out.push(MissingDocsFinding {
            target: id,
            qualified_name: node.qualified_name,
            item_kind: kind,
            visibility: vis_str,
            file: node.file,
            span: node.span,
        });
    }

    out.sort_by(|a, b| {
        a.file
            .as_deref()
            .unwrap_or("")
            .cmp(b.file.as_deref().unwrap_or(""))
            .then_with(|| {
                a.span
                    .map(|s| s.0)
                    .unwrap_or(0)
                    .cmp(&b.span.map(|s| s.0).unwrap_or(0))
            })
    });
    Ok(out)
}

/// Predicate: `true` if `node` is a `pub` Item of an in-filter kind that
/// carries no `///` line in `attributes`. Caller is responsible for
/// populating `node.visibility` from the declaring Binding (the Node itself
/// stores `None` for Item visibility).
pub(crate) fn is_undocumented_pub_item(node: &Node, kind_filter: &HashSet<ItemKind>) -> bool {
    if node.kind != NodeKind::Item {
        return false;
    }
    let Some(kind) = node.item_kind else {
        return false;
    };
    if !kind_filter.contains(&kind) {
        return false;
    }
    if node.visibility.as_deref() != Some("pub") {
        return false;
    }
    !node.attributes.iter().any(|a| {
        a.starts_with("///")
            || a.starts_with("/**")
            || a.starts_with("#[doc =")
            || a.starts_with("#[doc=")
    })
}

/// A method, an associated function, or an associated const or type whose parent is a type: a
/// member of an inherent `impl`. Its written `pub` is on the node.
fn is_inherent_member(nodes: &BTreeMap<NodeId, Node>, node: &Node) -> bool {
    matches!(
        node.item_kind,
        Some(
            ItemKind::Method | ItemKind::AssocFunction | ItemKind::AssocConst | ItemKind::AssocType
        )
    ) && node
        .parent_id
        .and_then(|parent| nodes.get(&parent))
        .is_some_and(|parent| {
            matches!(
                parent.item_kind,
                Some(ItemKind::Struct | ItemKind::Enum | ItemKind::Union)
            )
        })
}

/// Default kind set per Phase 8 plan: documentable kinds excluding
/// EnumVariant, AssocConst, AssocType (rarely carry standalone docs). On-point slice 5 adds
/// `AssocFunction`: a `pub fn` of an inherent `impl` with no `self`, next to `Method`.
pub fn default_kind_filter() -> HashSet<ItemKind> {
    let mut s = HashSet::new();
    s.insert(ItemKind::Function);
    s.insert(ItemKind::Struct);
    s.insert(ItemKind::Enum);
    s.insert(ItemKind::Union);
    s.insert(ItemKind::Trait);
    s.insert(ItemKind::TypeAlias);
    s.insert(ItemKind::Const);
    s.insert(ItemKind::Static);
    s.insert(ItemKind::Method);
    s.insert(ItemKind::AssocFunction);
    s
}

#[cfg(test)]
#[path = "../tests/docs_tests.rs"]
mod tests;
