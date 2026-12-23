//! Enclosing-owner resolution for incoming references (`show_callers(include_references=true)`
//! and `follow_trail(references)`).

use std::collections::{BTreeSet, HashMap};

use rmc_graph_model::labels::{reference_kind_label, usage_category_label};
use rmc_graph_model::{ItemKind, Node, NodeId, NodeKind, Usage};
use rmc_graph_query::model::EnrichedCallSite;
use rmc_graph_roles::{RoleMap, SiteKey};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};

use super::navigate::ViewError;

/// Per-`(SiteKey, owner_qualified_name)` compilation crates and representative callable `NodeId`s.
pub(crate) type CallerSiteMeta =
    HashMap<(SiteKey, Option<String>), (BTreeSet<NodeId>, BTreeSet<NodeId>)>;

fn crate_node_of(
    txn: &GraphReadTxn<'_>,
    node: Option<&Node>,
    fallback_crate: Option<NodeId>,
) -> Result<Option<Node>, ViewError> {
    let crate_id = match node {
        Some(node) if node.crate_id.is_some() => node.crate_id,
        Some(node) => txn
            .dependency_origin(node.id)?
            .map(|origin| origin.compilation),
        None => None,
    }
    .or(fallback_crate);
    match crate_id {
        Some(id) => Ok(txn.node(id)?),
        None => Ok(None),
    }
}

fn target_kind_of(node: Option<&Node>, crate_node: Option<&Node>) -> Option<String> {
    node.and_then(|n| n.crate_target_kind.clone())
        .or_else(|| crate_node.and_then(|n| n.crate_target_kind.clone()))
}

/// Innermost snapshot `NodeKind::Item` containing `usage` in its compilation.
///
/// When `callable_only` is true, only `ItemKind::is_callable` nodes qualify; otherwise a callable
/// wins ties over a non-callable with the exact same span.
fn enclosing_item_for_usage(
    snap: &OpenedSnapshot,
    txn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    usage: &Usage,
    callable_only: bool,
) -> Result<Option<(NodeId, bool)>, ViewError> {
    let Some(entries) = snap.span_index().get(&usage.file) else {
        return Ok(None);
    };
    let compilation = roles.crate_of_node(usage.consumer_module);
    let mut best: Option<(u32, bool, NodeId)> = None;
    for &(start, end, id) in entries {
        if start > usage.start || usage.end > end {
            continue;
        }
        let Some(node) = txn.node(id)? else {
            continue;
        };
        if node.kind != NodeKind::Item || (compilation.is_some() && node.crate_id != compilation) {
            continue;
        }
        let is_callable = node.item_kind.is_some_and(ItemKind::is_callable);
        if callable_only && !is_callable {
            continue;
        }
        let key = (end.saturating_sub(start), !is_callable, id);
        if best.is_none_or(|current| key < current) {
            best = Some(key);
        }
    }
    Ok(best.map(|(_, non_callable, id)| (id, !non_callable)))
}

/// Resolve the effective graph owner of `usage` as `(owner_id, callable_owner)`:
/// `usage.consumer_function`, else innermost enclosing `Item`, else `usage.consumer_module`.
pub(crate) fn resolve_usage_owner(
    snap: &OpenedSnapshot,
    txn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    usage: &Usage,
) -> Result<(NodeId, Option<NodeId>), ViewError> {
    if let Some(fn_id) = usage.consumer_function {
        return Ok((fn_id, Some(fn_id)));
    }
    if let Some((item_id, is_callable)) = enclosing_item_for_usage(snap, txn, roles, usage, false)?
    {
        return Ok((item_id, is_callable.then_some(item_id)));
    }
    Ok((usage.consumer_module, None))
}

/// Populate `usage.consumer_function` from `snap.span_index()` when a real enclosing callable item
/// contains the reference span, leaving non-callable and unmodeled trait-impl sites as `None`.
pub(crate) fn recover_enclosing_callables(
    snap: &OpenedSnapshot,
    roles: &RoleMap,
    usages: &mut [Usage],
) -> Result<(), ViewError> {
    if usages.iter().all(|usage| usage.consumer_function.is_some()) {
        return Ok(());
    }
    let txn = snap.read_txn()?;
    for usage in usages {
        if usage.consumer_function.is_none()
            && let Some((callable_id, _)) =
                enclosing_item_for_usage(snap, &txn, roles, usage, true)?
        {
            usage.consumer_function = Some(callable_id);
        }
    }
    Ok(())
}

/// Whether `owner_id` (falling back to `consumer_module`) belongs to `crate_qualified`.
pub(crate) fn owner_matches_crate(
    txn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    owner_id: NodeId,
    consumer_module: NodeId,
    crate_qualified: &str,
) -> Result<bool, ViewError> {
    let owner_node = txn.node(owner_id)?;
    let crate_node = crate_node_of(
        txn,
        owner_node.as_ref(),
        roles.crate_of_node(consumer_module),
    )?;
    Ok(crate_node.is_some_and(|node| node.qualified_name == crate_qualified))
}

/// Collect all incoming usages of `target` (and its compilation copies) as caller rows for
/// `show_callers(include_references=true)`, consistent with `follow_trail(references)` while
/// respecting `caller_crate` and recording compilation crates for role filtering.
pub(crate) fn collect_incoming_reference_sites(
    snap: &OpenedSnapshot,
    target: NodeId,
    roles: &RoleMap,
    caller_crate: Option<&str>,
) -> Result<(Vec<EnrichedCallSite>, CallerSiteMeta), ViewError> {
    let txn = snap.read_txn()?;
    let mut sites = Vec::new();
    let mut meta: CallerSiteMeta = HashMap::new();
    for copy in roles.copies_of(target) {
        let callee_node = txn.node(copy)?;
        let callee_crate = crate_node_of(&txn, callee_node.as_ref(), None)?;
        let callee_qualified_name = callee_node
            .as_ref()
            .map(|node| node.qualified_name.clone())
            .unwrap_or_default();
        let callee_target_kind = target_kind_of(callee_node.as_ref(), callee_crate.as_ref());
        for entry in snap.usages_for_target(&txn, copy)? {
            let usage = entry?;
            let (owner_id, callable_owner) = resolve_usage_owner(snap, &txn, roles, &usage)?;
            let owner_node = txn.node(owner_id)?;
            let owner_crate = crate_node_of(
                &txn,
                owner_node.as_ref(),
                roles.crate_of_node(usage.consumer_module),
            )?;
            if let Some(crate_qualified) = caller_crate
                && owner_crate.as_ref().map(|n| n.qualified_name.as_str()) != Some(crate_qualified)
            {
                continue;
            }
            let caller_qualified_name = owner_node.as_ref().map(|node| node.qualified_name.clone());
            let caller_target_kind = target_kind_of(owner_node.as_ref(), owner_crate.as_ref());
            let key = (
                roles.site_key(&usage.file, (usage.start, usage.end)),
                caller_qualified_name.clone(),
            );
            let (site_crates, rep_ids) = meta.entry(key).or_default();
            if let Some(crate_id) = roles.crate_of_node(usage.consumer_module) {
                site_crates.insert(crate_id);
            }
            if let Some(fn_id) = callable_owner {
                rep_ids.insert(roles.representative(fn_id));
            }
            sites.push(EnrichedCallSite {
                caller_qualified_name,
                caller_target_kind,
                callee_qualified_name: callee_qualified_name.clone(),
                callee_target_kind: callee_target_kind.clone(),
                file: usage.file,
                start: usage.start,
                end: usage.end,
                category: usage_category_label(usage.category).to_string(),
                reference_kind: reference_kind_label(usage.reference_kind).to_string(),
            });
        }
    }
    Ok((sites, meta))
}

#[cfg(test)]
#[path = "../tests/reference_owners_tests.rs"]
mod tests;
