//! Phase 8 — `derive_audit`.
//!
//! Pure read-side query: enumerate Items (Struct / Enum / Union) whose
//! `node.attributes` are missing one or more required derive macros (e.g.
//! every public Struct without `Debug` per §8 "Debug almost always"). When
//! `pub_only` is true, only `pub` Items are reported; when `pub_only` is
//! false, each finding carries its normalized Rust visibility (`pub`,
//! `pub(crate)`, `pub(super)`, `pub(in ...)`, or `private`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;

use rmc_graph_model::{BindingKind, BindingVisibility, ItemKind, Node, NodeId, NodeKind};
use rmc_graph_roles::{CodeRole, RoleMap};
use rmc_graph_store::OpenedSnapshot;

use crate::syntax::{coalesce_source_instances, narrow_to_admitted, selected_compilation_ids};

#[derive(Debug, Clone)]
pub struct DeriveAuditOpts {
    pub crate_id_filter: Option<NodeId>,
    pub kind_filter: HashSet<ItemKind>,
    pub required_derives: HashSet<String>,
    pub pub_only: bool,
    pub skip_test_items: bool,
    /// Read only the compilations of the crate filter that this set holds (`None`: all of them).
    pub admitted: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, Clone)]
pub struct DeriveFinding {
    pub target: NodeId,
    pub qualified_name: String,
    pub item_kind: ItemKind,
    pub visibility: String,
    pub file: Option<String>,
    pub span: Option<(u32, u32)>,
    pub current_derives: Vec<String>,
    pub missing_derives: Vec<String>,
}

/// Co-located sort order label for [`derive_audit`] (`15 I-13`).
pub const ORDER_BY: &str = "file_then_span";

pub fn derive_audit(snap: &OpenedSnapshot, opts: DeriveAuditOpts) -> Result<Vec<DeriveFinding>> {
    let role_map = RoleMap::for_snapshot(snap)?;
    let rtxn = snap.read_txn()?;
    let nodes = rtxn.nodes()?.collect::<Result<BTreeMap<NodeId, Node>>>()?;
    let selected_compilations = narrow_to_admitted(
        selected_compilation_ids(&nodes, opts.crate_id_filter)?,
        opts.admitted.as_ref(),
    );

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

    let manual = manual_trait_impls(&nodes, &selected_compilations);
    let mut out: Vec<DeriveFinding> = Vec::new();
    for (id, mut node) in candidates {
        let binding_vis = item_vis.get(&id).map(|(v, _)| *v);
        let vis_str = resolve_item_visibility(&node, binding_vis, &nodes);
        if opts.pub_only && vis_str != "pub" {
            continue;
        }
        node.visibility = Some(vis_str.clone());

        let Some((current, mut missing)) = missing_required_derives(
            &node,
            &opts.kind_filter,
            opts.pub_only,
            &opts.required_derives,
        ) else {
            continue;
        };
        // On-point slice 5 (defect `06 I-11`): a manual `impl Debug for T` (for example one that
        // redacts a secret) gives the trait as well as a derive does.
        let type_name = node
            .display_name
            .split('<')
            .next()
            .unwrap_or(&node.display_name)
            .to_string();
        if let Some(implemented) =
            crate_name_of(&nodes, &node).and_then(|krate| manual.get(&(krate, type_name)))
        {
            missing.retain(|trait_name| !implemented.contains(trait_name));
        }
        if missing.is_empty() {
            continue;
        }
        let Some(kind) = node.item_kind else {
            continue;
        };
        let mut current_sorted: Vec<String> = current.into_iter().collect();
        current_sorted.sort();
        let mut missing_sorted: Vec<String> = missing.into_iter().collect();
        missing_sorted.sort();
        out.push(DeriveFinding {
            target: id,
            qualified_name: node.qualified_name,
            item_kind: kind,
            visibility: vis_str,
            file: node.file,
            span: node.span,
            current_derives: current_sorted,
            missing_derives: missing_sorted,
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

/// The traits that a hand-written `impl Trait for Type` gives each type, by crate name and type
/// name, read from the names of the impl's members (`m::<Type as path::Trait>::member`). A marker
/// impl with no member (`impl Eq for T {}`) has no node, so it is not seen.
fn manual_trait_impls(
    nodes: &BTreeMap<NodeId, Node>,
    selected: &BTreeSet<NodeId>,
) -> HashMap<(String, String), HashSet<String>> {
    let mut out: HashMap<(String, String), HashSet<String>> = HashMap::new();
    for node in nodes.values() {
        if node.kind != NodeKind::Item
            || node.parent_id.is_some()
            || !node.crate_id.is_some_and(|krate| selected.contains(&krate))
        {
            continue;
        }
        let Some((self_type, trait_name)) = trait_impl_host(&node.qualified_name) else {
            continue;
        };
        let Some(krate) = crate_name_of(nodes, node) else {
            continue;
        };
        out.entry((krate, self_type))
            .or_default()
            .insert(trait_name);
    }
    out
}

/// Resolve the normalized Rust visibility of a candidate item from its stored
/// `node.visibility`, falling back to its declaring [`BindingVisibility`] when
/// `node.visibility` is absent (private items or binding-only snapshots).
pub(crate) fn resolve_item_visibility(
    node: &Node,
    binding_vis: Option<BindingVisibility>,
    nodes: &BTreeMap<NodeId, Node>,
) -> String {
    if let Some(written) = normalize_written_visibility(node.visibility.as_deref()) {
        return written;
    }
    match binding_vis {
        Some(BindingVisibility::Public) => "pub".to_owned(),
        Some(BindingVisibility::Crate(_)) => "pub(crate)".to_owned(),
        Some(BindingVisibility::RestrictedTo(scope_id)) => {
            restricted_visibility(node, scope_id, nodes)
        }
        Some(BindingVisibility::Private) | None => "private".to_owned(),
    }
}

/// Normalize an explicit Rust visibility string (`pub`, `pub(crate)`,
/// `pub(super)`, `pub(in path)`, `pub(self)`, `pub(in self)`) to canonical
/// wire form, mapping `pub(self)` / `pub(in self)` to `"private"`.
pub(crate) fn normalize_written_visibility(raw: Option<&str>) -> Option<String> {
    let written = raw.map(str::trim).filter(|text| !text.is_empty())?;
    let Some(after_pub) = written.strip_prefix("pub") else {
        return Some(written.to_owned());
    };
    let rest = after_pub.trim_start();
    if rest.is_empty() {
        return Some("pub".to_owned());
    }
    let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return Some(written.to_owned());
    };
    let inner = inner.trim();
    match inner {
        "self" => Some("private".to_owned()),
        "crate" => Some("pub(crate)".to_owned()),
        "super" => Some("pub(super)".to_owned()),
        _ => {
            if let Some(after_in) = inner.strip_prefix("in")
                && after_in.starts_with(char::is_whitespace)
            {
                let path: String = after_in.split_whitespace().collect();
                if path == "self" {
                    return Some("private".to_owned());
                }
                if !path.is_empty() {
                    return Some(format!("pub(in {path})"));
                }
            }
            let compact: String = inner.split_whitespace().collect();
            Some(format!("pub({compact})"))
        }
    }
}

fn restricted_visibility(node: &Node, scope_id: NodeId, nodes: &BTreeMap<NodeId, Node>) -> String {
    if node.parent_id == Some(scope_id) {
        return "private".to_owned();
    }
    let Some(scope) = nodes.get(&scope_id) else {
        return "private".to_owned();
    };
    if scope.kind == NodeKind::Crate {
        return "pub(crate)".to_owned();
    }
    let is_crate_root_mod = scope.kind == NodeKind::Module
        && ((scope.crate_id.is_some() && scope.parent_id == scope.crate_id)
            || scope
                .parent_id
                .and_then(|parent| nodes.get(&parent))
                .is_some_and(|parent| parent.kind == NodeKind::Crate));
    let is_parent_mod = node
        .parent_id
        .and_then(|parent| nodes.get(&parent))
        .and_then(|parent| parent.parent_id)
        == Some(scope_id);
    if is_parent_mod && !is_crate_root_mod {
        return "pub(super)".to_owned();
    }
    if is_crate_root_mod {
        return "pub(crate)".to_owned();
    }
    if let Some(crate_name) = crate_name_of(nodes, node)
        && let Some(rest) = scope
            .qualified_name
            .strip_prefix(&format!("{crate_name}::"))
    {
        return format!("pub(in crate::{rest})");
    }
    format!("pub(in {})", scope.qualified_name)
}

/// The name of the crate of `node`.
fn crate_name_of(nodes: &BTreeMap<NodeId, Node>, node: &Node) -> Option<String> {
    node.crate_id
        .and_then(|krate| nodes.get(&krate))
        .map(|krate| krate.qualified_name.clone())
}

/// The self type and the trait of a trait-impl member's qualified name
/// (`m::<ApiKey as fmt::Debug>::fmt` gives `ApiKey` and `Debug`), each its last path segment
/// without generic arguments.
pub(crate) fn trait_impl_host(qualified_name: &str) -> Option<(String, String)> {
    let start = qualified_name.find("::<")? + 3;
    let end = qualified_name.rfind(">::")?;
    let inner = qualified_name.get(start..end)?;
    let (self_type, trait_path) = inner.split_once(" as ")?;
    let last = |path: &str| {
        let bare = path.split('<').next().unwrap_or(path);
        bare.rsplit("::").next().unwrap_or(bare).trim().to_string()
    };
    let (self_type, trait_name) = (last(self_type), last(trait_path));
    (!self_type.is_empty() && !trait_name.is_empty()).then_some((self_type, trait_name))
}

/// Parse all `#[derive(...)]` attribute strings from a Node's attribute list
/// and return the set of derive identifiers (stripped of path qualifiers).
///
/// Handles:
///   - `#[derive(Debug)]`            -> ["Debug"]
///   - `#[derive(Debug, Clone, PartialEq)]` -> ["Debug", "Clone", "PartialEq"]
///   - `#[derive(serde::Serialize)]` -> ["Serialize"]  (leading path stripped)
///   - `#[derive(::std::fmt::Debug)]` -> ["Debug"]     (absolute path stripped)
///   - whitespace and trailing commas tolerated
///
/// Multiple `#[derive(...)]` attributes on one item accumulate.
pub(crate) fn extract_derives(attributes: &[String]) -> HashSet<String> {
    let mut out: HashSet<String> = HashSet::new();
    for raw in attributes {
        let trimmed = raw.trim();
        let Some(rest) = trimmed.strip_prefix("#[derive(") else {
            continue;
        };
        // Find the matching closing `)`; the attribute text ends with `)]`.
        let Some(end) = rest.rfind(")]") else {
            continue;
        };
        let inner = &rest[..end];
        // Drop a trailing `)` if `rfind(")]")` left one (it does for nested
        // close-parens like `#[derive(Foo)]` — `rest = "Foo)"`, `end = 3`).
        let inner = inner.trim_end_matches(')').trim();
        for piece in inner.split(',') {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            let last = match piece.rsplit_once("::") {
                Some((_, tail)) => tail,
                None => piece,
            };
            let last = last.trim();
            if !last.is_empty() {
                out.insert(last.to_string());
            }
        }
    }
    out
}

/// Returns `Some((current_derives, missing_derives))` when `node` should be
/// flagged: it's the right kind, right visibility, and
/// missing at least one required derive. Returns `None` otherwise.
///
/// Caller is responsible for populating normalized `node.visibility` before
/// invocation.
pub(crate) fn missing_required_derives(
    node: &Node,
    kind_filter: &HashSet<ItemKind>,
    pub_only: bool,
    required: &HashSet<String>,
) -> Option<(HashSet<String>, HashSet<String>)> {
    if node.kind != NodeKind::Item {
        return None;
    }
    let kind = node.item_kind?;
    if !kind_filter.contains(&kind) {
        return None;
    }
    if pub_only && node.visibility.as_deref() != Some("pub") {
        return None;
    }
    let current = extract_derives(&node.attributes);
    let missing: HashSet<String> = required.difference(&current).cloned().collect();
    if missing.is_empty() {
        return None;
    }
    Some((current, missing))
}

/// Default kind set per Phase 8 plan: `Struct`, `Enum`, `Union` — the three
/// kinds that accept derive macros.
pub fn default_kind_filter() -> HashSet<ItemKind> {
    let mut s = HashSet::new();
    s.insert(ItemKind::Struct);
    s.insert(ItemKind::Enum);
    s.insert(ItemKind::Union);
    s
}

#[cfg(test)]
#[path = "../tests/derive_tests.rs"]
mod tests;
