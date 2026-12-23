//! Whole-file target resolution for `discover(list_contents)` (Issue 02).

use crate::discover::candidates::target_from_node;
use crate::params::NavigationTargetParams;
use crate::response::v2_internal_error as internal_error;
use rmc_graph_model::{ItemKind, Node, NodeId, NodeKind};
use rmc_graph_query::declaration_completeness::DeclarationScope;
use rmc_graph_roles::RoleMap;
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};
use rmc_tools_common::wire_errors::request_error;
use rmc_workspace_fs::WorkspaceRel;
use rmcp::ErrorData as McpError;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

/// Outcome of resolving a bare workspace file path for `list_contents`.
#[derive(Debug, Clone)]
pub(crate) enum WholeFileResolution {
    /// File-root `NodeKind::Module` nodes (`src/lib.rs`, `mod foo;`, `#[path]`, `tests/*.rs`).
    ModuleRoots(Vec<Node>),
    /// Non-module (`include!`-only) file with indexed items in `span_index()`.
    SpanItems {
        item_ids: Vec<NodeId>,
        compilations: BTreeSet<NodeId>,
    },
    /// Sealed workspace file containing no modules or indexed items.
    EmptyAdmittedFile(BTreeSet<NodeId>),
}

impl WholeFileResolution {
    /// Wire `summary.mode_metadata` describing how the bare file resolved.
    pub(crate) fn mode_metadata(&self, rel_file: &str) -> serde_json::Value {
        let mut meta = serde_json::json!({
            "kind": "list_contents_resolution",
            "input_kind": "File",
            "input_target": { "file": rel_file },
            "resolution": "file_module",
        });
        if let Self::ModuleRoots(roots) = self
            && let Some(primary) = roots.first()
        {
            meta["resolved_kind"] = serde_json::json!(primary.kind);
            meta["resolved_target"] = serde_json::json!(target_from_node(primary));
        }
        meta
    }

    /// Declaration scopes and display label for completeness checking.
    pub(crate) fn declaration_scopes(
        &self,
        rel_file: &str,
        recursive: bool,
    ) -> (Vec<DeclarationScope>, String) {
        let scopes = match self {
            Self::ModuleRoots(roots) if !recursive => roots
                .iter()
                .map(|r| DeclarationScope::Module(r.id))
                .collect(),
            Self::ModuleRoots(roots) => roots
                .iter()
                .filter_map(|r| r.crate_id)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(DeclarationScope::Compilation)
                .collect(),
            Self::SpanItems { compilations, .. } | Self::EmptyAdmittedFile(compilations) => {
                compilations
                    .iter()
                    .copied()
                    .map(DeclarationScope::Compilation)
                    .collect()
            }
        };
        (scopes, format!("file {rel_file}"))
    }
}

/// Returns `input.file` when `input` is a bare file target (no `qualified_name`, `node_id`, or
/// byte/line span fields).
pub(crate) fn bare_file_target(input: &NavigationTargetParams) -> Option<&str> {
    input.file.as_deref().filter(|_| {
        input.qualified_name.is_none()
            && input.node_id.is_none()
            && input.byte_start.is_none()
            && input.byte_end.is_none()
            && input.line_start.is_none()
            && input.line_end.is_none()
    })
}

/// Normalize a workspace-relative or admitted absolute path and resolve its owning module roots,
/// falling back to `span_index()` / sealed source files for `include!`-only files.
pub(crate) fn resolve_whole_file_roots(
    snap: &OpenedSnapshot,
    roles: &RoleMap,
    raw_file: &str,
    field: &str,
) -> Result<(String, WholeFileResolution), McpError> {
    let rel_file = normalize_whole_file_path(snap, raw_file, field)?;
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let is_file_mod = |n: &Node| {
        n.kind == NodeKind::Module && n.module_source_file.as_deref() == Some(rel_file.as_str())
    };
    let mut roots = Vec::new();
    for entry in rtxn.nodes().map_err(internal_error("nodes"))? {
        let (_id, node) = entry.map_err(internal_error("node_entry"))?;
        if !is_file_mod(&node) {
            continue;
        }
        let parent = node
            .parent_id
            .and_then(|pid| rtxn.node(pid).transpose())
            .transpose()
            .map_err(internal_error("parent_node"))?;
        if !parent.as_ref().is_some_and(is_file_mod) {
            roots.push(node);
        }
    }
    if !roots.is_empty() {
        roots.sort_by_key(|n| {
            (
                roles.role_of_node(n.id),
                n.crate_id.is_some_and(|c| roles.base_compilation(c) != c),
                n.qualified_name.clone(),
                n.id,
            )
        });
        return Ok((rel_file, WholeFileResolution::ModuleRoots(roots)));
    }
    let contexts = snap
        .source_context_ids(Path::new(&rel_file))
        .map_err(internal_error("source_context_ids"))?;
    if let Some(entries) = snap.span_index().get(&rel_file)
        && !entries.is_empty()
    {
        let item_ids = entries.iter().map(|&(_, _, id)| id).collect();
        let compilations = contexts.unwrap_or_default();
        return Ok((
            rel_file,
            WholeFileResolution::SpanItems {
                item_ids,
                compilations,
            },
        ));
    }
    if let Some(compilations) = contexts {
        return Ok((
            rel_file,
            WholeFileResolution::EmptyAdmittedFile(compilations),
        ));
    }
    Err(request_error("unresolved_name", format!("{field}.file"))
        .value(rel_file.clone())
        .detail(format!("no indexed Rust source file matches `{rel_file}`"))
        .into_error())
}

/// Load and kind-filter items from a non-module (`include!`-only) file resolved via `span_index()`.
pub(crate) fn collect_non_module_file_items(
    rtxn: &GraphReadTxn<'_>,
    item_ids: &[NodeId],
    recursive: bool,
    item_kinds: Option<&HashSet<ItemKind>>,
) -> Result<Vec<Node>, McpError> {
    let id_set: HashSet<NodeId> = item_ids.iter().copied().collect();
    let mut out = Vec::with_capacity(item_ids.len());
    for &id in item_ids {
        let Some(node) = rtxn.node(id).map_err(internal_error("node"))? else {
            continue;
        };
        if node.kind != NodeKind::Item
            || (!recursive && node.parent_id.is_some_and(|p| id_set.contains(&p)))
            || item_kinds.is_some_and(|ks| !node.item_kind.is_some_and(|k| ks.contains(&k)))
        {
            continue;
        }
        out.push(node);
    }
    Ok(out)
}

fn normalize_whole_file_path(
    snap: &OpenedSnapshot,
    raw: &str,
    field: &str,
) -> Result<String, McpError> {
    let path = Path::new(raw);
    let relative = if path.is_absolute() {
        snap.workspace().relative_from_admitted_path(path)
    } else {
        WorkspaceRel::new(raw.trim_start_matches("./"))
    }
    .map_err(|error| {
        request_error("invalid_value", format!("{field}.file"))
            .value(raw.to_owned())
            .detail(format!("invalid confined source path: {error}"))
            .into_error()
    })?;
    Ok(relative.to_path_buf().to_string_lossy().replace('\\', "/"))
}

#[cfg(test)]
#[path = "../tests/whole_file_contents-tests.rs"]
mod tests;
