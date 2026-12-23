//! Body-stripped Rust AST outline dispatch for `discover(list_contents, format="outline")`.

use std::collections::{BTreeSet, HashSet};

use rmc_graph_model::{Node, NodeId, NodeKind, SourceFileId};
use rmc_graph_roles::{CodeRole, ExcludedByRole, RoleFilter, RoleMap};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};
use rmc_workspace_fs::WorkspaceRel;
use rmcp::ErrorData as McpError;

use crate::discover::candidates::target_from_node;
use crate::discover::navigation::{
    CollectChildrenQuery, ListTarget, collect_children_with_txn,
    list_contents_declarations_diagnostic, list_target_mode_metadata,
};
use crate::discover::response::{
    list_meta_with_total, push_role_filter_diagnostic, response_with_candidates,
};
use crate::discover::{DiscoverDiagnostic, DiscoverResponse, DiscoverSummary};
use crate::params::ListContentsParams;
use crate::response::{ListPage, page_list, v2_internal_error as internal_error};
use crate::whole_file_contents::WholeFileResolution;

/// Resolved inputs for rendering a `list_contents(format="outline")` response.
pub(crate) struct OutlineRequest<'a> {
    pub(crate) directory: &'a str,
    pub(crate) snap: &'a OpenedSnapshot,
    pub(crate) roles: &'a RoleMap,
    pub(crate) rtxn: &'a GraphReadTxn<'a>,
    pub(crate) target: ListTarget,
    pub(crate) scan_roots: &'a [NodeId],
    pub(crate) params: &'a ListContentsParams,
    pub(crate) page: ListPage,
}

/// Render a body-stripped Rust AST outline over the resolved target files.
pub(crate) fn list_contents_outline(req: OutlineRequest<'_>) -> Result<DiscoverResponse, McpError> {
    let recursive = req.params.recursive.unwrap_or(false);
    let (role_filter, _) =
        RoleFilter::from_request(req.params.include_tests, req.params.include_examples, None);
    let (rel_files, excluded_by_role) = collect_outline_files(&req, role_filter, recursive)?;
    let options = rmc_graph_view::RustOutlineOptions {
        pub_only: req.params.pub_only.unwrap_or(false),
        include_tests: req.params.include_tests.unwrap_or(false),
        max_bytes: req
            .params
            .max_bytes
            .unwrap_or(rmc_graph_view::DEFAULT_OUTLINE_MAX_BYTES),
    };
    let rendered = rmc_graph_view::render_rust_outline(req.snap, &rel_files, &options)
        .map_err(|err| internal_error("render_rust_outline")(anyhow::Error::from(err)))?;

    let mut diagnostics: Vec<DiscoverDiagnostic> =
        list_contents_declarations_diagnostic(req.snap, &req.target, recursive)
            .into_iter()
            .collect();
    push_unapplied_notices(&mut diagnostics, req.params);
    if rendered.truncated {
        diagnostics.push(DiscoverDiagnostic::PartialCoverage {
            mode: "list_contents".to_owned(),
            reason: format!(
                "outline truncated at max_bytes={} ({}/{} files included)",
                options.max_bytes, rendered.files_included, rendered.files_total
            ),
        });
    }
    push_role_filter_diagnostic(
        &mut diagnostics,
        "list_contents",
        role_filter,
        excluded_by_role,
        0,
    );

    let (list_meta, _) = page_list::<Node>(Vec::new(), req.page);
    let mut response = response_with_candidates(
        "list_contents",
        req.directory,
        None,
        list_meta_with_total(list_meta, 0),
        Vec::new(),
        diagnostics,
    );
    let mode_metadata = build_outline_metadata(req.target, &rendered);
    response.outline = (!rendered.text.is_empty()).then_some(rendered.text);
    response.summary = Some(DiscoverSummary {
        mode_metadata: Some(mode_metadata),
        ..Default::default()
    });
    Ok(response)
}

fn push_unapplied_notices(diagnostics: &mut Vec<DiscoverDiagnostic>, params: &ListContentsParams) {
    for (field, requested) in [
        (
            "request.params.item_kinds",
            params.item_kinds.as_ref().map(|v| serde_json::json!(v)),
        ),
        (
            "request.params.include_modules",
            params.include_modules.map(|v| serde_json::json!(v)),
        ),
    ] {
        if let Some(requested) = requested {
            diagnostics.push(DiscoverDiagnostic::RequestNotice {
                notice: "not_applied",
                field: field.to_owned(),
                requested: Some(requested),
                applied: None,
                message: format!(
                    "list_contents: {} is not applied when format=\"outline\"",
                    field.rsplit('.').next().unwrap_or(field)
                ),
            });
        }
    }
}

fn build_outline_metadata(
    target: ListTarget,
    rendered: &rmc_graph_view::RenderedOutline,
) -> serde_json::Value {
    let item_target = match &target {
        ListTarget::Node {
            input_id,
            root_id,
            root_node,
            ..
        } if input_id == root_id && root_node.kind == NodeKind::Item => Some(root_node.clone()),
        _ => None,
    };
    let mut meta = list_target_mode_metadata(target);
    if let Some(item_node) = item_target {
        meta["kind"] = serde_json::json!("list_contents_resolution");
        meta["input_kind"] = serde_json::json!(item_node.kind);
        meta["input_target"] = serde_json::json!(target_from_node(&item_node));
        meta["resolution"] = serde_json::json!("item_enclosing_file");
    }
    meta["format"] = serde_json::json!("outline");
    meta["files_included"] = serde_json::json!(rendered.files_included);
    meta["files_total"] = serde_json::json!(rendered.files_total);
    meta["truncated"] = serde_json::json!(rendered.truncated);
    meta["parse_fallbacks"] = serde_json::json!(rendered.parse_fallbacks);
    meta
}

fn is_admitted_source_file(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    path: &str,
) -> Result<bool, McpError> {
    if WorkspaceRel::new(path).is_err() {
        return Ok(false);
    }
    let ws_hash = snap.manifest().workspace_hash.as_str();
    let id = SourceFileId::from_components(&[ws_hash, "source-file", path]);
    Ok(!rtxn
        .source_file(id)
        .map_err(internal_error("source_file"))?
        .is_some_and(|fact| fact.is_virtual()))
}

fn collect_outline_files(
    req: &OutlineRequest<'_>,
    role_filter: RoleFilter,
    recursive: bool,
) -> Result<(Vec<String>, ExcludedByRole), McpError> {
    let mut admitted = BTreeSet::new();
    let mut excluded_candidates: Vec<(String, CodeRole)> = Vec::new();
    if let ListTarget::WholeFile(rel_file, whole) = &req.target {
        let member_ids: Vec<NodeId> = match whole {
            WholeFileResolution::ModuleRoots(roots) => roots.iter().map(|r| r.id).collect(),
            WholeFileResolution::SpanItems { item_ids, .. } => item_ids.clone(),
            WholeFileResolution::EmptyAdmittedFile(compilations) => {
                compilations.iter().copied().collect()
            }
        };
        let allowed = member_ids.is_empty()
            || member_ids
                .iter()
                .any(|&id| role_filter.admits(req.roles.role_of_node(id)));
        if allowed && is_admitted_source_file(req.snap, req.rtxn, rel_file)? {
            admitted.insert(rel_file.clone());
        } else if let Some(&first) = member_ids.first() {
            excluded_candidates.push((rel_file.clone(), req.roles.role_of_node(first)));
        }
    }

    let mut record_node = |node: &Node| -> Result<(), McpError> {
        let path = if node.kind == NodeKind::Module {
            node.module_source_file.as_deref().or(node.file.as_deref())
        } else {
            node.file.as_deref()
        };
        let Some(path) = path else {
            return Ok(());
        };
        if !is_admitted_source_file(req.snap, req.rtxn, path)? {
            return Ok(());
        }
        let role = req.roles.role_of_node(node.id);
        if role_filter.admits(role) {
            admitted.insert(path.to_owned());
        } else {
            excluded_candidates.push((path.to_owned(), role));
        }
        Ok(())
    };

    if matches!(req.target, ListTarget::Node { .. }) {
        for &root_id in req.scan_roots {
            if let Some(node) = req.rtxn.node(root_id).map_err(internal_error("node"))? {
                record_node(&node)?;
            }
        }
    }

    if recursive {
        let query = CollectChildrenQuery {
            recursive: true,
            max_depth: req.params.max_depth,
            include_modules: true,
            item_kinds: None,
        };
        let (mut visited, mut raw_children) = (HashSet::new(), Vec::new());
        for &scan_root in req.scan_roots {
            collect_children_with_txn(
                req.rtxn,
                scan_root,
                &query,
                &mut visited,
                &mut raw_children,
            )?;
        }
        for node in &raw_children {
            record_node(node)?;
        }
    }

    let mut excluded_paths = HashSet::new();
    let mut excluded_by_role = ExcludedByRole::default();
    for (path, role) in excluded_candidates {
        if !admitted.contains(&path) && excluded_paths.insert(path) {
            excluded_by_role.record(role);
        }
    }
    Ok((admitted.into_iter().collect(), excluded_by_role))
}

#[cfg(test)]
#[path = "../tests/outline_contents-tests.rs"]
mod tests;
