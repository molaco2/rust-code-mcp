//! Graph name, signature, attribute, and child discovery with scope checks.

use super::candidates::{
    candidate_from_node, first_doc_line, render_function_signature_preview, target_from_node,
};
use super::declarations::{
    ScopeCompilation, admitted_compilations, compilations, compilations_label, scope_declarations,
};
use super::response::{
    list_meta_with_total, push_role_filter_diagnostic, requires_hypergraph_response,
    response_with_candidates, serialize_error,
};
use super::{
    DiscoverCandidate, DiscoverDiagnostic, DiscoverResponse, DiscoverSummary, MatchSource,
    ScoreKind, lookup_miss_next_step,
};
use crate::attribute_match::items_with_attribute_in;
use crate::params::{
    ByAttributeParams, BySignatureParams, BySignatureSelfKind, CrateTargetKind, DiscoverScope,
    ListContentsFormat, ListContentsParams, NavigationTargetParams,
};
use crate::response::{ListPage, page_list, v2_internal_error as internal_error};
use crate::whole_file_contents::{
    WholeFileResolution, bare_file_target, collect_non_module_file_items, resolve_whole_file_roots,
};
use rmc_graph_model::{ItemKind, Node, NodeId, NodeKind};
use rmc_graph_query::model::{FunctionFilter, FunctionWithSignature, SelfKindFilter};
use rmc_graph_query::prelude::SnapshotFunctionsExt;
use rmc_graph_roles::{CodeRole, ExcludedByRole, RoleFilter, RoleMap};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};
use rmcp::ErrorData as McpError;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

pub fn lookup(
    directory: &str,
    dir_path: &Path,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: crate::params::LookupParams,
    page: ListPage,
    include_coverage: bool,
) -> Result<DiscoverResponse, McpError> {
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response("lookup", directory, page));
    };
    lookup_in_snapshot(
        directory,
        dir_path,
        snap,
        readiness.is_fresh(),
        params,
        page,
        include_coverage,
    )
}

/// `lookup` on an opened snapshot. `fresh` allows the source-text preview fallback.
pub fn lookup_in_snapshot(
    directory: &str,
    _dir_path: &Path,
    snap: &OpenedSnapshot,
    fresh: bool,
    params: crate::params::LookupParams,
    page: ListPage,
    include_coverage: bool,
) -> Result<DiscoverResponse, McpError> {
    validate_scope(snap, params.scope.as_ref())?;
    if let Some(kind) = params.kind.as_deref() {
        parse_lookup_kind(kind)?;
    }
    let mut diagnostics: Vec<DiscoverDiagnostic> = if params.fuzzy {
        min_score_notice(params.min_score).into_iter().collect()
    } else {
        params
            .min_score
            .map(|requested| DiscoverDiagnostic::RequestNotice {
                notice: "not_applied",
                field: "request.params.min_score".to_string(),
                requested: Some(serde_json::json!(requested)),
                applied: None,
                message: "lookup: min_score scores fuzzy matches only; an exact lookup (fuzzy=false) does not read it".to_string(),
            })
            .into_iter()
            .collect()
    };
    // The role filter: production code by default, as in every discover mode.
    let (filter, _) = RoleFilter::from_request(params.include_tests, params.include_examples, None);
    let roles = RoleMap::for_snapshot(snap).map_err(internal_error("role_map"))?;
    let admitted =
        admitted_compilations(snap, filter).map_err(internal_error("admitted_compilations"))?;
    let mut rows = if params.fuzzy {
        fuzzy_lookup(snap, &params)?
    } else {
        exact_lookup(snap, &params)?
    };
    let (excluded_by_role, removed) = retain_admitted_rows(&roles, filter, &mut rows);
    // F1: a miss is `empty` only when the declarations that could hold the name are complete;
    // a fuzzy hit in an incomplete scope says that more matches can be missing. Only the
    // compilations that the role filter admits count. An exact name that the graph holds, but
    // whose every declaration the role filter removed, is no dropped declaration: the miss says
    // which items the filter removed, and how to see them.
    // On-point slice 1 (proposal 7.3): a miss that the kind filter or a struct field explains
    // says so, and blames no declaration gap.
    let declarations = if params.fuzzy {
        fuzzy_declarations(snap, &admitted, params.scope.as_ref(), !rows.is_empty())
    } else if rows.is_empty() && !removed.is_empty() {
        Some(role_filter_miss(directory, &params, filter, &removed))
    } else if rows.is_empty() {
        match kind_filter_miss(directory, snap, &params, &roles, filter)? {
            Some(miss) => Some(miss),
            None => match struct_field_miss(directory, snap, &params)? {
                Some(miss) => Some(miss),
                None => exact_miss_declarations(directory, snap, &params, &admitted)?,
            },
        }
    } else {
        None
    };
    diagnostics.extend(declarations);
    if rows.is_empty() && !params.fuzzy && !params.name.contains("::") {
        diagnostics.push(DiscoverDiagnostic::LookupMiss {
            reason: "bare_exact_name",
            next_step: lookup_miss_next_step(Some(directory), fuzzy_retry(&params)?),
            message: "exact graph lookup did not find a bare name; retry with fuzzy=true or a fully qualified name".to_string(),
        });
    }
    rows.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| a.1.qualified_name.cmp(&b.1.qualified_name))
    });
    if params.fuzzy {
        // M-070: top-k must not list the same qualified_name twice (e.g. multi-instance nodes).
        dedupe_lookup_by_qname(&mut rows);
    } else if rows.len() > 1 {
        // An exact name with distinct declarations (resolution refused to pick one): each row is
        // one declaration, so none of them is the answer alone.
        diagnostics.push(DiscoverDiagnostic::AmbiguousName {
            name: params.name.clone(),
            declarations: rows.len(),
            message: format!(
                "`{}` names {} distinct declarations (for example in a lib and a bin target); \
                 each row is one of them: pass its file and span as the target",
                params.name,
                rows.len()
            ),
        });
    }
    let unknown_role_items = rows
        .iter()
        .filter(|(id, node, _)| lookup_role(&roles, *id, node) == CodeRole::Unknown)
        .count();
    push_role_filter_diagnostic(
        &mut diagnostics,
        "lookup",
        filter,
        excluded_by_role,
        unknown_role_items,
    );
    let total = rows.len();
    let (list_meta, rows) = page_list(rows, page);
    let mut facts = RowFacts::new(snap, page, include_coverage);
    let mut declarations =
        rmc_tools_common::declaration::DeclarationRenderer::new(snap).with_source(fresh);
    let mut candidates = Vec::new();
    for (idx, (id, node, score)) in rows.into_iter().enumerate() {
        let source = if params.fuzzy {
            MatchSource::FuzzyName
        } else {
            MatchSource::Exact
        };
        let mut candidate =
            candidate_from_node(&node, source, ScoreKind::Relevance, page.offset + idx + 1);
        candidate.match_info.score = Some(score);
        candidate.match_info.raw_score = Some(score);
        // An exact name that is not the definition's own name went through re-exports: give
        // each `pub use` step of that path, from the definition outward.
        if !params.fuzzy && node.qualified_name != params.name {
            let via = rmc_graph_view::re_export_path(snap, id, &params.name).map_err(|e| {
                McpError::internal_error(
                    format!("re_export_path: {e}"),
                    Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
                )
            })?;
            if !via.is_empty() {
                let via_wire: Vec<serde_json::Value> = via
                    .into_iter()
                    .map(|hop| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("path".to_owned(), serde_json::json!(hop.path));
                        if let Some(file) = hop.file {
                            obj.insert("file".to_owned(), serde_json::json!(file));
                            if let Some(line) = hop.line {
                                obj.insert("line_start".to_owned(), serde_json::json!(line));
                                obj.insert("line_end".to_owned(), serde_json::json!(line));
                            }
                        } else if let Some(line) = hop.line {
                            obj.insert("line".to_owned(), serde_json::json!(line));
                        }
                        if let Some(use_path) = hop.use_path {
                            obj.insert("use_path".to_owned(), serde_json::json!(use_path));
                        }
                        serde_json::Value::Object(obj)
                    })
                    .collect();
                candidate.details = Some(serde_json::json!({ "via": via_wire }));
            }
        }
        candidate.semantic_facts = facts.read(id, &node.qualified_name)?;
        // On-point slice 6b (proposal 12, lean rows: "lookup candidate"; review 16 I-14): the row
        // gives its `signature` and its first doc line, `doc`, in place of a `preview` that
        // mixed doc lines, doc headings and the signature. `summary: true` drops the doc line
        // and keeps the signature (proposal 7.8: signature, file, line and name in every row).
        let signature = facts.function_signature(id)?;
        candidate.signature = declarations
            .signature(&node, signature.as_ref())
            .map(serde_json::Value::String);
        if !page.summary {
            candidate.doc = first_doc_line(&node);
        }
        candidates.push(candidate);
    }
    let lookup_order_by = if params.fuzzy {
        "score_desc_then_name"
    } else {
        "qualified_name"
    };
    let mut response = response_with_candidates(
        "lookup",
        directory,
        params.scope,
        list_meta_with_total(list_meta, total).with_order_by(lookup_order_by),
        candidates,
        diagnostics,
    );
    facts.attach(&mut response);
    Ok(response)
}

/// The fuzzy retry of an exact miss (on-point slice 5, defect `02 I-5`): the same request with
/// `fuzzy: true`, keeping its filters (`kind`, `scope`, `include_tests`, `include_examples`).
pub(crate) fn fuzzy_retry(
    params: &crate::params::LookupParams,
) -> Result<serde_json::Value, McpError> {
    let mut suggested = serde_json::json!({
        "mode": "lookup",
        "params": {
            "name": params.name,
            "fuzzy": true,
            "min_score": 0.6
        }
    });
    if let Some(kind) = params.kind.as_deref() {
        suggested["params"]["kind"] = serde_json::json!(kind);
    }
    if let Some(scope) = params.scope.as_ref() {
        suggested["params"]["scope"] = serde_json::to_value(scope).map_err(serialize_error)?;
    }
    if let Some(include_tests) = params.include_tests {
        suggested["params"]["include_tests"] = serde_json::json!(include_tests);
    }
    if let Some(include_examples) = params.include_examples {
        suggested["params"]["include_examples"] = serde_json::json!(include_examples);
    }
    Ok(suggested)
}

/// The role of a lookup row. A crate node has the role of its base compilation, so the
/// `cfg(test)` copy of a library is found as the library. The copies of one item share its role.
fn lookup_role(roles: &RoleMap, id: NodeId, node: &Node) -> CodeRole {
    match node.kind {
        NodeKind::Crate => roles
            .compilation(roles.base_compilation(id))
            .map_or(CodeRole::Unknown, |compilation| compilation.role),
        _ => roles.role_of_node(id),
    }
}

/// One declaration that the role filter removed from the lookup rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemovedLookupRow {
    pub(crate) qualified_name: String,
    pub(crate) role: CodeRole,
    pub(crate) file: Option<String>,
}

/// Keep the lookup rows whose role `filter` admits, and count the removed declarations by role
/// (the copies of one declaration share a file, a span, and a name, and count one time). The
/// removed declarations come back too, one entry for each.
fn retain_admitted_rows(
    roles: &RoleMap,
    filter: RoleFilter,
    rows: &mut Vec<(NodeId, Node, f32)>,
) -> (ExcludedByRole, Vec<RemovedLookupRow>) {
    let mut excluded = ExcludedByRole::default();
    let mut seen = HashSet::new();
    let mut removed = Vec::new();
    rows.retain(|(id, node, _)| {
        let role = lookup_role(roles, *id, node);
        if filter.admits(role) {
            return true;
        }
        if seen.insert((node.file.clone(), node.span, node.qualified_name.clone())) {
            excluded.record(role);
            removed.push(RemovedLookupRow {
                qualified_name: node.qualified_name.clone(),
                role,
                file: node.file.clone(),
            });
        }
        false
    });
    (excluded, removed)
}

/// The miss of an exact name whose every declaration the role filter removed: the name is in the
/// graph, so the miss is no dropped declaration. It names the removed items and their roles, and
/// gives the request that shows them.
pub(crate) fn role_filter_miss(
    directory: &str,
    params: &crate::params::LookupParams,
    filter: RoleFilter,
    removed: &[RemovedLookupRow],
) -> DiscoverDiagnostic {
    let needs_tests = removed
        .iter()
        .any(|row| matches!(row.role, CodeRole::Test | CodeRole::TestSupport));
    let needs_examples = removed.iter().any(|row| row.role == CodeRole::ExampleBench);
    let mut suggested = serde_json::json!({
        "mode": "lookup",
        "params": { "name": params.name },
    });
    if needs_tests && !filter.include_tests {
        suggested["params"]["include_tests"] = serde_json::json!(true);
    }
    if needs_examples && !filter.include_examples {
        suggested["params"]["include_examples"] = serde_json::json!(true);
    }
    let items = removed
        .iter()
        .map(|row| match row.file.as_deref() {
            Some(file) => format!("`{}` ({}, in {file})", row.qualified_name, row.role.label()),
            None => format!("`{}` ({})", row.qualified_name, row.role.label()),
        })
        .collect::<Vec<_>>();
    let flags = [
        (needs_tests, "include_tests=true"),
        (needs_examples, "include_examples=true"),
    ]
    .into_iter()
    .filter_map(|(needed, flag)| needed.then_some(flag))
    .collect::<Vec<_>>();
    DiscoverDiagnostic::LookupMiss {
        reason: "outside_role_filter",
        next_step: lookup_miss_next_step(Some(directory), suggested),
        message: format!(
            "the graph has {}, but the role filter removes {}: pass {} to look up the name",
            items.join(" and "),
            if items.len() > 1 { "them" } else { "it" },
            flags.join(" and ")
        ),
    }
}

/// The snake-case item kind that `kind` accepts (`AssocFunction` → `assoc_function`).
fn kind_param_label(kind: ItemKind) -> String {
    let label = format!("{kind:?}");
    let mut out = String::with_capacity(label.len() + 4);
    for (index, character) in label.chars().enumerate() {
        if character.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(character.to_ascii_lowercase());
        } else {
            out.push(character);
        }
    }
    out
}

/// On-point slice 1 (proposal 7.3, defect `02 I-2`): the miss of an exact name that the graph
/// holds, in the scope and the role filter, but of another kind than `kind`. The kind filter
/// removed it; no declaration was dropped. `None` when the request has no kind or the name does
/// not resolve without it.
fn kind_filter_miss(
    directory: &str,
    snap: &OpenedSnapshot,
    params: &crate::params::LookupParams,
    roles: &RoleMap,
    filter: RoleFilter,
) -> Result<Option<DiscoverDiagnostic>, McpError> {
    let Some(kind) = params.kind.as_deref() else {
        return Ok(None);
    };
    let unfiltered = crate::params::LookupParams {
        kind: None,
        ..params.clone()
    };
    let mut rows = exact_lookup(snap, &unfiltered)?;
    rows.retain(|(id, node, _)| filter.admits(lookup_role(roles, *id, node)));
    let mut found = rows
        .iter()
        .map(|(_, node, _)| match (node.kind, node.item_kind) {
            (NodeKind::Item, Some(item_kind)) => kind_param_label(item_kind),
            (other, _) => format!("{other:?}").to_ascii_lowercase(),
        })
        .collect::<Vec<_>>();
    found.sort();
    found.dedup();
    let Some(first) = found.first().cloned() else {
        return Ok(None);
    };
    let mut suggested = serde_json::json!({
        "mode": "lookup",
        "params": { "name": params.name, "kind": first },
    });
    if let Some(scope) = params.scope.as_ref() {
        suggested["params"]["scope"] = serde_json::to_value(scope).map_err(serialize_error)?;
    }
    Ok(Some(DiscoverDiagnostic::LookupMiss {
        reason: "kind_mismatch",
        next_step: lookup_miss_next_step(Some(directory), suggested),
        message: format!(
            "`{}` is in the graph as kind {}, so the kind filter `kind: {kind}` did not match it; pass kind: {first}, or leave out kind",
            params.name,
            found.join(" and ")
        ),
    }))
}

/// On-point slice 1 (proposal 7.3, defect `0a 05-2`): the miss of `Type::field`, where `Type` is
/// a struct, a union, or an enum variant of the graph and `field` is one of its named fields.
/// Fields are not graph nodes, so lookup cannot find one; no declaration was dropped. `None`
/// when the name has no such parent or field.
fn struct_field_miss(
    directory: &str,
    snap: &OpenedSnapshot,
    params: &crate::params::LookupParams,
) -> Result<Option<DiscoverDiagnostic>, McpError> {
    let Some((parent, field)) = params.name.rsplit_once("::") else {
        return Ok(None);
    };
    if field.is_empty() || !field.chars().all(|c| c == '_' || c.is_alphanumeric()) {
        return Ok(None);
    }
    let Some((_, node)) = rmc_graph_query::resolve::resolve_qualified_name_with_node(snap, parent)
        .map_err(internal_error("resolve_qualified_name"))?
    else {
        return Ok(None);
    };
    if node.kind != NodeKind::Item
        || !matches!(
            node.item_kind,
            Some(ItemKind::Struct | ItemKind::Union | ItemKind::EnumVariant)
        )
    {
        return Ok(None);
    }
    let (Some(file), Some((start, end))) = (node.file.as_deref(), node.span) else {
        return Ok(None);
    };
    if !span_declares_field(snap, file, (start, end), field) {
        return Ok(None);
    }
    let kind = node.item_kind.map(kind_param_label).unwrap_or_default();
    Ok(Some(DiscoverDiagnostic::LookupMiss {
        reason: "struct_field",
        next_step: lookup_miss_next_step(
            Some(directory),
            serde_json::json!({
                "mode": "lookup",
                "params": { "name": parent },
            }),
        ),
        message: format!(
            "`{field}` is a field of the {kind} `{parent}` ({file}); fields are not graph nodes, so lookup does not find them: look up `{parent}`, or read its fields with observe show_body"
        ),
    }))
}

/// Whether the source of the item at `span` in `file` declares a named field `field`: the
/// identifier, then `:` (not `::`). The source is read only when the file matches the snapshot.
fn span_declares_field(snap: &OpenedSnapshot, file: &str, span: (u32, u32), field: &str) -> bool {
    if snap.line_to_byte(file).is_err() {
        return false;
    }
    let Ok(relative) = rmc_workspace_fs::WorkspaceRel::new(file) else {
        return false;
    };
    let length = span.1.saturating_sub(span.0) as usize;
    if length == 0 || length > rmc_workspace_fs::MAX_READ_BYTES {
        return false;
    }
    let Ok(read) = snap
        .workspace()
        .read_range_bounded(&relative, u64::from(span.0), length)
    else {
        return false;
    };
    let text = String::from_utf8_lossy(read.bytes());
    let is_ident = |c: char| c == '_' || c.is_alphanumeric();
    text.match_indices(field).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = &text[at + field.len()..];
        before.is_none_or(|c| !is_ident(c))
            && after.chars().next().is_none_or(|c| !is_ident(c))
            && after.trim_start().starts_with(':')
            && !after.trim_start().starts_with("::")
    })
}

/// Keep first row per `qualified_name` (caller sorts best-score first).
pub(crate) fn dedupe_lookup_by_qname(rows: &mut Vec<(NodeId, Node, f32)>) {
    let mut seen = HashSet::new();
    rows.retain(|(_, node, _)| seen.insert(node.qualified_name.clone()));
}

fn exact_lookup(
    snap: &OpenedSnapshot,
    params: &crate::params::LookupParams,
) -> Result<Vec<(NodeId, Node, f32)>, McpError> {
    let matches = |node: &Node| -> Result<bool, McpError> {
        Ok(node_matches_scope(node, params.scope.as_ref())
            && node_matches_kind(node, params.kind.as_deref())?)
    };
    // On-point slice 5 (defect `02 I-4`): a bare name resolves to the crate's root module, so
    // `kind: crate` reads the crate nodes of that name. A library and its `cfg(test)` copy are
    // one row (the library's).
    if params
        .kind
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("crate"))
    {
        return lookup_crates(snap, params);
    }
    if let Some((id, node)) =
        rmc_graph_query::resolve::resolve_qualified_name_with_node(snap, &params.name)
            .map_err(internal_error("resolve_qualified_name"))?
    {
        return Ok(if matches(&node)? {
            vec![(id, node, 1.0)]
        } else {
            Vec::new()
        });
    }
    // Resolution gives no node also when several distinct declarations have the name (two
    // source anchors, or a lib and a bin). The name is not absent then: give each declaration
    // one time (a declaration and its `cfg(test)` copy share a file and a span).
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (id, node) in snap
        .lookup_all_by_qualified_name(&params.name)
        .map_err(internal_error("lookup_all_by_qualified_name"))?
    {
        if matches(&node)? && seen.insert((node.file.clone(), node.span)) {
            rows.push((id, node, 1.0));
        }
    }
    // On-point slice 5 (defect `0a 15-4`): a path written without the generic arguments of its
    // impl (`m::Builder::build` for `m::Builder<P, T>::build`) names the same item.
    if rows.is_empty() && params.name.contains("::") && !params.name.contains('<') {
        let wanted = without_generic_arguments(&params.name);
        let mut found = Vec::new();
        for (id, node) in snapshot_nodes(snap)? {
            if node.qualified_name.contains('<')
                && without_generic_arguments(&node.qualified_name) == wanted
                && matches(&node)?
            {
                found.push((is_test_copy(snap, &node)?, id, node));
            }
        }
        found.sort_by_key(|(test_copy, id, _)| (*test_copy, *id));
        for (_, id, node) in found {
            if seen.insert((node.file.clone(), node.span)) {
                rows.push((id, node, 1.0));
            }
        }
    }
    Ok(rows)
}

/// The crate nodes named `params.name` that the request scope admits, one for each declaration:
/// a library and its `cfg(test)` copy share a root file and are one row, the library's.
fn lookup_crates(
    snap: &OpenedSnapshot,
    params: &crate::params::LookupParams,
) -> Result<Vec<(NodeId, Node, f32)>, McpError> {
    let mut crates = snapshot_nodes(snap)?
        .into_iter()
        .filter(|(_, node)| {
            node.kind == NodeKind::Crate
                && node.qualified_name == params.name
                && node_matches_scope(node, params.scope.as_ref())
        })
        .collect::<Vec<_>>();
    crates.sort_by_key(|(id, node)| (node.crate_target_kind.as_deref() == Some("test"), *id));
    let mut seen = HashSet::new();
    Ok(crates
        .into_iter()
        .filter(|(_, node)| seen.insert(node.file.clone()))
        .map(|(id, node)| (id, node, 1.0))
        .collect())
}

/// Whether `node` belongs to a `cfg(test)` copy (its crate's target kind is `test`).
fn is_test_copy(snap: &OpenedSnapshot, node: &Node) -> Result<bool, McpError> {
    let Some(crate_id) = node.crate_id else {
        return Ok(false);
    };
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    Ok(snap
        .node(&rtxn, crate_id)
        .map_err(internal_error("node"))?
        .is_some_and(|krate| krate.crate_target_kind.as_deref() == Some("test")))
}

/// The `declarations_incomplete` diagnostic of an exact miss, or `None` when the miss is proved.
///
/// A node with the qualified name `c::m::leaf` is declared in a compilation of the crate `c`
/// (a canonical declaration of any module, or an impl member, of that crate), or it is a facade
/// spelling: a binding of a module on the path re-exports it, or the path goes through a
/// re-exported module of another crate (`pub use other::m;`). So the miss is proved only when the
/// Declarations of every compilation that [`module_walk`] reaches and the Bindings of every module
/// that it reaches are complete. A bare name can only be a crate, and a name that the request
/// scope excludes cannot match: both are proved without a read. Only the compilations that the
/// role filter admits (`admitted`) can hold an admitted row, so only they count.
fn exact_miss_declarations(
    directory: &str,
    snap: &OpenedSnapshot,
    params: &crate::params::LookupParams,
    admitted: &[ScopeCompilation],
) -> Result<Option<DiscoverDiagnostic>, McpError> {
    use rmc_graph_query::declaration_completeness::DeclarationScope;
    use rmc_tools_discover_model::discover::declarations::{
        DeclarationCheck, compilations_label, scope_declarations,
    };
    let name = params.name.as_str();
    if let Some(scope) = params.scope.as_ref() {
        let excluded = scope
            .crate_name
            .as_deref()
            .is_some_and(|crate_name| !qualified_name_in_module(name, crate_name))
            || scope
                .module
                .as_deref()
                .is_some_and(|module| !qualified_name_in_module(name, module));
        if excluded {
            return Ok(None);
        }
    }
    let segments = name.split("::").collect::<Vec<_>>();
    if segments.len() == 1 && !name.contains('<') {
        return Ok(None);
    }
    let meaning = "the name is not proved absent: it can be a declaration that the build dropped";
    if name.contains('<') || segments.iter().any(|segment| segment.is_empty()) {
        // Not a crate-rooted path (`<T as Trait>::m`): any admitted compilation can hold it.
        let selected = admitted.iter().collect::<Vec<_>>();
        let names = admitted
            .iter()
            .map(|compilation| compilation.name.as_str())
            .collect::<Vec<_>>();
        return Ok(scope_declarations(
            snap,
            &selected,
            compilations_label(&names, true),
            "lookup",
            false,
            meaning,
        ));
    }
    let first = segments[0];
    let all_crates = snap
        .lookup_all_by_qualified_name(first)
        .map_err(internal_error("lookup_all_by_qualified_name"))?
        .into_iter()
        .filter(|(_, node)| node.kind == NodeKind::Crate)
        .collect::<Vec<_>>();
    let admitted_ids = admitted
        .iter()
        .map(|compilation| compilation.id)
        .collect::<HashSet<_>>();
    let crates = all_crates
        .iter()
        .filter(|(id, _)| admitted_ids.contains(id))
        .cloned()
        .collect::<Vec<_>>();
    if crates.is_empty() && !all_crates.is_empty() {
        // Every compilation of the crate is test or example code: the role filter removes every
        // name that it can hold.
        return Ok(Some(DiscoverDiagnostic::LookupMiss {
            reason: "outside_role_filter",
            next_step: lookup_miss_next_step(
                Some(directory),
                serde_json::json!({
                    "mode": "lookup",
                    "params": {
                        "name": params.name,
                        "include_tests": true,
                        "include_examples": true
                    }
                }),
            ),
            message: format!(
                "the crate `{first}` holds only test or example code, which the role filter \
                 removes: pass include_tests=true or include_examples=true to look up its names"
            ),
        }));
    }
    if crates.is_empty() {
        // Every workspace declaration's qualified name starts with its crate name.
        return Ok(Some(DiscoverDiagnostic::LookupMiss {
            reason: "not_a_workspace_crate",
            next_step: lookup_miss_next_step(
                Some(directory),
                serde_json::json!({
                    "mode": "lookup",
                    "params": { "name": segments[segments.len() - 1], "fuzzy": true }
                }),
            ),
            message: format!(
                "no workspace crate is named `{first}`: the graph holds the declarations of the \
                 workspace crates (a dependency's items are not declarations of the graph)"
            ),
        }));
    }
    let walk = module_walk(snap, &crates, &segments)?;
    let scopes = walk
        .compilations
        .keys()
        .map(|krate| DeclarationScope::Compilation(*krate))
        .collect::<Vec<_>>();
    let names = walk
        .compilations
        .values()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut check = DeclarationCheck::read(snap, &scopes);
    let mut modules = walk.modules.iter().copied().map(Some).collect::<Vec<_>>();
    if walk.missing_root {
        modules.push(None);
    }
    let bindings_not_proved = bindings_state(snap, &modules)?;
    let label = compilations_label(&names, false);
    if let Some(state) = bindings_not_proved {
        check = check.with_bindings(state);
    }
    Ok(check.diagnostic("lookup", label, false, Vec::new(), meaning))
}

/// The modules that could hold or re-export the leaf of an exact name, and the compilations that
/// could declare it.
struct ModuleWalk {
    /// Every module that the walk reached, the roots included.
    modules: BTreeSet<NodeId>,
    /// The compilations that own a reached module (each with its crate name).
    compilations: BTreeMap<NodeId, String>,
    /// A compilation of the first segment's crate has no root module.
    missing_root: bool,
}

/// Walk the middle segments of `segments` from the root module of each compilation in `crates`.
///
/// Each segment leads to the canonical child module of the same compilation and through every
/// module binding with that name, for example `pub use other::inner;`, also into another crate.
/// The leaf is then a declaration of a compilation that owns a reached module (an item of the
/// module, or an impl member anywhere in that compilation), or a binding of a reached module. So
/// a miss is proved only when the Declarations of those compilations and the Bindings of every
/// reached module are complete. A segment that leads nowhere ends the walk: the name can then
/// exist only through a declaration or a binding that the build dropped, and the keys of the
/// modules already reached report that.
fn module_walk(
    snap: &OpenedSnapshot,
    crates: &[(NodeId, Node)],
    segments: &[&str],
) -> Result<ModuleWalk, McpError> {
    let mut walk = ModuleWalk {
        modules: BTreeSet::new(),
        compilations: BTreeMap::new(),
        missing_root: false,
    };
    let mut roots = Vec::new();
    for (krate, node) in crates {
        walk.compilations
            .insert(*krate, node.qualified_name.clone());
        match snap
            .find_root_module_of(*krate)
            .map_err(internal_error("find_root_module_of"))?
        {
            Some(root) => roots.push(root),
            None => walk.missing_root = true,
        }
    }
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut frontier = BTreeMap::new();
    for root in roots {
        match rtxn.node(root).map_err(internal_error("node"))? {
            Some(node) => {
                frontier.insert(root, node);
            }
            None => walk.missing_root = true,
        }
    }
    walk.modules.extend(frontier.keys().copied());
    let middle = &segments[1..segments.len().saturating_sub(1)];
    for segment in middle {
        let mut next = BTreeMap::new();
        for (module_id, module) in &frontier {
            let child = format!("{}::{segment}", module.qualified_name);
            for id in rtxn
                .nodes_for_qualified_name(&child)
                .map_err(internal_error("nodes_for_qualified_name"))?
            {
                let id = id.map_err(internal_error("nodes_for_qualified_name"))?;
                if let Some(node) = rtxn.node(id).map_err(internal_error("node"))?
                    && node.kind == NodeKind::Module
                    && node.crate_id == module.crate_id
                {
                    next.insert(id, node);
                }
            }
            for binding in rtxn
                .bindings_for_from_module(*module_id)
                .map_err(internal_error("bindings_for_from_module"))?
            {
                let binding = binding.map_err(internal_error("bindings_for_from_module"))?;
                if binding.visible_name != *segment {
                    continue;
                }
                if let Some(target) = rtxn.node(binding.target).map_err(internal_error("node"))?
                    && target.kind == NodeKind::Module
                {
                    next.insert(binding.target, target);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        for (id, node) in &next {
            walk.modules.insert(*id);
            if let Some(krate) = node.crate_id
                && !walk.compilations.contains_key(&krate)
            {
                let name = rtxn
                    .node(krate)
                    .map_err(internal_error("node"))?
                    .map_or_else(|| node.qualified_name.clone(), |krate| krate.qualified_name);
                walk.compilations.insert(krate, name);
            }
        }
        frontier = next;
    }
    Ok(walk)
}

/// `None` when every module's Bindings key is `Complete`; else `incomplete` or `unavailable`.
fn bindings_state(
    snap: &OpenedSnapshot,
    modules: &[Option<NodeId>],
) -> Result<Option<&'static str>, McpError> {
    use rmc_graph_model::{CoverageKey, CoverageState, ResolutionScope, SemanticCapability};
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut state = None;
    for module in modules {
        let Some(module) = module else {
            state = state.or(Some("unavailable"));
            continue;
        };
        let key = CoverageKey::new(
            ResolutionScope::SemanticNode(*module),
            SemanticCapability::Bindings,
        );
        match rtxn
            .coverage_state(&key)
            .map_err(internal_error("coverage_state"))?
        {
            Some(CoverageState::Complete | CoverageState::NotApplicable) => {}
            Some(CoverageState::Incomplete { .. }) => state = Some("incomplete"),
            None => state = state.or(Some("unavailable")),
        }
    }
    Ok(state)
}

/// The `declarations_incomplete` diagnostic of a fuzzy lookup: fuzzy names match the canonical
/// declarations of the compilations that the request scope can match (every compilation without
/// a scope). Non-advisory on both misses and hits (`complete: false`), matching `by_content`,
/// `similar_to`, `cluster`, `by_signature`, and `list_contents` under one completeness rule.
fn fuzzy_declarations(
    snap: &OpenedSnapshot,
    admitted: &[ScopeCompilation],
    scope: Option<&DiscoverScope>,
    hit: bool,
) -> Option<DiscoverDiagnostic> {
    use rmc_tools_discover_model::discover::declarations::request_scope_declarations;
    let meaning = if hit {
        "the rows are true, but more matches can be missing"
    } else {
        "the miss is not proved: a matching declaration can be one that the build dropped"
    };
    request_scope_declarations(
        snap,
        admitted,
        scope.and_then(|scope| scope.crate_name.as_deref()),
        scope.and_then(|scope| scope.module.as_deref()),
        "lookup",
        false,
        meaning,
    )
}

/// The default `min_score` of a fuzzy lookup.
const DEFAULT_MIN_SCORE: f32 = 0.6;

/// The `min_score` that a fuzzy lookup applies: the request value in `0.0..=1.0`, else the
/// nearest end of that range.
fn applied_min_score(requested: Option<f32>) -> f32 {
    requested.unwrap_or(DEFAULT_MIN_SCORE).clamp(0.0, 1.0)
}

/// On-point slice 1 (proposal 7.4.7, defect `02 I-6`): a `min_score` outside `0.0..=1.0` is
/// clamped, and the response says so.
pub(crate) fn min_score_notice(requested: Option<f32>) -> Option<DiscoverDiagnostic> {
    let requested = requested?;
    let applied = applied_min_score(Some(requested));
    (applied != requested).then(|| DiscoverDiagnostic::RequestNotice {
        notice: "clamped",
        field: "request.params.min_score".to_string(),
        requested: Some(serde_json::json!(requested)),
        applied: Some(serde_json::json!(applied)),
        message: format!(
            "lookup: min_score {requested} is outside 0.0..=1.0, so {applied} was applied"
        ),
    })
}

fn fuzzy_lookup(
    snap: &OpenedSnapshot,
    params: &crate::params::LookupParams,
) -> Result<Vec<(NodeId, Node, f32)>, McpError> {
    let min_score = applied_min_score(params.min_score);
    let needle = params.name.to_ascii_lowercase();
    let needle_key = case_style_key(&params.name);
    let mut rows = Vec::new();
    for (id, node) in snapshot_nodes(snap)? {
        // On-point slice 5 (defect `0a 02-1`): the workspace node (its name is the root path) is
        // never a lookup row.
        if node.kind == NodeKind::Workspace {
            continue;
        }
        if !node_matches_scope(&node, params.scope.as_ref())
            || !node_matches_kind(&node, params.kind.as_deref())?
        {
            continue;
        }
        let qn = node.qualified_name.to_ascii_lowercase();
        let display = node.display_name.to_ascii_lowercase();
        let display_key = case_style_key(&node.display_name);
        let score = if qn == needle || display == needle {
            1.0
        } else if qn.ends_with(&format!("::{needle}")) {
            0.92
        } else if !needle_key.is_empty() && display_key == needle_key {
            // On-point slice 5 (defect `02 I-11`): the same name in another case style
            // (`SessionId` and `session_id`).
            0.9
        } else if display.contains(&needle) {
            0.78
        } else if !needle_key.is_empty() && display_key.contains(&needle_key) {
            0.74
        } else if qn.contains(&needle) {
            0.68
        } else {
            segment_score(&needle, &qn)
        };
        if score >= min_score {
            rows.push((id, node, score));
        }
    }
    Ok(rows)
}

/// A name without its case style: lower case, with no `_` (`SessionId`, `session_id` and
/// `SESSION_ID` give `sessionid`). Generic arguments are left out.
pub(crate) fn case_style_key(name: &str) -> String {
    name.split('<')
        .next()
        .unwrap_or(name)
        .chars()
        .filter(|character| *character != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// A qualified name without the generic arguments of its types (`m::Builder<P, T>::build` gives
/// `m::Builder::build`); a `<T as Trait>` segment keeps its brackets, without the trait's
/// arguments.
pub(crate) fn without_generic_arguments(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut depth = 0usize;
    let mut previous: Option<char> = None;
    for character in name.chars() {
        if depth > 0 {
            match character {
                '<' => depth += 1,
                '>' => depth -= 1,
                _ => {}
            }
            continue;
        }
        if character == '<' && previous.is_some_and(|c| c == '_' || c.is_alphanumeric()) {
            depth = 1;
            continue;
        }
        out.push(character);
        previous = Some(character);
    }
    out
}

fn segment_score(needle: &str, haystack: &str) -> f32 {
    let parts = needle
        .split("::")
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return 0.0;
    }
    let matched = parts
        .iter()
        .filter(|part| haystack.contains(**part))
        .count();
    if matched == 0 {
        0.0
    } else {
        0.5 + (matched as f32 / parts.len() as f32) * 0.15
    }
}

pub fn by_signature(
    directory: &str,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: BySignatureParams,
    page: ListPage,
    include_coverage: bool,
) -> Result<DiscoverResponse, McpError> {
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response(
            "by_signature",
            directory,
            page,
        ));
    };
    by_signature_in_snapshot(directory, snap, params, page, include_coverage)
}

/// `by_signature` on an opened snapshot.
pub fn by_signature_in_snapshot(
    directory: &str,
    snap: &OpenedSnapshot,
    params: BySignatureParams,
    page: ListPage,
    include_coverage: bool,
) -> Result<DiscoverResponse, McpError> {
    let crate_name = params.scope.crate_name.clone().ok_or_else(|| {
        rmc_tools_common::wire_errors::missing_field(
            "request.params.scope.crate_name",
            "by_signature requires a workspace crate",
        )
    })?;
    validate_scope(snap, Some(&params.scope))?;
    let crate_id = resolve_crate_id(snap, &crate_name)?;
    let (role_filter, _) =
        RoleFilter::from_request(params.include_tests, params.include_examples, None);
    let roles = RoleMap::for_snapshot(snap).map_err(internal_error("role_map"))?;
    let crate_compilations = same_name_compilations(snap, crate_id)?;
    let filter = FunctionFilter {
        min_param_count: params.min_param_count,
        has_param_type: params.has_param_type,
        returns_type_pattern: params.returns_type_pattern,
        is_async: params.is_async,
        self_kind: map_self_kind(params.self_kind),
    };
    let mut by_rep: HashMap<NodeId, FunctionWithSignature> = HashMap::new();
    for &compilation_id in &crate_compilations {
        let comp_rows: Vec<FunctionWithSignature> = snap
            .functions_with_filter(compilation_id, &filter)
            .map_err(internal_error("functions_with_filter"))?;
        for row in comp_rows {
            let rep = roles.representative(row.target);
            match by_rep.entry(rep) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(row);
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    if row.target == rep {
                        slot.insert(row);
                    }
                }
            }
        }
    }
    let mut rows: Vec<FunctionWithSignature> = by_rep.into_values().collect();
    rows.sort_by(|a, b| {
        a.qualified_name
            .cmp(&b.qualified_name)
            .then_with(|| a.target.cmp(&b.target))
    });
    if let Some(module_qname) = params.scope.module.as_deref() {
        let module_ids = resolve_scope_module_ids(snap, module_qname)?;
        let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
        let mut filtered = Vec::with_capacity(rows.len());
        for row in rows {
            if node_in_module(snap, &rtxn, row.target, &module_ids, module_qname)? {
                filtered.push(row);
            }
        }
        rows = filtered;
    }
    let mut excluded_by_role = ExcludedByRole::default();
    rows.retain(|row| {
        let role = roles.role_of_node(row.target);
        if role_filter.admits(role) {
            return true;
        }
        excluded_by_role.record(role);
        false
    });
    let unknown_role_items = rows
        .iter()
        .filter(|row| roles.role_of_node(row.target) == CodeRole::Unknown)
        .count();
    let total = rows.len();
    let (list_meta, rows) = page_list(rows, page);
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut facts = RowFacts::new(snap, page, include_coverage);
    // On-point slice 6a (defect `05 I-2`): the one declaration renderer of both tools; the
    // header as the source writes it (generics, lifetimes, `where`), else the graph form.
    let mut declarations = rmc_tools_common::declaration::DeclarationRenderer::new(snap);
    let mut candidates = Vec::new();
    for (idx, row) in rows.into_iter().enumerate() {
        let Some(node) = snap
            .node(&rtxn, row.target)
            .map_err(internal_error("node"))?
        else {
            continue;
        };
        let mut candidate = candidate_from_node(
            &node,
            MatchSource::Signature,
            ScoreKind::Boolean,
            page.offset + idx + 1,
        );
        candidate.match_info.score = Some(1.0);
        if candidate.visibility.is_none() {
            candidate.visibility = declarations.visibility(&node);
        }
        // One signature shape: the rendered one-line signature, with and without `summary`. The
        // structured form (each param's `by_ref` and `mutability` only repeat its `ty`) is the
        // `typed_signature` of the row's facts, which `include_coverage` sends.
        candidate.signature = Some(serde_json::Value::String(
            declarations
                .signature(&node, Some(&row.signature))
                .unwrap_or_else(|| render_function_signature_preview(&node, &row.signature)),
        ));
        candidate.semantic_facts = facts.read(row.target, &node.qualified_name)?;
        candidates.push(candidate);
    }
    let mut diagnostics = Vec::new();
    if candidates.is_empty() && total == 0 {
        // On-point slice 5 (defect `05 I-9`): the population is the functions of the scope that
        // the role filter keeps, before the signature filters (it was the 0 rows after them).
        let scope_population = signature_scope_population(
            snap,
            &crate_compilations,
            params.scope.module.as_deref(),
            &roles,
            role_filter,
        )?;
        diagnostics.push(DiscoverDiagnostic::NoFilterMatches {
            mode: "by_signature",
            reason: "filter_excluded_all",
            scope_population,
            message: format!(
                "signature filters matched none of the {scope_population} functions of the resolved scope"
            ),
        });
    }
    push_role_filter_diagnostic(
        &mut diagnostics,
        "by_signature",
        role_filter,
        excluded_by_role,
        unknown_role_items,
    );
    diagnostics.extend(admitted_crate_declarations(
        snap,
        &crate_compilations,
        role_filter,
        "by_signature",
    )?);
    let mut response = response_with_candidates(
        "by_signature",
        directory,
        Some(params.scope),
        list_meta_with_total(list_meta, total),
        candidates,
        diagnostics,
    );
    facts.attach(&mut response);
    Ok(response)
}

/// The functions of a `by_signature` scope before its signature filters: the functions of the
/// crate's compilations (each copy one time), of the scope module when it is set, that the role
/// filter keeps.
fn signature_scope_population(
    snap: &OpenedSnapshot,
    compilations: &BTreeSet<NodeId>,
    module: Option<&str>,
    roles: &RoleMap,
    role_filter: RoleFilter,
) -> Result<usize, McpError> {
    let every = FunctionFilter {
        min_param_count: None,
        has_param_type: None,
        returns_type_pattern: None,
        is_async: None,
        self_kind: None,
    };
    let mut representatives = BTreeSet::new();
    for &compilation in compilations {
        for row in snap
            .functions_with_filter(compilation, &every)
            .map_err(internal_error("functions_with_filter"))?
        {
            representatives.insert(roles.representative(row.target));
        }
    }
    let module_ids = module
        .map(|module| resolve_scope_module_ids(snap, module))
        .transpose()?;
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut count = 0usize;
    for target in representatives {
        if let (Some(module_ids), Some(module)) = (module_ids.as_ref(), module)
            && !node_in_module(snap, &rtxn, target, module_ids, module)?
        {
            continue;
        }
        if role_filter.admits(roles.role_of_node(target)) {
            count += 1;
        }
    }
    Ok(count)
}

pub fn by_attribute(
    directory: &str,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: ByAttributeParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response(
            "by_attribute",
            directory,
            page,
        ));
    };
    by_attribute_in_snapshot(directory, snap, params, page)
}

/// `by_attribute` on an opened snapshot.
pub fn by_attribute_in_snapshot(
    directory: &str,
    snap: &OpenedSnapshot,
    params: ByAttributeParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let crate_name = params.scope.crate_name.clone().ok_or_else(|| {
        rmc_tools_common::wire_errors::missing_field(
            "request.params.scope.crate_name",
            "by_attribute requires a workspace crate",
        )
    })?;
    validate_scope(snap, Some(&params.scope))?;
    let crate_id = resolve_crate_id(snap, &crate_name)?;
    // The role filter: production code by default, as in every discover mode.
    let (filter, _) = RoleFilter::from_request(params.include_tests, params.include_examples, None);
    let roles = RoleMap::for_snapshot(snap).map_err(internal_error("role_map"))?;
    // The scan reads every compilation of the crate (the crate and its `cfg(test)` copy), so the
    // role filter can count the test items that it removes.
    let crate_compilations = same_name_compilations(snap, crate_id)?;
    let mut rows = items_with_attribute_in(snap, &crate_compilations, &roles, &params.pattern)
        .map_err(internal_error("items_with_attribute"))?;
    if !params.include_doc_matches.unwrap_or(false) {
        rows.retain(|row| row.match_location == "attr");
    }
    if let Some(module_qname) = params.scope.module.as_deref() {
        let module_ids = resolve_scope_module_ids(snap, module_qname)?;
        let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
        let mut filtered = Vec::with_capacity(rows.len());
        for row in rows {
            if node_in_module(snap, &rtxn, row.target, &module_ids, module_qname)? {
                filtered.push(row);
            }
        }
        rows = filtered;
    }
    let mut excluded_by_role = ExcludedByRole::default();
    rows.retain(|row| {
        let role = roles.role_of_node(row.target);
        if filter.admits(role) {
            return true;
        }
        excluded_by_role.record(role);
        false
    });
    let unknown_role_items = rows
        .iter()
        .filter(|row| roles.role_of_node(row.target) == CodeRole::Unknown)
        .count();
    let mut diagnostics = Vec::new();
    push_role_filter_diagnostic(
        &mut diagnostics,
        "by_attribute",
        filter,
        excluded_by_role,
        unknown_role_items,
    );
    diagnostics.extend(admitted_crate_declarations(
        snap,
        &crate_compilations,
        filter,
        "by_attribute",
    )?);
    diagnostics.push(DiscoverDiagnostic::NotScanned {
        mode: "by_attribute",
        what: "struct_field_attributes",
        message: "by_attribute reads the attributes of items and enum variants; the graph does not store the attributes of struct fields, so a field attribute is not a row".to_string(),
    });
    let total = rows.len();
    let (list_meta, rows) = page_list(rows, page);
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut candidates = Vec::new();
    for (idx, row) in rows.into_iter().enumerate() {
        let Some(node) = snap
            .node(&rtxn, row.target)
            .map_err(internal_error("node"))?
        else {
            continue;
        };
        let mut candidate = candidate_from_node(
            &node,
            MatchSource::Attribute,
            ScoreKind::Boolean,
            page.offset + idx + 1,
        );
        candidate.match_info.score = Some(1.0);
        candidate.details = Some(serde_json::json!({
            "matched_attribute": row.matched_attribute,
            "match_location": row.match_location
        }));
        candidates.push(candidate);
    }
    Ok(response_with_candidates(
        "by_attribute",
        directory,
        Some(params.scope),
        list_meta_with_total(list_meta, total),
        candidates,
        diagnostics,
    ))
}

/// The compilations with the name of the crate `crate_id`: the crate and its `cfg(test)` copy
/// (a copy is a second crate node with the same name).
fn same_name_compilations(
    snap: &OpenedSnapshot,
    crate_id: NodeId,
) -> Result<BTreeSet<NodeId>, McpError> {
    let crates = compilations(snap).map_err(internal_error("compilations"))?;
    let Some(name) = crates
        .iter()
        .find(|(id, _)| *id == crate_id)
        .map(|(_, node)| node.qualified_name.clone())
    else {
        return Ok(BTreeSet::from([crate_id]));
    };
    Ok(crates
        .into_iter()
        .filter(|(_, node)| node.qualified_name == name)
        .map(|(id, _)| id)
        .collect())
}

/// The compilations belonging to the same base Cargo target as `crate_id` (the target itself and
/// its `cfg(test)` copy, never an unrelated `bin`/`lib`/`example` target sharing the same crate
/// name).
fn same_target_compilations(
    snap: &OpenedSnapshot,
    roles: &RoleMap,
    crate_id: NodeId,
) -> Result<BTreeSet<NodeId>, McpError> {
    let base = roles.base_compilation(crate_id);
    let crates = compilations(snap).map_err(internal_error("compilations"))?;
    let mut matching: BTreeSet<NodeId> = crates
        .into_iter()
        .filter(|(id, _)| roles.base_compilation(*id) == base)
        .map(|(id, _)| id)
        .collect();
    matching.insert(crate_id);
    Ok(matching)
}

/// The `declarations_incomplete` diagnostic of a filter over one crate (`by_attribute`): the
/// compilations of `crate_compilations` that the role filter admits (the `cfg(test)` copy only
/// with `include_tests`). Not advisory: a dropped declaration has no node, so the filter cannot
/// match it.
fn admitted_crate_declarations(
    snap: &OpenedSnapshot,
    crate_compilations: &BTreeSet<NodeId>,
    filter: RoleFilter,
    mode: &'static str,
) -> Result<Option<DiscoverDiagnostic>, McpError> {
    let admitted =
        admitted_compilations(snap, filter).map_err(internal_error("admitted_compilations"))?;
    let selected = admitted
        .iter()
        .filter(|compilation| crate_compilations.contains(&compilation.id))
        .collect::<Vec<_>>();
    let names = selected
        .iter()
        .map(|compilation| compilation.name.as_str())
        .collect::<Vec<_>>();
    Ok(scope_declarations(
        snap,
        &selected,
        compilations_label(&names, false),
        mode,
        false,
        "the rows are true, but the list can miss items that the build dropped",
    ))
}

pub fn list_contents(
    directory: &str,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: ListContentsParams,
    page: ListPage,
    include_coverage: bool,
) -> Result<DiscoverResponse, McpError> {
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response(
            "list_contents",
            directory,
            page,
        ));
    };
    list_contents_in_snapshot(directory, snap, params, page, include_coverage)
}

/// `list_contents` on an opened snapshot.
pub fn list_contents_in_snapshot(
    directory: &str,
    snap: &OpenedSnapshot,
    mut params: ListContentsParams,
    page: ListPage,
    include_coverage: bool,
) -> Result<DiscoverResponse, McpError> {
    let target_field = if params.target.is_some() || params.scope.is_none() {
        "request.params.target"
    } else {
        "request.params.scope"
    };
    let input = params
        .target
        .take()
        .or_else(|| params.scope.take())
        .ok_or_else(|| {
        rmc_tools_common::wire_errors::missing_field(
            "request.params.target",
            r#"list_contents requires a target, for example {"target":{"qualified_name":"my_crate::module"}}"#,
        )
    })?;
    let roles = RoleMap::for_snapshot(snap).map_err(internal_error("role_map"))?;
    let (target, scan_roots) = if let Some(file) = bare_file_target(&input) {
        let (rel_file, resolved) = resolve_whole_file_roots(snap, &roles, file, target_field)?;
        let roots = match &resolved {
            WholeFileResolution::ModuleRoots(roots) => roots.iter().map(|r| r.id).collect(),
            _ => Vec::new(),
        };
        (ListTarget::WholeFile(rel_file, resolved), roots)
    } else {
        resolve_node_list_target(snap, &roles, &input, target_field)?
    };
    let kinds = list_kinds(params.item_kinds.as_deref(), params.include_modules)?;
    let (role_filter, _) =
        RoleFilter::from_request(params.include_tests, params.include_examples, None);
    let mut hidden_by_visibility = BTreeMap::new();
    let mut visited = HashSet::new();
    let pub_only = params.pub_only.unwrap_or(false);
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    if params.max_depth == Some(0) {
        return Err(rmc_tools_common::wire_errors::request_error(
            "value_out_of_range",
            "request.params.max_depth",
        )
        .value(0)
        .detail("max_depth must be at least 1")
        .into_error());
    }
    if params.max_bytes == Some(0) {
        return Err(rmc_tools_common::wire_errors::request_error(
            "value_out_of_range",
            "request.params.max_bytes",
        )
        .value(0)
        .detail("max_bytes must be at least 1")
        .into_error());
    }
    if params.format == Some(ListContentsFormat::Outline) {
        return crate::outline_contents::list_contents_outline(
            crate::outline_contents::OutlineRequest {
                directory,
                snap,
                roles: &roles,
                rtxn: &rtxn,
                target,
                scan_roots: &scan_roots,
                params: &params,
                page,
            },
        );
    }
    let query = CollectChildrenQuery {
        recursive: params.recursive.unwrap_or(false),
        max_depth: params.max_depth,
        include_modules: kinds.modules,
        item_kinds: kinds.items.as_ref(),
    };
    let mut raw_children = match &target {
        ListTarget::WholeFile(_, WholeFileResolution::SpanItems { item_ids, .. }) => {
            collect_non_module_file_items(&rtxn, item_ids, query.recursive, query.item_kinds)?
        }
        _ => Vec::new(),
    };
    for &scan_root in &scan_roots {
        collect_children_with_txn(&rtxn, scan_root, &query, &mut visited, &mut raw_children)?;
    }
    let mut deduped: HashMap<NodeId, Node> = HashMap::new();
    let mut order: Vec<NodeId> = Vec::new();
    for node in raw_children {
        let rep = roles.representative(node.id);
        match deduped.entry(rep) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                order.push(rep);
                slot.insert(node);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if node.id == rep {
                    slot.insert(node);
                }
            }
        }
    }
    let mut children: Vec<Node> = order
        .into_iter()
        .filter_map(|rep| deduped.remove(&rep))
        .collect();
    let mut excluded_by_role = ExcludedByRole::default();
    children.retain(|node| {
        let role = roles.role_of_node(node.id);
        if role_filter.admits(role) {
            return true;
        }
        excluded_by_role.record(role);
        false
    });
    let unknown_role_items = children
        .iter()
        .filter(|node| roles.role_of_node(node.id) == CodeRole::Unknown)
        .count();
    if pub_only {
        // Resolve effective visibility (including enum variants, trait items,
        // and private child modules) via the shared declaration renderer.
        let mut declarations = rmc_tools_common::declaration::DeclarationRenderer::new(snap);
        children.retain(|node| {
            if !matches!(node.kind, NodeKind::Item | NodeKind::Module) {
                return true;
            }
            let visibility = declarations
                .visibility(node)
                .unwrap_or_else(|| "private".to_owned());
            if visibility == "pub" {
                return true;
            }
            *hidden_by_visibility.entry(visibility).or_default() += 1;
            false
        });
    }
    children.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
    let total = children.len();
    let (list_meta, rows) = page_list(children, page);
    let mut facts = RowFacts::new(snap, page, include_coverage);
    let candidates = rows
        .into_iter()
        .enumerate()
        .map(|(idx, node)| -> Result<DiscoverCandidate, McpError> {
            let mut candidate = candidate_from_node(
                &node,
                MatchSource::Structural,
                ScoreKind::None,
                page.offset + idx + 1,
            );
            candidate.semantic_facts = facts.read(node.id, &node.qualified_name)?;
            Ok(candidate)
        })
        .collect::<Result<Vec<_>, _>>()?;
    // F1: the listed rows are true, but the list is complete only when the declarations of the
    // listed scope are. The direct children of a module are declared in its own scope; a
    // recursive list, or the members of an item (impl members can be in any module of the
    // crate), read the whole compilation.
    let recursive = params.recursive.unwrap_or(false);
    let declarations = list_contents_declarations_diagnostic(snap, &target, recursive);
    let mut diagnostics: Vec<DiscoverDiagnostic> = declarations.into_iter().collect();
    if let Some(requested) = params.max_bytes {
        diagnostics.push(DiscoverDiagnostic::RequestNotice {
            notice: "not_applied",
            field: "request.params.max_bytes".to_owned(),
            requested: Some(serde_json::json!(requested)),
            applied: None,
            message: "list_contents: max_bytes applies only when format=\"outline\"".to_owned(),
        });
    }
    // On-point slice 1 (proposal 7.3, defect `05 I-6`): the fields of a struct, a union, or an
    // enum variant are not graph nodes, so its list holds only its associated items. Say so.
    if let ListTarget::Node { root_node, .. } = &target
        && root_node.kind == NodeKind::Item
        && let Some(kind @ (ItemKind::Struct | ItemKind::Union | ItemKind::EnumVariant)) =
            root_node.item_kind
    {
        diagnostics.push(DiscoverDiagnostic::NotScanned {
            mode: "list_contents",
            what: "fields",
            message: format!(
                "`{}` is a {}: its fields are not graph nodes, so the list holds only its associated items ({total} rows); read the fields with observe show_body",
                root_node.qualified_name,
                kind_param_label(kind)
            ),
        });
    }
    push_role_filter_diagnostic(
        &mut diagnostics,
        "list_contents",
        role_filter,
        excluded_by_role,
        unknown_role_items,
    );
    let mut response = response_with_candidates(
        "list_contents",
        directory,
        None,
        list_meta_with_total(list_meta, total),
        candidates,
        diagnostics,
    );
    // An identity resolution lists the input node itself: it only echoes the request, so it is
    // not sent (on-point slice 1, proposal 7.1.5). A crate or bare file resolves to its module.
    let mut mode_metadata = list_target_mode_metadata(target);
    // `pub_only` removes the items that are not `pub`: count them, so that an empty list says
    // what it hid.
    if pub_only {
        mode_metadata["visibility_filter"] = visibility_filter_summary(&hidden_by_visibility);
    }
    let has_metadata = mode_metadata
        .as_object()
        .is_some_and(|object| !object.is_empty());
    response.summary = has_metadata.then(|| DiscoverSummary {
        mode_metadata: Some(mode_metadata),
        ..Default::default()
    });
    facts.attach(&mut response);
    Ok(response)
}

pub(crate) fn list_contents_declarations_diagnostic(
    snap: &OpenedSnapshot,
    target: &ListTarget,
    recursive: bool,
) -> Option<DiscoverDiagnostic> {
    use rmc_graph_query::declaration_completeness::DeclarationScope;
    use rmc_tools_discover_model::discover::declarations::DeclarationCheck;
    let (scopes, label) = match target {
        ListTarget::WholeFile(rel_file, whole) => whole.declaration_scopes(rel_file, recursive),
        ListTarget::Node {
            root_id, root_node, ..
        } if root_node.kind == NodeKind::Module && !recursive => (
            vec![DeclarationScope::Module(*root_id)],
            format!("module {}", root_node.qualified_name),
        ),
        ListTarget::Node {
            root_id, root_node, ..
        } => {
            let krate = root_node
                .crate_id
                .or((root_node.kind == NodeKind::Crate).then_some(*root_id));
            let name = root_node
                .qualified_name
                .split("::")
                .next()
                .unwrap_or_default()
                .to_string();
            (
                krate
                    .into_iter()
                    .map(DeclarationScope::Compilation)
                    .collect(),
                format!("crate {name}"),
            )
        }
    };
    let check = if scopes.is_empty() {
        DeclarationCheck::failed(1, "the listed node has no compilation".to_string())
    } else {
        DeclarationCheck::read(snap, &scopes)
    };
    check.diagnostic(
        "list_contents",
        label,
        false,
        Vec::new(),
        "the rows are true, but the list can miss declarations that the build dropped",
    )
}

pub(crate) fn list_target_mode_metadata(target: ListTarget) -> serde_json::Value {
    match target {
        ListTarget::WholeFile(rel_file, whole) => whole.mode_metadata(&rel_file),
        ListTarget::Node {
            input_id,
            input_node,
            root_id,
            root_node,
            resolution,
        } if root_id != input_id => serde_json::json!({
            "kind": "list_contents_resolution",
            "input_kind": input_node.kind,
            "input_target": target_from_node(&input_node),
            "resolved_kind": root_node.kind,
            "resolved_target": target_from_node(&root_node),
            "resolution": resolution
        }),
        ListTarget::Node { .. } => serde_json::json!({}),
    }
}

pub(crate) enum ListTarget {
    WholeFile(String, WholeFileResolution),
    Node {
        input_id: NodeId,
        input_node: Node,
        root_id: NodeId,
        root_node: Node,
        resolution: &'static str,
    },
}

fn resolve_node_list_target(
    snap: &OpenedSnapshot,
    roles: &RoleMap,
    input: &NavigationTargetParams,
    target_field: &str,
) -> Result<(ListTarget, Vec<NodeId>), McpError> {
    let (input_id, input_node) = resolve_navigation_target_in(snap, input, target_field)?;
    let (root_id, root_node, resolution) = if input_node.kind == NodeKind::Crate {
        let root_id = snap
            .find_root_module_of(input_id)
            .map_err(internal_error("find_root_module_of"))?
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("crate `{}` has no root module", input_node.qualified_name),
                    Some(serde_json::json!({
                        "kind": "invalid_value",
                        "field": target_field,
                    })),
                )
            })?;
        let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
        let root = snap
            .node(&rtxn, root_id)
            .map_err(internal_error("node"))?
            .ok_or_else(|| {
                McpError::internal_error(
                    "root module id is dangling",
                    Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
                )
            })?;
        (root_id, root, "crate_root_module")
    } else {
        (input_id, input_node.clone(), "identity")
    };
    let mut scan_roots = vec![root_id];
    if input_node.kind == NodeKind::Crate {
        for cid in same_target_compilations(snap, roles, input_id)? {
            if cid != input_id
                && let Some(other_root) = snap
                    .find_root_module_of(cid)
                    .map_err(internal_error("find_root_module_of"))?
                && !scan_roots.contains(&other_root)
            {
                scan_roots.push(other_root);
            }
        }
    } else if root_node.kind == NodeKind::Module
        && let Some(cid) = root_node.crate_id
    {
        let compilations = same_target_compilations(snap, roles, cid)?;
        for (other_id, other_node) in snap
            .lookup_all_by_qualified_name(&root_node.qualified_name)
            .map_err(internal_error("lookup_all_by_qualified_name"))?
        {
            if other_node.kind == NodeKind::Module
                && other_node
                    .crate_id
                    .is_some_and(|c| compilations.contains(&c))
                && !scan_roots.contains(&other_id)
            {
                scan_roots.push(other_id);
            }
        }
    }
    Ok((
        ListTarget::Node {
            input_id,
            input_node,
            root_id,
            root_node,
            resolution,
        },
        scan_roots,
    ))
}

/// The native facts of each returned row, by the rule that discover and observe share
/// ([`crate::native_fact_reads::RowFactReader`]): one `summary.coverage` block for the page, and
/// a row's own `semantic_facts` only with `include_coverage`.
struct RowFacts<'a>(crate::native_fact_reads::RowFactReader<'a>);

impl<'a> RowFacts<'a> {
    fn new(snap: &'a OpenedSnapshot, page: ListPage, include_coverage: bool) -> Self {
        Self(crate::native_fact_reads::RowFactReader::new(
            snap,
            crate::response_shape::RenderPolicy::default(),
            include_coverage,
            page.summary,
        ))
    }

    fn read(
        &mut self,
        id: NodeId,
        qualified_name: &str,
    ) -> Result<Option<serde_json::Value>, McpError> {
        self.0
            .read(id, qualified_name)
            .map_err(internal_error("native facts"))
    }

    fn function_signature(
        &mut self,
        id: NodeId,
    ) -> Result<Option<rmc_graph_model::FunctionSignature>, McpError> {
        self.0
            .function_signature(id)
            .map_err(internal_error("function_signature"))
    }

    /// Give the response its coverage summary, and the request's `include_coverage` (the detail
    /// that `finalize_response` keeps).
    fn attach(self, response: &mut DiscoverResponse) {
        response.include_coverage |= self.0.include_coverage();
        if let Some(coverage) = self.0.summary() {
            response
                .summary
                .get_or_insert_with(Default::default)
                .coverage = Some(coverage);
        }
    }
}

/// The rows that a `list_contents` request returns: the item kinds (`None` for every kind), and
/// whether module rows come back.
struct ListKinds {
    items: Option<HashSet<ItemKind>>,
    modules: bool,
}

/// Read `item_kinds` and `include_modules`. The labels use the shared item-kind vocabulary
/// (`function` | `fn` | `method` | …), so a label that the sibling tools accept selects the same
/// kinds here, and an unknown label is refused instead of silently matching nothing. `module`
/// (or `mod`) selects module rows. With a kind list, module rows come back only when the list
/// names `module`; an explicit `include_modules` decides for modules.
fn list_kinds(
    labels: Option<&[String]>,
    include_modules: Option<bool>,
) -> Result<ListKinds, McpError> {
    let Some(labels) = labels else {
        return Ok(ListKinds {
            items: None,
            modules: include_modules.unwrap_or(true),
        });
    };
    let mut items = HashSet::new();
    let mut module_named = false;
    for label in labels {
        if matches!(label.to_ascii_lowercase().as_str(), "module" | "mod") {
            module_named = true;
        } else if let Some(kind) = crate::response::parse_item_kind_field(
            Some(label.as_str()),
            "request.params.item_kinds",
            &["module"],
        )? {
            items.insert(kind);
        }
    }
    Ok(ListKinds {
        items: Some(items),
        modules: include_modules.unwrap_or(module_named),
    })
}

/// The `visibility_filter` block of a `pub_only` list: how many items of the requested kinds
/// the filter removed, in all and by visibility label.
pub(crate) fn visibility_filter_summary(hidden: &BTreeMap<String, usize>) -> serde_json::Value {
    let mut summary = serde_json::json!({
        "pub_only": true,
        "removed": hidden.values().sum::<usize>(),
    });
    if !hidden.is_empty() {
        summary["removed_by_visibility"] = serde_json::json!(hidden);
    }
    summary
}

/// Filter configuration for a `list_contents` traversal.
pub(crate) struct CollectChildrenQuery<'a> {
    pub(crate) recursive: bool,
    pub(crate) max_depth: Option<usize>,
    pub(crate) include_modules: bool,
    pub(crate) item_kinds: Option<&'a HashSet<ItemKind>>,
}

/// Collects child module and item nodes for a `list_contents` walk.
pub(crate) fn collect_children_with_txn(
    rtxn: &GraphReadTxn<'_>,
    root: NodeId,
    query: &CollectChildrenQuery<'_>,
    visited: &mut HashSet<NodeId>,
    out: &mut Vec<Node>,
) -> Result<(), McpError> {
    let mut stack = vec![(root, 0usize)];
    while let Some((parent, depth)) = stack.pop() {
        if !visited.insert(parent) {
            continue;
        }
        let child_ids = rtxn.children(parent).map_err(internal_error("children"))?;
        let mut next = Vec::new();
        let can_descend = query.recursive && query.max_depth.is_none_or(|limit| depth + 1 < limit);
        for child_id in child_ids {
            let child_id = child_id.map_err(internal_error("child"))?;
            let Some(node) = rtxn.node(child_id).map_err(internal_error("node"))? else {
                continue;
            };
            let include = match node.kind {
                NodeKind::Module => query.include_modules,
                NodeKind::Item => match query.item_kinds {
                    Some(kinds) => node.item_kind.is_some_and(|kind| kinds.contains(&kind)),
                    None => true,
                },
                _ => false,
            };
            if include {
                out.push(node.clone());
            }
            if can_descend
                && matches!(
                    node.kind,
                    NodeKind::Module | NodeKind::Crate | NodeKind::Item
                )
            {
                next.push((child_id, depth + 1));
            }
        }
        stack.extend(next.into_iter().rev());
    }
    Ok(())
}

pub fn snapshot_nodes(snap: &OpenedSnapshot) -> Result<Vec<(NodeId, Node)>, McpError> {
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut out = Vec::new();
    for entry in rtxn.nodes().map_err(|e| {
        McpError::internal_error(
            format!("scan nodes_by_id: {e:#}"),
            Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
        )
    })? {
        let (id, node) = entry.map_err(|e| {
            McpError::internal_error(
                format!("node entry: {e:#}"),
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            )
        })?;
        out.push((id, node));
    }
    Ok(out)
}

/// [`resolve_navigation_target_in`] of a `request.params.target`.
pub fn resolve_navigation_target(
    snap: &OpenedSnapshot,
    target: &NavigationTargetParams,
) -> Result<(NodeId, Node), McpError> {
    resolve_navigation_target_in(snap, target, "request.params.target")
}

/// The node of the target object at the request field `field` (`request.params.target`, or
/// `request.params.anchor` of `similar_to`). On-point slice 6a (defects `08 I-5`, `08 I-10`):
/// every refusal names the field it is about, with the one wording of its mistake; a name that
/// resolves to nothing lists the names it can mean. A file target takes `line_start` and
/// `line_end`, alone or with its byte span (a location of any response sent back as it is).
pub fn resolve_navigation_target_in(
    snap: &OpenedSnapshot,
    target: &NavigationTargetParams,
    field: &str,
) -> Result<(NodeId, Node), McpError> {
    use rmc_tools_common::wire_errors::{conflicting_fields, missing_field, request_error};
    const ONE_TARGET: &str = "a target is one of qualified_name, node_id, or file";
    let member = |name: &str| format!("{field}.{name}");
    if let Some(node_id) = target.node_id.as_deref() {
        for (present, other) in [
            (target.qualified_name.is_some(), "qualified_name"),
            (target.file.is_some(), "file"),
        ] {
            if present {
                return Err(conflicting_fields(
                    &member("node_id"),
                    &[&member(other)],
                    ONE_TARGET,
                ));
            }
        }
        return rmc_graph_query::resolve::resolve_node_id_target(snap, node_id)
            .map_err(internal_error("resolve_node_id_target"))?
            .map_err(|error| {
                request_error("unresolved_name", member("node_id"))
                    .value(node_id.to_owned())
                    .detail(error.to_string())
                    .into_error()
            });
    }
    if let Some(name) = target.qualified_name.as_deref() {
        if target.file.is_some() {
            return Err(conflicting_fields(
                &member("qualified_name"),
                &[&member("file")],
                ONE_TARGET,
            ));
        }
        return rmc_graph_query::resolve::resolve_qualified_name_with_node(snap, name)
            .map_err(internal_error("resolve_qualified_name"))?
            .ok_or_else(|| {
                crate::response::unresolved_name_error(snap, &member("qualified_name"), name)
            });
    }
    let file = target.file.as_deref().ok_or_else(|| {
        missing_field(
            &member("qualified_name"),
            "a target needs qualified_name, node_id, or file with byte_start and byte_end (or line_start and line_end)",
        )
    })?;
    let (start, end) = match (target.byte_start, target.byte_end, target.line_start) {
        (Some(start), Some(end), _) => (start, end),
        (None, None, Some(line_start)) => {
            let line_end = target.line_end.unwrap_or(line_start);
            let ranges = snap.line_text_ranges(file).map_err(|error| {
                request_error("invalid_value", member("file"))
                    .value(file.to_owned())
                    .detail(format!(
                        "its lines cannot be read against the snapshot ({error})"
                    ))
                    .into_error()
            })?;
            if line_start == 0 || line_end < line_start || line_end as usize > ranges.len() {
                return Err(request_error("value_out_of_range", member("line_start"))
                    .value(line_start)
                    .detail(format!(
                        "line_start {line_start} and line_end {line_end} are not lines of {file}, which has lines 1 to {}",
                        ranges.len()
                    ))
                    .into_error());
            }
            let start = ranges[(line_start - 1) as usize].0;
            let end = ranges[(line_end - 1) as usize].1.max(start);
            (start, end)
        }
        (None, _, _) => {
            return Err(missing_field(
                &member("byte_start"),
                "a file target needs byte_start and byte_end, or line_start and line_end",
            ));
        }
        (Some(_), None, _) => {
            return Err(missing_field(
                &member("byte_end"),
                "byte_start and byte_end go together",
            ));
        }
    };
    if let (Some(line_start), Some(_)) = (target.line_start, target.byte_start) {
        let line_end = target.line_end.unwrap_or(line_start);
        let lines = snap
            .line_to_byte(file)
            .ok()
            .and_then(|starts| rmc_tools_common::source_lines::line_range(&starts, start, end));
        if lines != Some((line_start, line_end)) {
            return Err(request_error("conflicting_fields", member("line_start"))
                .value(line_start)
                .detail(format!(
                    "line_start {line_start} and line_end {line_end} are not the lines of byte_start {start} and byte_end {end}"
                ))
                .into_error());
        }
    }
    let node_id = rmc_graph_query::resolve::enclosing_node_for_byte_range(snap, file, start, end)
        .ok_or_else(|| {
            // A range inside a declaration that the build dropped says so (2026-12-14, v7 run
            // p6b-v7-07-T #97/#98: a trait impl block dropped as `unresolved_path`).
            let dropped = rmc_tools_common::unresolved_gap_hint::dropped_declaration_at(
                snap, file, start, end,
            );
            let detail = match &dropped {
                Some(dropped) => format!(
                    "no graph item or module encloses {file}:{start}-{end}: {}",
                    dropped.guidance()
                ),
                None => format!("no graph item or module encloses {file}:{start}-{end}"),
            };
            let mut error = request_error("unresolved_name", member("file"))
                .value(format!("{file}:{start}-{end}"))
                .detail(detail)
                .into_error();
            if let (Some(dropped), Some(serde_json::Value::Object(data))) =
                (dropped, error.data.as_mut())
                && let Ok(value) = serde_json::to_value(dropped)
            {
                data.insert("dropped_declaration".to_owned(), value);
            }
            error
        })?;
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let node = snap
        .node(&rtxn, node_id)
        .map_err(internal_error("node"))?
        .ok_or_else(|| {
            McpError::internal_error(
                "resolved node id is dangling",
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            )
        })?;
    Ok((node_id, node))
}

fn qualified_name_in_module(qualified_name: &str, module: &str) -> bool {
    qualified_name == module
        || qualified_name
            .strip_prefix(module)
            .is_some_and(|rest| rest.starts_with("::"))
}

fn resolve_scope_module_ids(
    snap: &OpenedSnapshot,
    module_qname: &str,
) -> Result<HashSet<NodeId>, McpError> {
    let mut ids = HashSet::new();
    for (id, node) in snap
        .lookup_all_by_qualified_name(module_qname)
        .map_err(internal_error("lookup_all_by_qualified_name"))?
    {
        if node.kind == NodeKind::Module {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn node_in_module(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    node_id: NodeId,
    module_ids: &HashSet<NodeId>,
    module_qname: &str,
) -> Result<bool, McpError> {
    let mut current = Some(node_id);
    for _ in 0..64 {
        let Some(id) = current else {
            return Ok(false);
        };
        if module_ids.contains(&id) {
            return Ok(true);
        }
        let Some(node) = snap.node(rtxn, id).map_err(internal_error("node"))? else {
            return Ok(false);
        };
        if qualified_name_in_module(&node.qualified_name, module_qname) {
            return Ok(true);
        }
        current = node.parent_id;
    }
    Ok(false)
}

fn validate_scope(snap: &OpenedSnapshot, scope: Option<&DiscoverScope>) -> Result<(), McpError> {
    let Some(scope) = scope else {
        return Ok(());
    };
    if let Some(crate_name) = scope.crate_name.as_deref() {
        let _ = resolve_crate_id(snap, crate_name)?;
    }
    if let Some(module) = scope.module.as_deref() {
        let (_id, node) = rmc_graph_query::resolve::resolve_qualified_name_with_node(snap, module)
            .map_err(internal_error("resolve_qualified_name"))?
            .ok_or_else(|| {
                crate::response::unresolved_name_error(snap, "request.params.scope.module", module)
            })?;
        if node.kind != NodeKind::Module {
            return Err(rmc_tools_common::wire_errors::request_error(
                "wrong_node_kind",
                "request.params.scope.module",
            )
            .value(module.to_owned())
            .detail(format!(
                "scope.module `{module}` is a {}, not a module",
                rmc_tools_common::wire_shape::snake_name(&format!("{:?}", node.kind))
            ))
            .into_error());
        }
    }
    Ok(())
}

pub fn validate_scope_if_snapshot(
    snap: Option<&OpenedSnapshot>,
    scope: Option<&DiscoverScope>,
) -> Result<(), McpError> {
    if let Some(snap) = snap {
        validate_scope(snap, scope)?;
    }
    Ok(())
}

pub fn resolve_crate_id(snap: &OpenedSnapshot, crate_name: &str) -> Result<NodeId, McpError> {
    resolve_crate_id_in(snap, "request.params.scope.crate_name", crate_name)
}

pub fn resolve_crate_id_in(
    snap: &OpenedSnapshot,
    field: &str,
    crate_name: &str,
) -> Result<NodeId, McpError> {
    // On-point slice 1 (proposal 7.7.7): an unknown crate gets the names it can mean, and a name
    // written with `-` gets its `_` form.
    let (id, node) = rmc_graph_query::resolve::resolve_qualified_name_with_node(snap, crate_name)
        .map_err(internal_error("resolve_qualified_name"))?
        .ok_or_else(|| crate::response::unknown_crate_error(snap, field, crate_name))?;
    match node.kind {
        NodeKind::Crate => Ok(id),
        NodeKind::Module => node.crate_id.or(node.parent_id).ok_or_else(|| {
            McpError::invalid_params(
                format!("`{crate_name}` resolves to a Module with no crate_id"),
                Some(serde_json::json!({
                    "kind": "wrong_node_kind",
                    "field": field,
                })),
            )
        }),
        other => Err(McpError::invalid_params(
            format!("`{crate_name}` is a {other:?}, expected Crate or root Module"),
            Some(serde_json::json!({
                "kind": "wrong_node_kind",
                "field": field,
            })),
        )),
    }
}

pub fn node_matches_scope(node: &Node, scope: Option<&DiscoverScope>) -> bool {
    let Some(scope) = scope else {
        return true;
    };
    if let Some(crate_name) = scope.crate_name.as_deref()
        && !qualified_name_in_module(&node.qualified_name, crate_name)
    {
        return false;
    }
    if let Some(module) = scope.module.as_deref()
        && !qualified_name_in_module(&node.qualified_name, module)
    {
        return false;
    }
    true
}

/// What a lookup `kind` selects: a node kind (`crate`, `module`, `item`) or one item kind.
enum LookupKind {
    Node(NodeKind),
    Item(ItemKind),
}

/// Read a lookup `kind`. An unknown value is refused with the field `request.params.kind` and
/// every accepted lower-case value (on-point slice 1, proposal 7.7.3, defect `08 I-1`).
fn parse_lookup_kind(kind: &str) -> Result<LookupKind, McpError> {
    match kind.to_ascii_lowercase().as_str() {
        "crate" => Ok(LookupKind::Node(NodeKind::Crate)),
        "module" | "mod" => Ok(LookupKind::Node(NodeKind::Module)),
        "item" => Ok(LookupKind::Node(NodeKind::Item)),
        _ => {
            let parsed = crate::response::parse_item_kind_field(
                Some(kind),
                "request.params.kind",
                &["crate", "module", "item"],
            )?;
            Ok(parsed.map_or(LookupKind::Node(NodeKind::Item), LookupKind::Item))
        }
    }
}

fn node_matches_kind(node: &Node, kind: Option<&str>) -> Result<bool, McpError> {
    let Some(kind) = kind else {
        return Ok(true);
    };
    Ok(match parse_lookup_kind(kind)? {
        LookupKind::Node(want) => node.kind == want,
        LookupKind::Item(want) => node.kind == NodeKind::Item && node.item_kind == Some(want),
    })
}

fn map_self_kind(input: Option<BySignatureSelfKind>) -> Option<SelfKindFilter> {
    input.map(|kind| match kind {
        BySignatureSelfKind::None => SelfKindFilter::None,
        BySignatureSelfKind::Owned => SelfKindFilter::Owned,
        BySignatureSelfKind::Ref => SelfKindFilter::Ref,
        BySignatureSelfKind::RefMut => SelfKindFilter::RefMut,
    })
}

/// The item kinds of `labels`, the value of the request field `field` (named in the refusal of an
/// unknown label).
pub fn parse_item_kind_set(
    labels: Option<&[String]>,
    field: &str,
) -> Result<Option<HashSet<ItemKind>>, McpError> {
    let Some(labels) = labels else {
        return Ok(None);
    };
    let mut set = HashSet::new();
    for label in labels {
        let Some(kind) = crate::response::parse_item_kind_field(Some(label.as_str()), field, &[])?
        else {
            continue;
        };
        set.insert(kind);
    }
    Ok(Some(set))
}

pub fn line_range_to_byte_span(
    workspace: &rmc_workspace_fs::WorkspaceFs,
    file: &Path,
    line_start: u32,
    line_end: u32,
) -> Result<(String, u32, u32), McpError> {
    let relative = if file.is_absolute() {
        workspace.relative_from_admitted_path(file)
    } else {
        rmc_workspace_fs::WorkspaceRel::from_path(file)
    }
    .map_err(|error| {
        McpError::invalid_params(
            format!("invalid confined source path: {error}"),
            Some(serde_json::json!({
                "kind": "invalid_value",
                "field": "request.params.target.file",
            })),
        )
    })?;
    let read = workspace
        .read_bounded(&relative, rmc_workspace_fs::MAX_READ_BYTES)
        .map_err(|error| {
            McpError::invalid_params(
                format!(
                    "failed to read `{}`: {error}",
                    relative.to_path_buf().display()
                ),
                Some(serde_json::json!({
                    "kind": "invalid_value",
                    "field": "request.params.target.file",
                })),
            )
        })?;
    let content = std::str::from_utf8(read.bytes()).map_err(|error| {
        McpError::invalid_params(
            format!("source is not UTF-8: {error}"),
            Some(serde_json::json!({
                "kind": "invalid_value",
                "field": "request.params.target.file",
            })),
        )
    })?;
    let starts = line_start_offsets(&content);
    let start_index = line_start.saturating_sub(1) as usize;
    let end_index = line_end as usize;
    let Some(&byte_start) = starts.get(start_index) else {
        return Err(McpError::invalid_params(
            format!(
                "line_start {line_start} is outside `{}`",
                relative.to_path_buf().display()
            ),
            Some(serde_json::json!({
                "kind": "invalid_value",
                "field": "request.params.target.line_start",
            })),
        ));
    };
    let byte_end = starts
        .get(end_index)
        .copied()
        .unwrap_or(content.len() as u32);
    Ok((
        relative.to_path_buf().to_string_lossy().to_string(),
        byte_start,
        byte_end,
    ))
}

fn line_start_offsets(content: &str) -> Vec<u32> {
    let mut starts = vec![0u32];
    for (idx, byte) in content.bytes().enumerate() {
        if byte == b'\n' {
            starts.push((idx + 1) as u32);
        }
    }
    starts
}

/// Target kind of every crate node in the snapshot, keyed by crate node id —
/// the join key `CrateMetric` carries (`crate_name` is ambiguous per package).
pub fn crate_target_kinds_by_id(
    snap: &OpenedSnapshot,
) -> Result<HashMap<NodeId, CrateTargetKind>, McpError> {
    Ok(snapshot_nodes(snap)?
        .into_iter()
        .filter(|(_, node)| node.kind == NodeKind::Crate)
        .map(|(id, node)| {
            (
                id,
                CrateTargetKind::from_graph_kind(node.crate_target_kind.as_deref()),
            )
        })
        .collect())
}

#[cfg(test)]
#[path = "../tests/discover_navigation_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/discover_declarations_tests.rs"]
mod declarations_tests;

#[cfg(test)]
#[path = "../tests/discover_role_filter_tests.rs"]
mod role_filter_tests;
