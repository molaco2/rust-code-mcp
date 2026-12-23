//! Structured `#[derive(...)]` trait matching for `discover(by_attribute)`.

use rmc_graph_model::{NodeId, NodeKind};
use rmc_graph_query::model::ItemWithAttribute;
use rmc_graph_query::prelude::SnapshotSurfaceExt;
use rmc_graph_roles::RoleMap;
use rmc_graph_store::OpenedSnapshot;
use std::collections::{BTreeSet, HashMap};

/// Parsed trait requirements for matching inside `#[derive(...)]` attribute lists.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DeriveQuery<'a>(Vec<&'a str>);

impl<'a> DeriveQuery<'a> {
    /// Parses a bare trait name/path (`Resource`, `bevy::prelude::Resource`) or a closed
    /// `derive(...)` / `#[derive(...)]` pattern into required derive trait paths.
    pub(crate) fn parse(pattern: &'a str) -> Option<Self> {
        let trimmed = pattern.trim();
        let body = match unwrap_attr(trimmed) {
            Some(inner) => inner,
            None if is_path_only(trimmed) => return Some(Self(vec![trimmed])),
            None => trimmed,
        };
        Some(Self(derive_list_args(body)?))
    }
}

/// Runs `snap.items_with_attribute_in` and augments it with items whose `#[derive(...)]`
/// attributes satisfy `pattern`, upgrading `"doc"` hits to `"attr"` when an item carries both.
pub(crate) fn items_with_attribute_in(
    snap: &OpenedSnapshot,
    compilations: &BTreeSet<NodeId>,
    roles: &RoleMap,
    pattern: &str,
) -> anyhow::Result<Vec<ItemWithAttribute>> {
    let base_rows = snap.items_with_attribute_in(compilations, pattern)?;
    let Some(query) = DeriveQuery::parse(pattern).filter(|_| !compilations.is_empty()) else {
        return Ok(base_rows);
    };
    let mut deduped: HashMap<NodeId, ItemWithAttribute> = base_rows
        .into_iter()
        .map(|row| (roles.representative(row.target), row))
        .collect();
    let rtxn = snap.read_txn()?;
    for entry in rtxn.nodes()? {
        let (id, node) = entry?;
        if node.kind != NodeKind::Item
            || !node.crate_id.is_some_and(|cid| compilations.contains(&cid))
        {
            continue;
        }
        let Some(matched) = node
            .attributes
            .iter()
            .find(|attr| attribute_matches_derive(attr, &query))
        else {
            continue;
        };
        let rep = roles.representative(id);
        if deduped
            .get(&rep)
            .is_none_or(|cur| cur.match_location != "attr" || (cur.target != rep && id == rep))
        {
            deduped.insert(
                rep,
                ItemWithAttribute {
                    target: id,
                    qualified_name: node.qualified_name,
                    item_kind: node.item_kind,
                    matched_attribute: matched.clone(),
                    match_location: "attr".to_owned(),
                    file: node.file,
                    span: node.span,
                },
            );
        }
    }
    let mut out: Vec<ItemWithAttribute> = deduped.into_values().collect();
    out.sort_by(|a, b| {
        a.qualified_name
            .cmp(&b.qualified_name)
            .then_with(|| a.target.cmp(&b.target))
    });
    Ok(out)
}

pub(crate) fn attribute_matches_derive(attr: &str, query: &DeriveQuery<'_>) -> bool {
    let Some(args) = unwrap_attr(attr).and_then(derive_list_args) else {
        return false;
    };
    query
        .0
        .iter()
        .all(|req| args.iter().any(|arg| path_matches(arg, req)))
}

fn derive_list_args(body: &str) -> Option<Vec<&str>> {
    let (head, rest) = body.trim().split_once('(')?;
    if !path_matches(head.trim(), "derive") {
        return None;
    }
    let inner = rest.trim_end().strip_suffix(')')?;
    let args: Vec<&str> = inner
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();
    (!args.is_empty() && args.iter().all(|item| is_path_only(item))).then_some(args)
}

fn unwrap_attr(text: &str) -> Option<&str> {
    let inner = text
        .strip_prefix("#![")
        .or_else(|| text.strip_prefix("#["))?;
    Some(inner.strip_suffix(']').unwrap_or(inner).trim())
}

fn is_path_only(pat: &str) -> bool {
    let stripped = pat.trim_start_matches("::");
    !stripped.is_empty()
        && stripped.split("::").all(|seg| {
            let ident = seg.strip_prefix("r#").unwrap_or(seg);
            !ident.is_empty() && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

fn path_matches(candidate: &str, pattern: &str) -> bool {
    let candidate = candidate.trim().trim_start_matches("::");
    let pattern = pattern.trim().trim_start_matches("::");
    if candidate.is_empty() || pattern.is_empty() {
        return false;
    }
    candidate == pattern
        || candidate
            .strip_suffix(pattern)
            .is_some_and(|prefix| prefix.ends_with("::"))
}

#[cfg(test)]
#[path = "../tests/attribute_match_tests.rs"]
mod tests;
