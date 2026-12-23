//! The re-export trail of an item: each `pub use` that re-exports it, one time, in from→to order.
//!
//! The graph stores a re-export as a binding from the re-exporting module to the final item (FE
//! `re_export_chain`). It does not store the `use` path, so the graph alone cannot say through
//! which re-export a `pub use` goes. Also, the lib and the cfg(test) copy of a crate both
//! re-export the item, from two modules with the same path, so the chain gives that step two
//! times.
//!
//! This module merges those copies (one step for each module path and name), reads the `pub use`
//! items of each re-exporting module from its source file, and orders the steps by their `use`
//! paths: a step comes after the step (or the definition) that its path names. A step whose path
//! names no known step (a glob over several modules, a renamed extern crate, a macro-made `use`,
//! or a source that cannot be read) comes after the ordered steps, in the graph order (depth,
//! then module path, then name). When the snapshot is stale, no source is read: the steps then
//! have no site and keep the graph order.

use std::collections::{BTreeMap, HashSet};

use rmc_graph_model::{NodeId, NodeKind};
use rmc_graph_query::prelude::*;
use rmc_graph_store::OpenedSnapshot;
use syn::ext::IdentExt;

use super::body::read_workspace_text;
use super::context::{NeighborKind, NeighborSlot, ReexportSite};
use super::location::Location;
use super::navigate::ViewError;
use crate::snapshot_freshness::snapshot_freshness;

/// The parse runs on its own thread, as `rmc-edit-scan` does: the proc-macro2 span map is
/// thread-local and never shrinks, so the thread invalidates it and then ends.
const PARSE_STACK_BYTES: usize = 16 * 1024 * 1024;

/// A module path and a name: the address of a definition or of one re-export step.
type Key = (String, String);

/// One `pub use` leaf of a file.
#[derive(Debug, Clone)]
struct UseLeaf {
    /// The inline modules (from the file root) that hold the `use`.
    inline_path: Vec<String>,
    /// The name that the leaf binds, or `*` for a glob.
    visible: String,
    /// The path before the leaf name.
    prefix: Vec<String>,
    /// The leaf name as written (`*` for a glob).
    original: String,
    line: u32,
}

impl UseLeaf {
    fn use_path(&self) -> String {
        let mut path = self.prefix.join("::");
        if !path.is_empty() {
            path.push_str("::");
        }
        path.push_str(&self.original);
        if self.visible != self.original && self.original != "*" {
            path.push_str(" as ");
            path.push_str(&self.visible);
        }
        path
    }
}

struct Step {
    module: NodeId,
    key: Key,
    site: Option<ReexportSite>,
    /// The keys that the `use` path can name: the step comes after the first of them that is
    /// placed.
    sources: Vec<Key>,
}

pub(crate) fn re_export_steps(
    snap: &OpenedSnapshot,
    target: NodeId,
) -> Result<Vec<NeighborSlot>, ViewError> {
    let (steps, _) = trail_steps(snap, target)?;
    // Each row gives the kind of the re-exported item; its location is the module that holds the
    // `pub use` (output-9 step 4).
    let item_kind = snap
        .read_txn()?
        .node(target)?
        .and_then(|node| node.item_kind);
    Ok(steps
        .into_iter()
        .map(|step| {
            NeighborSlot::new(
                format!("{}::{}", step.key.0, step.key.1),
                Location::Module(step.module),
                NeighborKind::Reexport,
                item_kind,
            )
            .with_site(step.site)
        })
        .collect())
}

/// One `pub use` step of the path from a definition to a re-exported name: the name that the
/// step makes (`domain::SessionId`), and its `pub use` site when the source could be read.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReexportHop {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_path: Option<String>,
}

/// The `pub use` steps that lead from the definition of `target` to the re-exported name
/// `path`, in from→to order: the step that makes `path`, after the step (or the definition)
/// that its `use` path names, and so on back to the definition. A step whose `use` path names
/// no known step ends the walk, so the first hop can be a step whose source is unknown. Empty
/// when no re-export of `target` makes `path` (for example, when `path` is the definition).
pub fn re_export_path(
    snap: &OpenedSnapshot,
    target: NodeId,
    path: &str,
) -> Result<Vec<ReexportHop>, ViewError> {
    let (steps, definition) = trail_steps(snap, target)?;
    let path_of = |step: &Step| format!("{}::{}", step.key.0, step.key.1);
    let Some(mut current) = steps.iter().position(|step| path_of(step) == path) else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::from([current]);
    let mut hops = vec![current];
    loop {
        let step = &steps[current];
        if definition
            .as_ref()
            .is_some_and(|definition| step.sources.contains(definition))
        {
            break;
        }
        let Some(previous) = steps
            .iter()
            .position(|candidate| step.sources.contains(&candidate.key))
        else {
            break;
        };
        if !seen.insert(previous) {
            break;
        }
        hops.push(previous);
        current = previous;
    }
    Ok(hops
        .into_iter()
        .rev()
        .map(|index| {
            let step = &steps[index];
            ReexportHop {
                path: path_of(step),
                file: step.site.as_ref().map(|site| site.file().to_string()),
                line: step.site.as_ref().map(ReexportSite::line),
                use_path: step.site.as_ref().map(|site| site.use_path().to_string()),
            }
        })
        .collect())
}

/// The merged re-export steps of `target` in from→to order, and the key of its definition.
fn trail_steps(
    snap: &OpenedSnapshot,
    target: NodeId,
) -> Result<(Vec<Step>, Option<Key>), ViewError> {
    let chain = snap.re_export_chain(target)?;
    let mut links = chain.links;
    links.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| {
                a.from_module_qualified_name
                    .cmp(&b.from_module_qualified_name)
            })
            .then_with(|| a.visible_name.cmp(&b.visible_name))
            .then_with(|| a.from_module.cmp(&b.from_module))
    });
    let mut seen = HashSet::new();
    links.retain(|link| {
        seen.insert((
            link.from_module_qualified_name.clone(),
            link.visible_name.clone(),
        ))
    });

    let txn = snap.read_txn()?;
    let mut modules = Vec::with_capacity(links.len());
    for link in &links {
        let module = txn.node(link.from_module)?;
        let parent_is_module = match module.as_ref().and_then(|node| node.parent_id) {
            Some(parent) => txn
                .node(parent)?
                .is_some_and(|parent| parent.kind == NodeKind::Module),
            None => false,
        };
        let crate_root = match module.as_ref().and_then(|node| node.crate_id) {
            Some(krate) => txn.node(krate)?.map(|krate| krate.qualified_name),
            None => None,
        };
        modules.push((module, parent_is_module, crate_root));
    }
    drop(txn);

    let mut files = BTreeMap::<String, Vec<UseLeaf>>::new();
    for (module, _, _) in &modules {
        if let Some(file) = module.as_ref().and_then(module_source_file) {
            files.entry(file).or_default();
        }
    }
    let sources_read = read_use_leaves(snap, &mut files)?;

    let mut steps = Vec::with_capacity(links.len());
    for (link, (module, parent_is_module, crate_root)) in links.iter().zip(&modules) {
        let module_path = split_path(&link.from_module_qualified_name);
        let key = (
            link.from_module_qualified_name.clone(),
            link.visible_name.clone(),
        );
        let mut site = None;
        let mut sources = Vec::new();
        if sources_read
            && let Some(node) = module
            && let Some(file) = module_source_file(node)
            && let Some(leaves) = files.get(&file)
        {
            let inline = *parent_is_module && node.file.as_deref() == Some(file.as_str());
            let in_module = |leaf: &&UseLeaf| {
                if inline {
                    !leaf.inline_path.is_empty() && module_path.ends_with(&leaf.inline_path)
                } else {
                    leaf.inline_path.is_empty()
                }
            };
            let named = leaves
                .iter()
                .filter(in_module)
                .find(|leaf| leaf.visible == link.visible_name);
            let globs = leaves
                .iter()
                .filter(in_module)
                .filter(|leaf| leaf.visible == "*")
                .collect::<Vec<_>>();
            let leaf = named.or(match globs.as_slice() {
                [glob] => Some(*glob),
                _ => None,
            });
            if let Some(leaf) = leaf {
                site = Some(ReexportSite::new(file.clone(), leaf.line, leaf.use_path()));
                let name = if leaf.original == "*" {
                    link.visible_name.clone()
                } else {
                    leaf.original.clone()
                };
                sources = source_modules(&module_path, &leaf.prefix, crate_root.as_deref())
                    .into_iter()
                    .map(|module| (module, name.clone()))
                    .collect();
            }
        }
        steps.push(Step {
            module: link.from_module,
            key,
            site,
            sources,
        });
    }

    let definition = definition_key(&chain.canonical_qualified_name);
    Ok((order_steps(steps, definition.clone()), definition))
}

/// The steps in from→to order: a step comes after the definition or the step that its `use` path
/// names. The steps that no path places keep their graph order, after the placed steps.
fn order_steps(steps: Vec<Step>, definition: Option<Key>) -> Vec<Step> {
    let mut placed = definition.into_iter().collect::<HashSet<_>>();
    let mut pending = steps.into_iter().map(Some).collect::<Vec<_>>();
    let mut ordered = Vec::with_capacity(pending.len());
    loop {
        let before = ordered.len();
        for slot in &mut pending {
            if slot
                .as_ref()
                .is_some_and(|step| step.sources.iter().any(|source| placed.contains(source)))
            {
                let step = slot.take().expect("checked above");
                placed.insert(step.key.clone());
                ordered.push(step);
            }
        }
        if ordered.len() == before {
            break;
        }
    }
    ordered.extend(pending.into_iter().flatten());
    ordered
}

/// The module paths that a `use` prefix can name, seen from `module`: `crate::`, `self::`, and
/// `super::` paths have one meaning. A plain first segment can be a child module (2018 paths),
/// an extern crate, or (2015 paths) an item path from the crate root.
fn source_modules(module: &[String], prefix: &[String], crate_root: Option<&str>) -> Vec<String> {
    let join = |base: &[String], rest: &[String]| {
        base.iter()
            .chain(rest)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("::")
    };
    let Some(first) = prefix.first() else {
        return vec![join(module, &[])];
    };
    match first.as_str() {
        "crate" => crate_root
            .map(|root| vec![join(&[root.to_string()], &prefix[1..])])
            .unwrap_or_default(),
        "self" => vec![join(module, &prefix[1..])],
        "super" => {
            let supers = prefix
                .iter()
                .take_while(|segment| *segment == "super")
                .count();
            if supers >= module.len() {
                return Vec::new();
            }
            vec![join(&module[..module.len() - supers], &prefix[supers..])]
        }
        _ => {
            let mut out = vec![join(module, prefix), join(&[], prefix)];
            if let Some(root) = crate_root {
                out.push(join(&[root.to_string()], prefix));
            }
            out.dedup();
            out
        }
    }
}

fn definition_key(qualified_name: &str) -> Option<Key> {
    let (module, name) = qualified_name.rsplit_once("::")?;
    Some((module.to_string(), name.to_string()))
}

fn split_path(path: &str) -> Vec<String> {
    path.split("::").map(str::to_string).collect()
}

fn module_source_file(node: &rmc_graph_model::Node) -> Option<String> {
    node.module_source_file
        .clone()
        .or_else(|| node.file.clone())
}

/// Fill each entry of `files` with the `pub use` leaves of that file. `false`: the snapshot is
/// stale or a parse thread failed, so no leaf is trusted.
fn read_use_leaves(
    snap: &OpenedSnapshot,
    files: &mut BTreeMap<String, Vec<UseLeaf>>,
) -> Result<bool, ViewError> {
    if files.is_empty() {
        return Ok(true);
    }
    let mut texts = Vec::with_capacity(files.len());
    for file in files.keys() {
        // A file that cannot be read or is not UTF-8 gives no leaf; its steps keep the graph order.
        if let Ok(Some(text)) = read_workspace_text(snap, file) {
            texts.push((file.clone(), text));
        }
    }
    if snapshot_freshness(snap)?.stale {
        return Ok(false);
    }
    let parsed = std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("rmc-reexport-trail".into())
            .stack_size(PARSE_STACK_BYTES)
            .spawn_scoped(scope, || {
                let leaves = texts
                    .iter()
                    .map(|(file, text)| (file.clone(), use_leaves(text)))
                    .collect::<Vec<_>>();
                proc_macro2::extra::invalidate_current_thread_spans();
                leaves
            })
            .ok()?;
        handle.join().ok()
    });
    let Some(parsed) = parsed else {
        return Ok(false);
    };
    for (file, leaves) in parsed {
        if let Some(entry) = files.get_mut(&file) {
            *entry = leaves;
        }
    }
    Ok(true)
}

/// The `pub use` leaves of one file (`pub` and `pub(…)` other than `pub(self)`), in source order.
/// A file that does not parse gives none.
fn use_leaves(text: &str) -> Vec<UseLeaf> {
    let Ok(file) = syn::parse_file(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_items(&file.items, &mut out);
    out
}

fn collect_items(items: &[syn::Item], out: &mut Vec<UseLeaf>) {
    enum ItemWork<'a> {
        Item(&'a syn::Item),
        PopInline,
    }
    let mut inline = Vec::new();
    let mut stack: Vec<ItemWork<'_>> = items.iter().rev().map(ItemWork::Item).collect();
    while let Some(work) = stack.pop() {
        match work {
            ItemWork::PopInline => {
                inline.pop();
            }
            ItemWork::Item(syn::Item::Use(item_use)) if reexports(&item_use.vis) => {
                collect_tree(&item_use.tree, &inline, out);
            }
            ItemWork::Item(syn::Item::Mod(item_mod)) => {
                if let Some((_, nested)) = &item_mod.content {
                    inline.push(item_mod.ident.unraw().to_string());
                    stack.push(ItemWork::PopInline);
                    stack.extend(nested.iter().rev().map(ItemWork::Item));
                }
            }
            ItemWork::Item(_) => {}
        }
    }
}

fn reexports(visibility: &syn::Visibility) -> bool {
    match visibility {
        syn::Visibility::Public(_) => true,
        syn::Visibility::Restricted(restricted) => {
            restricted.in_token.is_some() || !restricted.path.is_ident("self")
        }
        syn::Visibility::Inherited => false,
    }
}

fn collect_tree(tree: &syn::UseTree, inline: &[String], out: &mut Vec<UseLeaf>) {
    enum TreeWork<'a> {
        Tree(&'a syn::UseTree),
        PopPrefix,
    }
    let leaf = |prefix: &[String], original: String, visible: String, line: usize| UseLeaf {
        inline_path: inline.to_vec(),
        visible,
        prefix: prefix.to_vec(),
        original,
        line: u32::try_from(line).unwrap_or(u32::MAX),
    };
    let mut prefix = Vec::new();
    let mut stack = vec![TreeWork::Tree(tree)];
    while let Some(work) = stack.pop() {
        match work {
            TreeWork::PopPrefix => {
                prefix.pop();
            }
            TreeWork::Tree(syn::UseTree::Path(path)) => {
                prefix.push(path.ident.unraw().to_string());
                stack.push(TreeWork::PopPrefix);
                stack.push(TreeWork::Tree(&path.tree));
            }
            TreeWork::Tree(syn::UseTree::Group(group)) => {
                stack.extend(group.items.iter().rev().map(TreeWork::Tree));
            }
            TreeWork::Tree(syn::UseTree::Name(name)) => {
                let line = name.ident.span().start().line;
                if name.ident == "self" {
                    // `a::b::{self}` binds the module `b`.
                    if let Some((last, parent)) = prefix.split_last() {
                        out.push(leaf(parent, last.clone(), last.clone(), line));
                    }
                } else {
                    let ident = name.ident.unraw().to_string();
                    out.push(leaf(&prefix, ident.clone(), ident, line));
                }
            }
            TreeWork::Tree(syn::UseTree::Rename(rename)) => {
                let visible = rename.rename.unraw().to_string();
                if visible == "_" {
                    continue;
                }
                let line = rename.rename.span().start().line;
                if rename.ident == "self" {
                    if let Some((last, parent)) = prefix.split_last() {
                        out.push(leaf(parent, last.clone(), visible, line));
                    }
                } else {
                    out.push(leaf(
                        &prefix,
                        rename.ident.unraw().to_string(),
                        visible,
                        line,
                    ));
                }
            }
            TreeWork::Tree(syn::UseTree::Glob(glob)) => {
                let line = glob.star_token.spans[0].start().line;
                out.push(leaf(&prefix, "*".to_string(), "*".to_string(), line));
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/reexport_trail_tests.rs"]
mod tests;
