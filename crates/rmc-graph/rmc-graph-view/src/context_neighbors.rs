//! Builds focal-node details, exports, and nearby graph locations.

use rmc_graph_model::{ItemKind, Node, NodeId, NodeKind};
use rmc_graph_query::model::EnrichedBinding;
use rmc_graph_query::prelude::*;
use rmc_graph_roles::RoleMap;
use rmc_graph_store::OpenedSnapshot;

use super::map::build_map_pane;
use super::{
    ContextView, ExportsKind, Location, NeighborKind, NeighborSlot, NodePin, Span, ViewOptions,
    child_ids,
};
use crate::location::NavigationTarget;
use crate::navigate::ViewError;

pub(crate) fn build_context_view(
    snap: &OpenedSnapshot,
    focus: Location,
    view_options: &ViewOptions,
) -> Result<ContextView, ViewError> {
    let map_pane = build_map_pane(snap, &focus, view_options)?;
    let focal_node = build_focal_node(snap, &focus)?;
    let neighbors = collect_neighbors(snap, &focus)?;
    let exports = collect_exports(snap, &focus, view_options)?;
    Ok(ContextView::new(
        focus, map_pane, focal_node, neighbors, exports,
    ))
}

fn build_focal_node(snap: &OpenedSnapshot, focus: &Location) -> Result<Option<NodePin>, ViewError> {
    let Some(id) = focus.node_id() else {
        return Ok(None);
    };
    let txn = snap.read_txn()?;
    let Some(node) = txn.node(id)? else {
        return Ok(None);
    };
    let own_file = crate::context::module_own_file(&txn, &snap.manifest().workspace_hash, &node)?;
    drop(txn);
    let signature = snap.function_signature(id)?.map(signature_summary);
    let attributes = if node.kind == NodeKind::Item {
        snap.item_attributes(id)?
    } else {
        node.attributes.clone()
    };
    let pin = NodePin::from_node(id, node, signature, attributes);
    Ok(Some(match own_file {
        Some((file, len)) => pin.with_module_file(file, len),
        None => pin,
    }))
}

fn signature_summary(signature: rmc_graph_model::FunctionSignature) -> String {
    let params = signature
        .params
        .iter()
        .map(|param| {
            if param.name.is_empty() {
                param.ty.clone()
            } else {
                format!("{}: {}", param.name, param.ty)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let prefix = if signature.is_async { "async fn" } else { "fn" };
    if signature.return_type.is_empty() || signature.return_type == "()" {
        format!("{prefix}({params})")
    } else {
        format!("{prefix}({params}) -> {}", signature.return_type)
    }
}

/// Co-located sort order label for [`collect_neighbors`] and [`file_neighbors`] (`15 I-13`).
///
/// Non-file focus groups neighbors by kind rank (modules before items among children, hand-written
/// trait impl members before macro-generated ones, production implementors before tests) while
/// preserving declaration order for `EnumVariant` and `Field` and sorting other kinds by label.
#[must_use]
pub fn neighbors_order_by(focus: &Location) -> &'static str {
    if matches!(focus, Location::File { .. }) {
        "source_order"
    } else {
        "kind_then_declaration_or_name"
    }
}

/// Source-ordered, compilation-deduplicated items of `file` (filtered to `span` when given).
/// Shared between `collect_neighbors` for [`Location::File`] and lightweight file zoom-in so
/// [`crate::navigate::ZOOM_RULE_FILE`] picks stay identical without building a full [`ContextView`].
pub(crate) fn collect_file_neighbors(
    snap: &OpenedSnapshot,
    file: &str,
    span: Option<Span>,
) -> Result<Vec<NeighborSlot>, ViewError> {
    let mut out = file_neighbors(snap, file, span)?;
    let roles = RoleMap::for_snapshot(snap)?;
    for slot in &mut out {
        if let Location::Item(id) = slot.loc {
            slot.loc = Location::Item(roles.representative(id));
        }
    }
    out.dedup_by(|a, b| a.kind == b.kind && a.loc == b.loc && a.label == b.label);
    Ok(out)
}

fn collect_neighbors(
    snap: &OpenedSnapshot,
    focus: &Location,
) -> Result<Vec<NeighborSlot>, ViewError> {
    if let Location::File { file, span } = focus {
        return collect_file_neighbors(snap, file, *span);
    }
    let mut out = match focus {
        Location::Workspace => workspace_neighbors(snap)?,
        Location::Crate(id) | Location::Module(id) => structural_neighbors(snap, *id)?,
        Location::Item(id) | Location::Body { item: id, .. } => item_neighbors(snap, *id)?,
        Location::ExternalSymbol(_) => Vec::new(),
        Location::File { .. } => unreachable!("handled above"),
        Location::Cluster(_) => Vec::new(),
    };
    // On-point slice 3a (proposal 9.1): one row for each item, module or crate, whatever the
    // number of its compilations. A file holds the nodes of every compilation, and the workspace
    // lists a crate and its `cfg(test)` copy: each row names the representative copy, and the
    // dedup below keeps it once.
    let roles = RoleMap::for_snapshot(snap)?;
    for slot in &mut out {
        slot.loc = match &slot.loc {
            Location::Item(id) => Location::Item(roles.representative(*id)),
            Location::Module(id) => Location::Module(roles.representative(*id)),
            Location::Crate(id) => Location::Crate(roles.crate_representative(*id)),
            other => other.clone(),
        };
    }
    // Track 6 (`11 I-11`): hand-written trait-impl members sort ahead of macro-expanded
    // (`__rmc_expansion/`) ones so `neighbor_limit` preserves hand-written trait impls first.
    let generated_trait_impls: std::collections::HashSet<NodeId> = if out
        .iter()
        .any(|slot| slot.kind == NeighborKind::TraitImplMember)
    {
        let txn = snap.read_txn()?;
        let mut generated = std::collections::HashSet::new();
        for slot in &out {
            if slot.kind == NeighborKind::TraitImplMember
                && let Location::Item(id) = slot.loc
                && txn
                    .node(id)?
                    .and_then(|node| node.file)
                    .is_some_and(|file| file.starts_with("__rmc_expansion/"))
            {
                generated.insert(id);
            }
        }
        generated
    } else {
        std::collections::HashSet::new()
    };
    // On-point slice 5b (defects `11 I-2`, `15 I-13`): the items of a file are in source order
    // (by start, as `file_neighbors` gives them), so the zoom pick of a file is its first item.
    // Every other list is sorted by kind, then label.
    // On-point slice 6b (proposal 12, richer answers: neighbours by kind; defect `09 I-3`): the
    // members of the focus (its children, trait-impl members, variants, fields and implementors)
    // and its re-exports come before its siblings, so a cut list keeps them; among children, a
    // module comes before an item (a crate root's submodules are not cut by its many items).
    if !matches!(focus, Location::File { .. }) {
        let module_first = |slot: &NeighborSlot| {
            u8::from(!(slot.kind == NeighborKind::Child && matches!(slot.loc, Location::Module(_))))
        };
        let generated_last = |slot: &NeighborSlot| {
            u8::from(
                slot.kind == NeighborKind::TraitImplMember
                    && matches!(slot.loc, Location::Item(id) if generated_trait_impls.contains(&id)),
            )
        };
        // Enum variants and fields keep their source order (the sort is stable).
        let source_ordered = |slot: &NeighborSlot| {
            matches!(slot.kind, NeighborKind::EnumVariant | NeighborKind::Field)
        };
        // An implementor in test code (a `tests/` file, a `tests` or `test_support` module) comes
        // after the others, so a cut list keeps the production impls.
        let test_last = |slot: &NeighborSlot| {
            let in_test_file = matches!(&slot.loc, Location::File { file, .. }
                if file.starts_with("tests/") || file.contains("/tests/"));
            u8::from(
                slot.kind == NeighborKind::Implementor
                    && (in_test_file
                        || slot.label.contains("::tests::")
                        || slot.label.contains("::test_support::")),
            )
        };
        out.sort_by(|a, b| {
            let by_kind = neighbor_kind_rank(a.kind).cmp(&neighbor_kind_rank(b.kind));
            if by_kind.is_eq() && source_ordered(a) && source_ordered(b) {
                return std::cmp::Ordering::Equal;
            }
            by_kind
                .then_with(|| module_first(a).cmp(&module_first(b)))
                .then_with(|| generated_last(a).cmp(&generated_last(b)))
                .then_with(|| test_last(a).cmp(&test_last(b)))
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| location_key(&a.loc).cmp(&location_key(&b.loc)))
        });
    }
    out.dedup_by(|a, b| a.kind == b.kind && a.loc == b.loc && a.label == b.label);
    Ok(out)
}

fn workspace_neighbors(snap: &OpenedSnapshot) -> Result<Vec<NeighborSlot>, ViewError> {
    let txn = snap.read_txn()?;
    let mut out = Vec::new();
    for entry in txn.nodes()? {
        let (id, node) = entry?;
        if node.kind != NodeKind::Crate {
            continue;
        }
        out.push(NeighborSlot::new(
            node.qualified_name,
            Location::Crate(id),
            NeighborKind::Child,
            None,
        ));
    }
    Ok(out)
}

fn structural_neighbors(snap: &OpenedSnapshot, id: NodeId) -> Result<Vec<NeighborSlot>, ViewError> {
    let txn = snap.read_txn()?;
    let mut out = Vec::new();
    let node_kind = txn.node(id)?.map(|node| node.kind);
    if let Some(node) = txn.node(id)?
        && let Some(parent_id) = node.parent_id
        && let Some(parent) = txn.node(parent_id)?
    {
        out.push(NeighborSlot::new(
            parent.qualified_name.clone(),
            location_for_node(parent_id, &parent),
            NeighborKind::Parent,
            parent.item_kind,
        ));
    }

    for child_id in child_ids(&txn, id)? {
        let Some(child) = txn.node(child_id)? else {
            continue;
        };
        out.push(NeighborSlot::new(
            child.qualified_name.clone(),
            location_for_node(child_id, &child),
            NeighborKind::Child,
            child.item_kind,
        ));
    }
    drop(txn);
    if node_kind == Some(NodeKind::Module) {
        out.extend(module_import_neighbors(snap, id)?);
    }
    Ok(out)
}

/// The label of an `extern crate` binding (`BindingKind::ExternCrateImport`).
const EXTERN_CRATE_IMPORT: &str = "ExternCrateImport";

/// On-point slice 5b (defects `09 I-7`, `10 I-7`, `11 I-12`): a binding of the extern prelude of
/// a crate root. The graph models each Cargo dependency as a `pub(crate)` `extern crate` binding
/// of the crate root, so that a bare `serde::…` path resolves in the crate. No source line
/// declares it, and the root does not make it visible as its own name (`crate::serde` does not
/// resolve), so it is no export and no import neighbour of the root. A written `extern crate x;`
/// is private to its module, so it was never an export; a written `pub(crate) extern crate x;`
/// at a crate root looks the same as the prelude and is left out too (accepted cost).
fn is_extern_prelude(binding: &EnrichedBinding, crate_root: bool) -> bool {
    crate_root && binding.kind == EXTERN_CRATE_IMPORT && binding.visibility == "pub(crate)"
}

/// Whether `module_id` is the root module of a crate (its parent is the crate node).
fn is_crate_root(snap: &OpenedSnapshot, module_id: NodeId) -> Result<bool, ViewError> {
    let txn = snap.read_txn()?;
    let Some(parent) = txn.node(module_id)?.and_then(|node| node.parent_id) else {
        return Ok(false);
    };
    Ok(txn
        .node(parent)?
        .is_some_and(|parent| parent.kind == NodeKind::Crate))
}

/// Resolve the target node of a [`rmc_graph_query::model::ModuleDependency`] by its qualified name
/// and kind.
///
/// Prefers [`OpenedSnapshot::lookup_by_qualified_name`]; when that returns `None` because a crate
/// root holds both a local child module (`mod config;`) and an `extern crate` prelude binding of
/// the same name (`extern crate config`), falls back to the canonical node index
/// (`lookup_all_by_qualified_name`) filtered by `target_kind` and coalesced to the source-equivalent
/// representative.
pub(crate) fn resolve_dependency_node(
    snap: &OpenedSnapshot,
    target_module: &str,
    target_kind: &str,
) -> Result<Option<(NodeId, Node)>, ViewError> {
    if let Some(found) = snap.lookup_by_qualified_name(target_module)? {
        return Ok(Some(found));
    }
    let all = snap.lookup_all_by_qualified_name(target_module)?;
    if all.is_empty() {
        return Ok(None);
    }
    let expected_kind = match target_kind {
        "Module" => Some(NodeKind::Module),
        "Crate" => Some(NodeKind::Crate),
        "ExternalSymbol" => Some(NodeKind::ExternalSymbol),
        "Workspace" => Some(NodeKind::Workspace),
        _ => Some(NodeKind::Item),
    };
    let mut matched: Vec<(NodeId, Node)> = match expected_kind {
        Some(kind) => all
            .iter()
            .filter(|(_, node)| node.kind == kind)
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    if matched.is_empty() {
        matched = all;
    }
    if matched.len() == 1 {
        return Ok(matched.into_iter().next());
    }
    let txn = snap.read_txn()?;
    Ok(snap
        .source_equivalent_representative(&txn, &matched)?
        .or_else(|| matched.into_iter().next()))
}

fn module_import_neighbors(
    snap: &OpenedSnapshot,
    module_id: NodeId,
) -> Result<Vec<NeighborSlot>, ViewError> {
    // The targets of the extern prelude of a crate root: a dependency that only the prelude
    // imports is no import neighbour (slice 5b).
    let prelude: std::collections::HashSet<String> = if is_crate_root(snap, module_id)? {
        snap.enrich_bindings(snap.imports_of(module_id)?)?
            .into_iter()
            .filter(|binding| is_extern_prelude(binding, true))
            .filter_map(|binding| binding.target)
            .collect()
    } else {
        std::collections::HashSet::new()
    };
    let mut out = Vec::new();
    for dependency in snap.module_dependencies(module_id)? {
        let prelude_imports: usize = dependency
            .symbols
            .iter()
            .filter(|symbol| {
                prelude.contains(&symbol.target_qualified)
                    && symbol
                        .binding_kinds
                        .iter()
                        .all(|kind| kind == EXTERN_CRATE_IMPORT)
            })
            .map(|symbol| symbol.import_count)
            .sum();
        if dependency.import_count <= prelude_imports {
            continue;
        }
        let Some((target_id, target_node)) =
            resolve_dependency_node(snap, &dependency.target_module, &dependency.target_kind)?
        else {
            continue;
        };
        out.push(NeighborSlot::new(
            dependency.target_module,
            location_for_node(target_id, &target_node),
            NeighborKind::Import,
            target_node.item_kind,
        ));
    }
    Ok(out)
}

/// Proven parent of a trait-impl member (`11 I-11`).
///
/// Queries the schema-44 `TRAIT_IMPL_SELF_TYPES_BY_MEMBER` side table first so same-named types
/// across sibling modules (`a::Widget` vs `b::Widget`) are never conflated by bare last-segment
/// name matching. Falls back to the enclosing module/crate only when the impl self type is
/// external or non-nominal (`impl Trait for [u8]`).
pub(crate) fn impl_member_parent(
    snap: &OpenedSnapshot,
    node: &Node,
) -> Result<Option<(NodeId, Node)>, ViewError> {
    if node.kind != NodeKind::Item || node.parent_id.is_some() {
        return Ok(None);
    }
    let txn = snap.read_txn()?;
    if let Some(self_type_id) = txn.trait_impl_self_type(node.id)? {
        let roles = RoleMap::for_snapshot(snap)?;
        let owner_id = roles.representative(self_type_id);
        if let Some(found) = txn.node(owner_id)? {
            return Ok(Some((owner_id, found)));
        }
        if let Some(found) = txn.node(self_type_id)? {
            return Ok(Some((self_type_id, found)));
        }
    }
    drop(txn);
    let Some((module, _)) = impl_member_host(&node.qualified_name) else {
        return Ok(None);
    };
    Ok(snap
        .lookup_by_qualified_name(module)?
        .filter(|(_, found)| matches!(found.kind, NodeKind::Module | NodeKind::Crate)))
}

/// Proven trait-impl members whose nominal self type is `id` (or any of its compilation copies),
/// read from schema-44 `TRAIT_IMPL_MEMBERS_BY_SELF_TYPE` (`11 I-11`). Deduplicates copies onto
/// their representative `NodeId` in O(degree), with zero bare-name matching.
fn type_trait_impl_members(
    snap: &OpenedSnapshot,
    id: NodeId,
) -> Result<Vec<NeighborSlot>, ViewError> {
    let roles = RoleMap::for_snapshot(snap)?;
    let txn = snap.read_txn()?;
    let mut seen = std::collections::BTreeSet::new();
    for copy in roles.copies_of(id) {
        for member_id in txn.trait_impl_members_of(copy)? {
            seen.insert(roles.representative(member_id));
        }
    }
    let mut out = Vec::with_capacity(seen.len());
    for member_id in seen {
        let Some(member) = txn.node(member_id)? else {
            continue;
        };
        if member.kind != NodeKind::Item {
            continue;
        }
        out.push(NeighborSlot::new(
            member.qualified_name.clone(),
            location_for_node(member_id, &member),
            NeighborKind::TraitImplMember,
            member.item_kind,
        ));
    }
    Ok(out)
}

/// The module that holds the impl of a trait-impl member `item` (on-point slice 5b): the
/// member has no parent node, so the coverage of its view reads this module. `None` for any
/// other node.
pub fn impl_member_module(snap: &OpenedSnapshot, item: NodeId) -> Option<NodeId> {
    let txn = snap.read_txn().ok()?;
    let node = txn.node(item).ok()??;
    drop(txn);
    if node.kind != NodeKind::Item || node.parent_id.is_some() {
        return None;
    }
    let (module, _) = impl_member_host(&node.qualified_name)?;
    let (id, found) = snap.lookup_by_qualified_name(module).ok()??;
    match found.kind {
        NodeKind::Module => Some(id),
        NodeKind::Crate => snap.find_root_module_of(id).ok()?,
        _ => None,
    }
}

/// The module path and the self type of a trait-impl member's qualified name:
/// `m::<Type<T> as path::Trait>::f` gives `m` and `Type` (its last segment, without generic
/// arguments or a reference). The self type is `None` when it is no plain path (`[u8]`).
pub(crate) fn impl_member_host(qualified_name: &str) -> Option<(&str, Option<&str>)> {
    let open = qualified_name.find("::<")?;
    let close = qualified_name.rfind(">::")?;
    let inner = qualified_name.get(open + 3..close)?;
    let (self_type, _) = inner.split_once(" as ")?;
    let bare = self_type.split('<').next().unwrap_or(self_type);
    let last = bare
        .rsplit("::")
        .next()
        .and_then(|segment| segment.split_whitespace().last())
        .map(|segment| segment.trim_start_matches(['&', '*', '(']))
        .filter(|segment| {
            !segment.is_empty() && segment.chars().all(|c| c.is_alphanumeric() || c == '_')
        });
    Some((&qualified_name[..open], last))
}

fn item_neighbors(snap: &OpenedSnapshot, id: NodeId) -> Result<Vec<NeighborSlot>, ViewError> {
    let txn = snap.read_txn()?;
    let Some(node) = txn.node(id)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    if let Some(parent_id) = node.parent_id {
        if let Some(parent) = txn.node(parent_id)? {
            out.push(NeighborSlot::new(
                parent.qualified_name.clone(),
                location_for_node(parent_id, &parent),
                NeighborKind::Parent,
                parent.item_kind,
            ));
        }
        for sibling_id in child_ids(&txn, parent_id)? {
            if sibling_id == id {
                continue;
            }
            let Some(sibling) = txn.node(sibling_id)? else {
                continue;
            };
            out.push(NeighborSlot::new(
                sibling.qualified_name.clone(),
                location_for_node(sibling_id, &sibling),
                NeighborKind::Sibling,
                sibling.item_kind,
            ));
        }
    }
    drop(txn);
    if node.parent_id.is_none()
        && let Some((parent_id, parent)) = impl_member_parent(snap, &node)?
    {
        out.push(NeighborSlot::new(
            parent.qualified_name.clone(),
            location_for_node(parent_id, &parent),
            NeighborKind::Parent,
            parent.item_kind,
        ));
    }

    if node.item_kind == Some(ItemKind::Enum) {
        // On-point slice 6b: in declaration order (by span), as the source lists them.
        let txn = snap.read_txn()?;
        let mut variants = snap
            .enum_variants(id)?
            .into_iter()
            .map(|variant| {
                let start = txn
                    .node(variant.id)
                    .ok()
                    .flatten()
                    .and_then(|node| node.span)
                    .map_or(u32::MAX, |(start, _)| start);
                (start, variant)
            })
            .collect::<Vec<_>>();
        drop(txn);
        variants.sort_by_key(|(start, _)| *start);
        for (_, variant) in variants {
            out.push(NeighborSlot::new(
                variant.qualified_name.clone(),
                Location::Item(variant.id),
                NeighborKind::EnumVariant,
                variant.item_kind,
            ));
        }
    }
    // On-point slice 6b (proposal 12, richer answers: neighbours by kind; defect `09 I-3`): the
    // members of the item. Its children (a trait's items, a type's inherent methods; an enum's
    // variants are the rows above), the fields of a struct or union, and the impls of a trait.
    {
        let txn = snap.read_txn()?;
        for child_id in child_ids(&txn, id)? {
            let Some(child) = txn.node(child_id)? else {
                continue;
            };
            if child.item_kind == Some(ItemKind::EnumVariant) {
                continue;
            }
            out.push(NeighborSlot::new(
                child.qualified_name.clone(),
                location_for_node(child_id, &child),
                NeighborKind::Child,
                child.item_kind,
            ));
        }
    }
    if matches!(
        node.item_kind,
        Some(
            ItemKind::Struct
                | ItemKind::Enum
                | ItemKind::Union
                | ItemKind::TypeAlias
                | ItemKind::ForeignType
        )
    ) {
        out.extend(type_trait_impl_members(snap, id)?);
    }
    if matches!(node.item_kind, Some(ItemKind::Struct | ItemKind::Union)) {
        out.extend(struct_fields(snap, &node));
    }
    if node.item_kind == Some(ItemKind::Trait) {
        out.extend(trait_implementors(snap, id)?);
    }
    if let Ok(chain) = snap.re_export_chain(id) {
        // One row for each re-exported name: the `cfg(test)` copy of a module makes the same
        // `pub use` again. The row gives the kind of the re-exported item; its location is the
        // module that holds the `pub use` (output-9 step 4).
        let mut labels = std::collections::HashSet::new();
        for link in chain.links {
            let label = format!("{}::{}", link.from_module_qualified_name, link.visible_name);
            if !labels.insert(label.clone()) {
                continue;
            }
            out.push(NeighborSlot::new(
                label,
                Location::Module(link.from_module),
                NeighborKind::Reexport,
                node.item_kind,
            ));
        }
    }
    Ok(out)
}

/// The line `line` (1-based) of `file` as a byte span, from the snapshot's checked line table.
fn line_span(snap: &OpenedSnapshot, file: &str, line: u32) -> Option<Span> {
    let ranges = snap.line_text_ranges(file).ok()?;
    let (start, end) = *ranges.get(line.checked_sub(1)? as usize)?;
    Some(Span::new(start, end.max(start + 1)))
}

/// The fields of a struct or union `node`, as `field` rows: `<type>::<field>` (a tuple field by
/// its index), at the line of the field. Read from the item's source text when the file is the
/// one the snapshot was built from, and parsed with `syn`; no row when the text cannot be read or
/// parsed (the graph has no field nodes).
fn struct_fields(snap: &OpenedSnapshot, node: &Node) -> Vec<NeighborSlot> {
    let (Some(file), Some((start, end))) = (node.file.as_deref(), node.span) else {
        return Vec::new();
    };
    let Some(text) = crate::body::snapshot_text(snap, file, start, end) else {
        return Vec::new();
    };
    let fields = match node.item_kind {
        Some(ItemKind::Union) => syn::parse_str::<syn::ItemUnion>(&text)
            .map(|item| syn::Fields::Named(item.fields))
            .ok(),
        _ => syn::parse_str::<syn::ItemStruct>(&text)
            .map(|item| item.fields)
            .ok(),
    };
    let Some(fields) = fields else {
        return Vec::new();
    };
    let Some(first_line) = snap
        .line_to_byte(file)
        .ok()
        .map(|starts| starts.partition_point(|&offset| offset <= start) as u32)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let (name, line) = match &field.ident {
            Some(ident) => (
                syn::ext::IdentExt::unraw(ident).to_string(),
                ident.span().start().line,
            ),
            None => (
                index.to_string(),
                syn::spanned::Spanned::span(&field.ty).start().line,
            ),
        };
        let line = first_line + u32::try_from(line).unwrap_or(1).saturating_sub(1);
        let Some(span) = line_span(snap, file, line) else {
            continue;
        };
        out.push(NeighborSlot::new(
            format!("{}::{name}", node.qualified_name),
            Location::File {
                file: file.to_owned(),
                span: Some(span),
            },
            NeighborKind::Field,
            None,
        ));
    }
    out
}

/// The impl head of a trait-impl member name: `m::<Type as path::Trait>::f` gives
/// `m::<Type as path::Trait>`; another name gives its parent path.
fn impl_head(name: &str) -> String {
    match name.rfind(">::") {
        Some(close) => name[..close + 1].to_owned(),
        None => name
            .rsplit_once("::")
            .map_or(name, |(owner, _)| owner)
            .to_owned(),
    }
}

/// Whether the trait path written in a trait-impl member name (`path::Trait` of
/// `m::<T as path::Trait>::f`) can name the trait `trait_path`: its segments, without a leading
/// `crate`, `self` or `super` and without generic arguments, are a suffix of the trait's path.
fn written_trait_path_names(name: &str, trait_path: &str) -> bool {
    let Some(close) = name.rfind(">::") else {
        return false;
    };
    let Some(open) = name[..close].find("::<") else {
        return false;
    };
    let inner = &name[open + 3..close];
    let Some((_, written)) = inner.rsplit_once(" as ") else {
        return false;
    };
    let written = written.split('<').next().unwrap_or(written).trim();
    let segments = written
        .split("::")
        .filter(|segment| !matches!(*segment, "crate" | "self" | "super" | ""))
        .collect::<Vec<_>>();
    let trait_segments = trait_path.split("::").collect::<Vec<_>>();
    !segments.is_empty()
        && segments.len() <= trait_segments.len()
        && trait_segments[trait_segments.len() - segments.len()..] == segments[..]
}

/// The impls of the trait `trait_id`, as `implementor` rows: one row for each `impl` block that
/// implements a member of the trait, named `<module>::<Type as Trait>` as the impl's members are,
/// at the line of the `impl` (from member names: resolved from the enclosing `impl` header in
/// source, falling back to its first member when the source is unavailable). They come from the
/// graph's trait implementation sets (one for each
/// member of the trait); when the build left the sets empty (a trait whose crate has declaration
/// uncertainties), from the trait-impl members whose name implements a member of the trait
/// through a path that can name it. A trait with no member lists no implementor.
fn trait_implementors(
    snap: &OpenedSnapshot,
    trait_id: NodeId,
) -> Result<Vec<NeighborSlot>, ViewError> {
    let txn = snap.read_txn()?;
    let mut owners = std::collections::BTreeMap::<(String, u32), String>::new();
    let members = child_ids(&txn, trait_id)?;
    for member in &members {
        let Ok(set) = txn.trait_implementation_set(*member) else {
            continue;
        };
        for implementation in set.implementations {
            let key = (
                implementation.owner.file.clone(),
                implementation.owner.start,
            );
            if owners.contains_key(&key) {
                continue;
            }
            let Some(member_node) = txn.node(implementation.implementation)? else {
                continue;
            };
            owners.insert(key, impl_head(&member_node.qualified_name));
        }
    }
    let mut fallback_heads = std::collections::BTreeMap::<String, (String, u32)>::new();
    if owners.is_empty()
        && let Some(trait_node) = txn.node(trait_id)?
    {
        let member_names = members
            .iter()
            .filter_map(|member| txn.node(*member).ok().flatten())
            .filter_map(|member| member.qualified_name.rsplit("::").next().map(str::to_owned))
            .collect::<std::collections::BTreeSet<_>>();
        for entry in txn.nodes()? {
            let (_, node) = entry?;
            if node.kind != NodeKind::Item || node.parent_id.is_some() {
                continue;
            }
            let name = &node.qualified_name;
            let Some(member) = name.rsplit("::").next() else {
                continue;
            };
            if !member_names.contains(member)
                || !written_trait_path_names(name, &trait_node.qualified_name)
            {
                continue;
            }
            let (Some(file), Some((start, _))) = (node.file.clone(), node.span) else {
                continue;
            };
            let head = impl_head(name);
            let place = fallback_heads.entry(head).or_insert((file.clone(), start));
            if (file.as_str(), start) < (place.0.as_str(), place.1) {
                *place = (file, start);
            }
        }
    }
    drop(txn);
    for (head, (file, member_start)) in fallback_heads {
        let start = enclosing_impl_start(snap, &file, member_start).unwrap_or(member_start);
        owners.entry((file, start)).or_insert(head);
    }
    let mut out = Vec::new();
    for ((file, start), label) in owners {
        let line = snap
            .line_to_byte(&file)
            .ok()
            .map(|starts| starts.partition_point(|&offset| offset <= start) as u32);
        let span = line
            .and_then(|line| line_span(snap, &file, line))
            .unwrap_or_else(|| Span::new(start, start + 1));
        out.push(NeighborSlot::new(
            label,
            Location::File {
                file,
                span: Some(span),
            },
            NeighborKind::Implementor,
            None,
        ));
    }
    Ok(out)
}

fn enclosing_impl_start(snap: &OpenedSnapshot, file: &str, member_start: u32) -> Option<u32> {
    let prefix = crate::body::snapshot_text(snap, file, 0, member_start)?;
    enclosing_impl_keyword_offset(&prefix)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImplScanToken {
    OpenBrace,
    CloseBrace,
    OpenParen,
    CloseParen,
    OpenBracket,
    CloseBracket,
    Semi,
    Impl(u32),
    Other,
}

fn try_skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let prefix_len = if bytes.get(start..start + 2) == Some(b"br")
        || bytes.get(start..start + 2) == Some(b"cr")
    {
        2
    } else if bytes.get(start) == Some(&b'r') {
        1
    } else {
        return None;
    };
    let mut i = start + prefix_len;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

/// Byte offset of the `impl` keyword opening the innermost enclosing `impl ... {` block in
/// `prefix` (the source text strictly preceding a trait-impl member).
fn enclosing_impl_keyword_offset(prefix: &str) -> Option<u32> {
    let bytes = prefix.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut brace_stack = Vec::new();
    let mut i = 0usize;

    while i < len {
        // Line comment.
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment.
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`).
        if let Some(next) = try_skip_raw_string(bytes, i) {
            tokens.push(ImplScanToken::Other);
            i = next;
            continue;
        }
        // Raw identifier (`r#ident`), including `r#impl` which is not the `impl` keyword.
        if bytes[i] == b'r'
            && bytes.get(i + 1) == Some(&b'#')
            && bytes
                .get(i + 2)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            i += 2;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(ImplScanToken::Other);
            continue;
        }
        // Normal, byte, or C string literal.
        if bytes[i] == b'"'
            || ((bytes[i] == b'b' || bytes[i] == b'c') && bytes.get(i + 1) == Some(&b'"'))
        {
            i += if bytes[i] == b'"' { 1 } else { 2 };
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            tokens.push(ImplScanToken::Other);
            continue;
        }
        // Byte char literal (`b'a'`, `b'\n'`).
        if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'\'') {
            i += 2;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            tokens.push(ImplScanToken::Other);
            continue;
        }
        // Char literal vs lifetime (`'a`, `'static`).
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') {
                i += 2;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                    } else if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                tokens.push(ImplScanToken::Other);
                continue;
            }
            if let Some(ch) = prefix[i + 1..].chars().next()
                && ch != '\''
                && ch != '\n'
                && bytes.get(i + 1 + ch.len_utf8()) == Some(&b'\'')
            {
                i += 1 + ch.len_utf8() + 1;
                tokens.push(ImplScanToken::Other);
                continue;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'{' => {
                brace_stack.push(tokens.len());
                tokens.push(ImplScanToken::OpenBrace);
                i += 1;
            }
            b'}' => {
                brace_stack.pop();
                tokens.push(ImplScanToken::CloseBrace);
                i += 1;
            }
            b'(' => {
                tokens.push(ImplScanToken::OpenParen);
                i += 1;
            }
            b')' => {
                tokens.push(ImplScanToken::CloseParen);
                i += 1;
            }
            b'[' => {
                tokens.push(ImplScanToken::OpenBracket);
                i += 1;
            }
            b']' => {
                tokens.push(ImplScanToken::CloseBracket);
                i += 1;
            }
            b';' => {
                tokens.push(ImplScanToken::Semi);
                i += 1;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if &bytes[start..i] == b"impl" {
                    let offset = u32::try_from(start).ok()?;
                    tokens.push(ImplScanToken::Impl(offset));
                } else {
                    tokens.push(ImplScanToken::Other);
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    let brace_idx = *brace_stack.last()?;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut idx = brace_idx;
    while idx > 0 {
        idx -= 1;
        match tokens[idx] {
            ImplScanToken::CloseParen => paren_depth += 1,
            ImplScanToken::OpenParen => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            }
            ImplScanToken::CloseBracket => bracket_depth += 1,
            ImplScanToken::OpenBracket => {
                if bracket_depth == 0 {
                    break;
                }
                bracket_depth -= 1;
            }
            ImplScanToken::CloseBrace => brace_depth += 1,
            ImplScanToken::OpenBrace => {
                if brace_depth == 0 {
                    break;
                }
                brace_depth -= 1;
            }
            ImplScanToken::Semi if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                break;
            }
            ImplScanToken::Impl(offset)
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 =>
            {
                return Some(offset);
            }
            _ => {}
        }
    }
    None
}

fn file_neighbors(
    snap: &OpenedSnapshot,
    file: &str,
    span: Option<Span>,
) -> Result<Vec<NeighborSlot>, ViewError> {
    let Some(entries) = snap.span_index().get(file) else {
        return Ok(Vec::new());
    };
    let txn = snap.read_txn()?;
    let mut rows = Vec::new();
    for (start, end, id) in entries.iter().copied() {
        if let Some(span) = span
            && !(start < span.end() && end > span.start())
        {
            continue;
        }
        let Some(node) = txn.node(id)? else {
            continue;
        };
        rows.push((start, end, node.qualified_name, id, node.item_kind));
    }
    // Source order: by start, then end and name. The copies of one item (one per compilation)
    // share all three, so they stay next to each other for the dedup of `collect_neighbors`.
    rows.sort_by(|a, b| (a.0, a.1, &a.2, a.3).cmp(&(b.0, b.1, &b.2, b.3)));
    Ok(rows
        .into_iter()
        .map(|(_, _, name, id, item_kind)| {
            NeighborSlot::new(name, Location::Item(id), NeighborKind::FileItem, item_kind)
        })
        .collect())
}

/// Co-located sort order label for [`collect_exports`] (`15 I-13`).
pub const EXPORTS_ORDER_BY: &str = "visible_name";

fn collect_exports(
    snap: &OpenedSnapshot,
    focus: &Location,
    view_options: &ViewOptions,
) -> Result<Vec<EnrichedBinding>, ViewError> {
    if view_options.exports_consumer().is_some()
        && view_options.exports_kind() == ExportsKind::Declared
    {
        return Err(ViewError::InvalidOption(
            "exports_consumer cannot be combined with exports_kind=declared".to_string(),
        ));
    }
    let module_id = match focus {
        Location::Module(id) => Some(*id),
        Location::Crate(id) => snap.find_root_module_of(*id)?,
        _ => None,
    };
    let Some(module_id) = module_id else {
        return Ok(Vec::new());
    };
    let crate_root = is_crate_root(snap, module_id)?;
    let mut exports = match view_options.exports_kind() {
        ExportsKind::Declared => snap.enrich_bindings(snap.declared_reexports_of(module_id)?)?,
        ExportsKind::All => match view_options.exports_consumer() {
            Some(consumer) => {
                let consumer_id = resolve_consumer_module(snap, consumer)?;
                snap.enrich_bindings(snap.exports_of(module_id, consumer_id)?)?
            }
            None => filter_external_exports(
                snap,
                module_id,
                snap.enrich_bindings(snap.exports_of(module_id, module_id)?)?,
            )?,
        },
        ExportsKind::Reexports => match view_options.exports_consumer() {
            Some(consumer) => {
                let consumer_id = resolve_consumer_module(snap, consumer)?;
                snap.enrich_bindings(snap.reexports_of(module_id, consumer_id)?)?
            }
            None => filter_external_exports(
                snap,
                module_id,
                snap.enrich_bindings(snap.reexports_of(module_id, module_id)?)?,
            )?,
        },
    };
    // On-point slice 5b: the extern prelude of a crate root is no export ([`is_extern_prelude`]).
    exports.retain(|binding| !is_extern_prelude(binding, crate_root));
    exports.sort_by(|a, b| {
        a.visible_name
            .cmp(&b.visible_name)
            .then_with(|| a.target.cmp(&b.target))
            .then_with(|| a.namespace.cmp(b.namespace))
            .then_with(|| a.kind.cmp(b.kind))
    });
    Ok(exports)
}

fn resolve_consumer_module(snap: &OpenedSnapshot, consumer: &str) -> Result<NodeId, ViewError> {
    match NavigationTarget::QualifiedName(consumer.to_string()).resolve(snap)? {
        Location::Module(id) => Ok(id),
        Location::Crate(id) => snap
            .find_root_module_of(id)?
            .ok_or_else(|| ViewError::Unresolved(consumer.to_string())),
        _ => Err(ViewError::InvalidOption(format!(
            "exports_consumer `{consumer}` must resolve to a module or crate"
        ))),
    }
}

fn filter_external_exports(
    snap: &OpenedSnapshot,
    module_id: NodeId,
    bindings: Vec<EnrichedBinding>,
) -> Result<Vec<EnrichedBinding>, ViewError> {
    let module_name = snap
        .read_txn()?
        .node(module_id)?
        .map(|module| module.qualified_name)
        .unwrap_or_default();
    // An export is a name that the module makes visible outside it. A private `use` or item is
    // visible only inside the module (`pub(in <this module>)`), so it is not an export
    // (output-9 step 4).
    let private = format!("pub(in {module_name})");
    Ok(bindings
        .into_iter()
        .filter(|binding| {
            !matches!(binding.visibility.as_str(), "private" | "pub(self)")
                && binding.visibility != private
        })
        .collect())
}

pub(crate) fn location_for_node(id: NodeId, node: &Node) -> Location {
    match node.kind {
        NodeKind::Workspace => Location::Workspace,
        NodeKind::Crate => Location::Crate(id),
        NodeKind::Module => Location::Module(id),
        NodeKind::Item => Location::Item(id),
        NodeKind::ExternalSymbol => Location::ExternalSymbol(id),
    }
}

fn neighbor_kind_rank(kind: NeighborKind) -> u8 {
    match kind {
        NeighborKind::Parent => 0,
        NeighborKind::Child => 1,
        NeighborKind::TraitImplMember => 2,
        NeighborKind::EnumVariant => 3,
        NeighborKind::Field => 4,
        NeighborKind::Implementor => 5,
        NeighborKind::Reexport => 6,
        NeighborKind::Sibling => 7,
        NeighborKind::FileItem => 8,
        NeighborKind::Caller => 9,
        NeighborKind::Callee => 10,
        NeighborKind::Import => 11,
        NeighborKind::Cluster => 12,
        NeighborKind::Reference => 13,
        NeighborKind::Importer => 14,
        NeighborKind::Dependency => 15,
    }
}

fn location_key(location: &Location) -> String {
    match location {
        Location::Workspace => "workspace".to_string(),
        Location::Crate(id) => format!("crate:{}", id.to_hex()),
        Location::Module(id) => format!("module:{}", id.to_hex()),
        Location::Cluster(id) => format!("cluster:{:?}", id.as_bytes()),
        Location::Item(id) => format!("item:{}", id.to_hex()),
        Location::ExternalSymbol(id) => format!("external_symbol:{}", id.to_hex()),
        Location::Body { item, file, span } => {
            format!(
                "body:{}:{}:{}:{}",
                item.to_hex(),
                file,
                span.start(),
                span.end()
            )
        }
        Location::File { file, span } => match span {
            Some(span) => format!("file:{file}:{}:{}", span.start(), span.end()),
            None => format!("file:{file}"),
        },
    }
}

#[cfg(test)]
#[path = "../tests/context_neighbors_tests.rs"]
mod tests;
