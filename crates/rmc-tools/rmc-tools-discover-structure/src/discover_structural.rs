//! Graph-backed structural discovery and syntax-scan dispatch.

use super::candidates::{candidate_from_finding, candidate_from_node};
use super::declarations::{
    admitted_compilations, compilations, compilations_label, push_scope_declarations,
};
use super::navigation::{parse_item_kind_set, resolve_crate_id};
use super::response::{
    empty_response, list_meta_with_total, requires_hypergraph_response, response_with_candidates,
};
use super::syntax_audits::{
    audit_error, parse_node_id_hex, short_node_id, structural_function_body_pattern,
    structural_unbounded_channel, structural_unsafe,
};
use super::{DiscoverDiagnostic, DiscoverResponse, MatchSource, ScoreKind};
use crate::params::{StructuralParams, StructuralRole};
use crate::response::{ListPage, ReadWorkReport, ReadWorkStatus, internal_error, page_list};
use crate::workspace::{count_rust_source_files_under, count_workspace_rust_source_files};
use rmc_graph_audits::{
    DeriveAuditOptions, MissingDocsAuditOptions, MutStaticAuditOptions, ProvedAuditOutput,
    RecursionCheckOptions, run_derive_audit_proved, run_missing_docs_audit_proved,
    run_mut_static_audit_proved, run_recursion_check,
};
use rmc_graph_model::{ItemKind, NodeId, NodeKind};
use rmc_graph_query::prelude::SnapshotSurfaceExt;
use rmc_graph_roles::{CodeRole, ExcludedByRole, RoleFilter, RoleMap};
use rmc_graph_store::OpenedSnapshot;
use rmcp::ErrorData as McpError;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

fn is_syntax_role(role: StructuralRole) -> bool {
    matches!(
        role,
        StructuralRole::Unsafe
            | StructuralRole::UnboundedChannel
            | StructuralRole::FunctionBodyPattern
    )
}

pub async fn structural(
    directory: &str,
    dir_path: &Path,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let Some(snapshot) = readiness.snapshot else {
        return Ok(requires_hypergraph_response("structural", directory, page));
    };
    let expensive = is_syntax_role(params.role);
    // On-point slice 5 (defect `06 I-8`): a scan scoped to a crate counts the source files of
    // that crate that the role filter reads, not the workspace's.
    let scope_crate = params
        .scope
        .as_ref()
        .and_then(|scope| scope.crate_name.clone());
    let estimated_scan_items = match (expensive, scope_crate.as_deref()) {
        (false, _) => None,
        (true, Some(crate_name)) => Some(scope_source_file_count(snapshot, &params, crate_name)?),
        // On-point walk fix: the workspace estimate counts the source roots, never the
        // documentation or scratch trees beside the packages.
        (true, None) => Some(
            match rmc_tools_common::source_roots::rust_source_search_starts(dir_path) {
                Some(starts) => count_rust_source_files_under(dir_path, &starts)?,
                None => count_workspace_rust_source_files(dir_path)?,
            },
        ),
    };
    if params.estimate_only.unwrap_or(false) && expensive {
        let mut response = empty_response("structural", directory.to_string(), page);
        response.scope = params.scope;
        response.work = Some(ReadWorkReport {
            status: ReadWorkStatus::Skipped,
            estimate_only: true,
            scan_unit: "rust_source_files",
            estimated_scan_items,
            estimated_candidate_pairs: None,
            max_scan_items: params.max_scan_items,
            max_scored_pairs: None,
            max_emitted_edges: None,
            scanned_items: None,
            scored_pairs: None,
            emitted_edges: None,
            reason: Some("estimate_only"),
        });
        return Ok(response);
    }
    if let (true, Some(estimated), Some(max_scan_items)) =
        (expensive, estimated_scan_items, params.max_scan_items)
    {
        if estimated > max_scan_items {
            let mut response = empty_response("structural", directory.to_string(), page);
            // On-point slice 5 (defect `06 I-9`): the refusal says how to scan.
            let mut actions = vec![format!("raise max_scan_items to at least {estimated}")];
            if scope_crate.is_none() {
                actions.push("set scope.crate_name to scan one crate".to_string());
            }
            if params.include_tests() {
                actions.push("leave include_tests at false".to_string());
            }
            let scope_label = scope_crate
                .as_deref()
                .map_or("the workspace".to_string(), |name| format!("crate {name}"));
            response.diagnostics.push(DiscoverDiagnostic::CostWarning {
                reason: "scan_refused_max_scan_items",
                substrate: None,
                seed_count: None,
                candidate_pair_count: estimated,
                scored_pair_count: None,
                scored_pair_cap: max_scan_items,
                cap: Some(super::CostCap {
                    name: "max_scan_items",
                    value: max_scan_items,
                    request_field: Some("max_scan_items"),
                    kept: 0,
                    matched: estimated,
                }),
                // On-point slice 6b (report section 11, cut 16): `cap` gives the numbers and
                // `actions` the fixes.
                message: format!(
                    "structural scan refused: the Rust source files of {scope_label} exceed max_scan_items"
                ),
                actions,
            });
            response.scope = params.scope;
            response.work = Some(ReadWorkReport {
                status: ReadWorkStatus::Refused,
                estimate_only: false,
                scan_unit: "rust_source_files",
                estimated_scan_items: Some(estimated),
                estimated_candidate_pairs: None,
                max_scan_items: Some(max_scan_items),
                max_scored_pairs: None,
                max_emitted_edges: None,
                scanned_items: None,
                scored_pairs: None,
                emitted_edges: None,
                reason: Some("max_scan_items"),
            });
            return Ok(response);
        }
    }
    let max_scan_items = params.max_scan_items;
    let mut response = role_response(directory, dir_path, snapshot, params, page).await?;
    if expensive {
        response.work = Some(ReadWorkReport {
            status: ReadWorkStatus::Full,
            estimate_only: false,
            scan_unit: "rust_source_files",
            estimated_scan_items,
            estimated_candidate_pairs: None,
            max_scan_items,
            max_scored_pairs: None,
            max_emitted_edges: None,
            scanned_items: estimated_scan_items,
            scored_pairs: None,
            emitted_edges: None,
            reason: None,
        });
    }
    Ok(response)
}

/// The Rust source files that a scan scoped to `crate_name` reads: the workspace files (not the
/// stored macro outputs) of the compilations of that crate that the role filter admits. An
/// unknown crate is refused with the names it can mean.
fn scope_source_file_count(
    snap: &OpenedSnapshot,
    params: &StructuralParams,
    crate_name: &str,
) -> Result<usize, McpError> {
    resolve_crate_id(snap, crate_name)?;
    let admitted = admitted_compilation_ids(snap, structural_role_filter(params))?;
    let in_scope = compilations(snap)
        .map_err(internal_error("compilations"))?
        .into_iter()
        .filter(|(id, node)| node.qualified_name == crate_name && admitted.contains(id))
        .map(|(id, _)| id)
        .collect::<BTreeSet<_>>();
    let txn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut files = 0usize;
    for row in txn.source_files().map_err(internal_error("source_files"))? {
        let (_, fact) = row.map_err(internal_error("source_file"))?;
        if !fact.is_virtual() && fact.contexts.keys().any(|id| in_scope.contains(id)) {
            files += 1;
        }
    }
    Ok(files)
}

/// Run one role on the snapshot, and add the `declarations_incomplete` diagnostic of its scope.
async fn role_response(
    directory: &str,
    dir_path: &Path,
    snapshot: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let role = params.role;
    let crate_name = params
        .scope
        .as_ref()
        .and_then(|scope| scope.crate_name.clone());
    let filter = structural_role_filter(&params);
    let deprecated_skip_tests = params.deprecated_skip_tests();
    let mut response = match params.role {
        StructuralRole::Unsafe => {
            structural_unsafe(directory, dir_path, snapshot, params, page).await
        }
        StructuralRole::UnboundedChannel => {
            structural_unbounded_channel(directory, dir_path, snapshot, params, page).await
        }
        StructuralRole::FunctionBodyPattern => {
            structural_function_body_pattern(directory, dir_path, snapshot, params, page).await
        }
        StructuralRole::DeadPub => structural_dead_pub(directory, snapshot, params, page),
        StructuralRole::MutStatic => structural_mut_static(directory, snapshot, params, page),
        StructuralRole::MissingDocs => structural_missing_docs(directory, snapshot, params, page),
        StructuralRole::MissingRequiredDerive => {
            structural_derive(directory, snapshot, params, page)
        }
        StructuralRole::Recursion => structural_recursion(directory, snapshot, params, page),
        StructuralRole::PubUsePubType => {
            structural_pub_use_pub_type(directory, snapshot, params, page)
        }
    }?;
    // Every role reads its scope as a crate (`scope.crate_name`), or the workspace without one.
    // `dead_pub` also reads the uses of every other crate, so it needs the whole workspace.
    let declarations_crate = match role {
        StructuralRole::DeadPub => None,
        _ => crate_name.as_deref(),
    };
    push_scope_declarations(
        &mut response,
        snapshot,
        declarations_crate,
        None,
        filter,
        "structural",
        structural_rows_meaning(role),
    );
    if let Some(note) = deprecated_skip_tests {
        note_deprecated_parameter(&mut response, filter, note);
    }
    Ok(response)
}

/// Name a deprecated request parameter in the `role_filter` diagnostic of the response. A
/// response with no `role_filter` diagnostic gets one, with no removed code.
fn note_deprecated_parameter(response: &mut DiscoverResponse, filter: RoleFilter, note: String) {
    for diagnostic in &mut response.diagnostics {
        if let DiscoverDiagnostic::RoleFilter {
            deprecated_parameter,
            message,
            ..
        } = diagnostic
        {
            message.push(' ');
            message.push_str(&note);
            message.push('.');
            *deprecated_parameter = Some(note);
            return;
        }
    }
    response.diagnostics.push(DiscoverDiagnostic::RoleFilter {
        mode: "structural",
        include_tests: filter.include_tests,
        include_examples: filter.include_examples,
        unit: None,
        excluded_by_role: ExcludedByRole::default(),
        excluded_crates_by_role: ExcludedByRole::default(),
        excluded_crate_targets: Vec::new(),
        unknown_role_items: 0,
        removed_rows_by_role: ExcludedByRole::default(),
        skipped_files_by_role: ExcludedByRole::default(),
        bm25_window: None,
        message: format!("structural: {note}."),
        deprecated_parameter: Some(note),
        hidden_hits: None,
    });
}

/// The role filter of the declaration scope of a structural role: the roles whose code the role
/// reads and can report. Production code by default, as in every discover mode:
/// - `dead_pub` counts the uses of the `consumer_target_kinds` (every target kind when the list
///   is absent or empty), so test and example code count when those kinds are consumers;
/// - every other role reads test code only with `include_tests: true`, and the examples and the
///   benches only with `include_examples: true` (the scan of the source-scan roles reads the same
///   compilations). Output-9 step 5: `unsafe` follows this rule too; a test, example, or bench
///   kind in its `target_kinds` turns on that role (`structural_unsafe` gives the
///   `role_filter_implied` diagnostic and refuses a conflict).
pub(crate) fn structural_role_filter(params: &StructuralParams) -> RoleFilter {
    use crate::params::CrateTargetKind;
    let admits = |kinds: &Option<Vec<CrateTargetKind>>, wanted: &[CrateTargetKind]| match kinds {
        Some(kinds) if !kinds.is_empty() => kinds.iter().any(|kind| wanted.contains(kind)),
        _ => true,
    };
    let names = |kinds: &Option<Vec<CrateTargetKind>>, wanted: &[CrateTargetKind]| {
        kinds
            .as_deref()
            .is_some_and(|kinds| kinds.iter().any(|kind| wanted.contains(kind)))
    };
    let examples = [CrateTargetKind::Example, CrateTargetKind::Bench];
    match params.role {
        StructuralRole::DeadPub => RoleFilter {
            include_tests: admits(&params.consumer_target_kinds, &[CrateTargetKind::Test]),
            include_examples: admits(&params.consumer_target_kinds, &examples),
        },
        StructuralRole::Unsafe => RoleFilter {
            include_tests: params.include_tests()
                || names(&params.target_kinds, &[CrateTargetKind::Test]),
            include_examples: params.include_examples.unwrap_or(false)
                || names(&params.target_kinds, &examples),
        },
        _ => RoleFilter {
            include_tests: params.include_tests(),
            include_examples: params.include_examples.unwrap_or(false),
        },
    }
}

/// The compilations that a source-scan role (`recursion`, `unbounded_channel`,
/// `function_body_pattern`) reads: the compilations that its role filter admits, so the scan and
/// the declaration count read the same code.
pub(crate) fn admitted_compilation_ids(
    snap: &OpenedSnapshot,
    filter: RoleFilter,
) -> Result<BTreeSet<NodeId>, McpError> {
    Ok(admitted_compilations(snap, filter)
        .map_err(internal_error("admitted_compilations"))?
        .into_iter()
        .map(|compilation| compilation.id)
        .collect())
}

/// The `role_filter` diagnostic of a source-scan role: the source files of the scan scope (the
/// compilations named `crate_name`, or every compilation) that no admitted compilation holds, by
/// role. `None` when the filter skipped no file.
pub(crate) fn scan_role_filter_diagnostic(
    snap: &OpenedSnapshot,
    crate_name: Option<&str>,
    filter: RoleFilter,
    admitted: &BTreeSet<NodeId>,
    role: StructuralRole,
) -> Result<Option<DiscoverDiagnostic>, McpError> {
    let roles = RoleMap::for_snapshot(snap).map_err(internal_error("role_map"))?;
    let in_scope = compilations(snap)
        .map_err(internal_error("compilations"))?
        .into_iter()
        .filter(|(_, node)| crate_name.is_none_or(|name| node.qualified_name == name))
        .map(|(id, _)| id)
        .collect::<BTreeSet<_>>();
    let txn = snap.read_txn().map_err(internal_error("read_txn"))?;
    // Output-9 step 5: `skipped_files_by_role` counts workspace source files. The graph also
    // stores the rendered text of each macro expansion as a source file (`__rmc_expansion/`);
    // those are not files of the workspace, so the message names them apart.
    let mut skipped = ExcludedByRole::default();
    let mut skipped_expansions = 0usize;
    for row in txn.source_files().map_err(internal_error("source_files"))? {
        let (_, fact) = row.map_err(internal_error("source_file"))?;
        let contexts = fact
            .contexts
            .keys()
            .filter(|id| in_scope.contains(id))
            .collect::<Vec<_>>();
        if contexts.is_empty() || contexts.iter().any(|id| admitted.contains(id)) {
            continue;
        }
        let file_role = contexts
            .iter()
            .map(|id| {
                roles
                    .compilation(**id)
                    .map_or(CodeRole::Unknown, |compilation| compilation.role)
            })
            .max_by_key(|role| role.precedence())
            .unwrap_or(CodeRole::Unknown);
        if fact.is_virtual() {
            skipped_expansions += 1;
            continue;
        }
        skipped.record(file_role);
    }
    let role_name = super::structural_role_name(role);
    let (unit, excluded_by_role, message) = if skipped.is_empty() && skipped_expansions == 0 {
        let excluded_crates: BTreeSet<NodeId> = in_scope.difference(admitted).copied().collect();
        if filter.include_tests || !is_syntax_role(role) || excluded_crates.is_empty() {
            return Ok(None);
        }
        let mut inline_tests = 0usize;
        for row in txn.nodes().map_err(internal_error("nodes"))? {
            let (id, node) = row.map_err(internal_error("node"))?;
            if node.kind == rmc_graph_model::NodeKind::Item
                && node
                    .crate_id
                    .is_some_and(|cid| excluded_crates.contains(&cid))
                && roles.representative(id) == id
                && roles.role_of_node(id) == CodeRole::Test
            {
                inline_tests += 1;
            }
        }
        if inline_tests == 0 {
            return Ok(None);
        }
        let mut excluded = ExcludedByRole::default();
        excluded.test = inline_tests;
        (
            Some("test_items"),
            excluded,
            format!(
                "structural {role_name}: the role filter skipped {inline_tests} inline test items (pass include_tests=true to read them)"
            ),
        )
    } else {
        let expansions = if skipped_expansions == 0 {
            String::new()
        } else {
            format!(
                " (and {skipped_expansions} stored macro expansion outputs of the same compilations)"
            )
        };
        (
            None,
            ExcludedByRole::default(),
            format!(
                "structural {role_name}: the role filter skipped {} test, {} test-support, and {} example/bench source files{expansions} (pass include_tests=true or include_examples=true to read them)",
                skipped.test, skipped.test_support, skipped.example_bench
            ),
        )
    };
    Ok(Some(DiscoverDiagnostic::RoleFilter {
        mode: "structural",
        include_tests: filter.include_tests,
        include_examples: filter.include_examples,
        unit,
        excluded_by_role,
        excluded_crates_by_role: ExcludedByRole::default(),
        excluded_crate_targets: Vec::new(),
        unknown_role_items: 0,
        removed_rows_by_role: ExcludedByRole::default(),
        skipped_files_by_role: skipped,
        bm25_window: None,
        deprecated_parameter: None,
        message,
        hidden_hits: None,
    }))
}

/// What the rows of a role mean when the declarations of its scope are not complete.
fn structural_rows_meaning(role: StructuralRole) -> &'static str {
    match role {
        StructuralRole::DeadPub => {
            "a row can be wrong: a use in a declaration that the build dropped is not counted"
        }
        StructuralRole::Recursion => {
            "the rows are true, but a cycle through a function that the build dropped is not found"
        }
        StructuralRole::Unsafe
        | StructuralRole::UnboundedChannel
        | StructuralRole::FunctionBodyPattern
        | StructuralRole::PubUsePubType => {
            "the rows are true, but the scan can miss code that a macro the build could not prove makes"
        }
        StructuralRole::MutStatic
        | StructuralRole::MissingDocs
        | StructuralRole::MissingRequiredDerive => {
            "the rows are true, but the list can miss items that the build dropped"
        }
    }
}

fn dead_pub_missing_crate_error(
    directory: &str,
    scope: &crate::params::DiscoverScope,
    params: &StructuralParams,
) -> McpError {
    let mut summary_params = serde_json::Map::new();
    summary_params.insert("role".to_owned(), serde_json::json!("dead_pub_report"));
    if let Some(module) = scope.module.as_deref() {
        summary_params.insert("scope".to_owned(), serde_json::json!({ "module": module }));
    }
    if params.include_tests() {
        summary_params.insert("include_tests".to_owned(), serde_json::json!(true));
    }
    if params.include_examples == Some(true) {
        summary_params.insert("include_examples".to_owned(), serde_json::json!(true));
    }
    let fix = serde_json::json!({
        "tool": "discover",
        "arguments": {
            "workspace": directory,
            "request": {
                "mode": "structural_summary",
                "params": summary_params,
            }
        }
    });
    let mut error = rmc_tools_common::wire_errors::request_error(
        "missing_field",
        "request.params.scope.crate_name",
    )
    .detail(
        "structural dead_pub requires `scope.crate_name` for a single-crate audit; for workspace-wide checks use discover(mode=\"structural_summary\", role=\"dead_pub_report\")",
    );
    if rmc_tools_common::wire_errors::fix_parses("discover", &fix) {
        error = error.fix(fix);
    }
    error.into_error()
}

fn structural_dead_pub(
    directory: &str,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let scope = params.scope.clone().unwrap_or_default();
    let crate_name = scope
        .crate_name
        .clone()
        .ok_or_else(|| dead_pub_missing_crate_error(directory, &scope, &params))?;
    let crate_id = resolve_crate_id(snap, &crate_name)?;
    let options = match &params.consumer_target_kinds {
        Some(kinds) if !kinds.is_empty() => {
            rmc_graph_query::DeadPubOptions::from_consumer_target_kinds(
                kinds.iter().map(|kind| kind.as_str()),
            )
        }
        _ => rmc_graph_query::DeadPubOptions::default(),
    };
    let findings = snap
        .dead_pub_in_crate_with(crate_id, &options)
        .map_err(internal_error("dead_pub_in_crate"))?;
    let source_scope = params.source_scope.unwrap_or_default();
    let allowed_kinds = crate::audits::normalize_target_kinds(&params.target_kinds);
    // Output-7 step 5: a row in test or test-support code (for example a module that only a
    // dev-dependency feature keeps) is no production dead code. `include_tests: true` keeps it.
    // Output-7 step 17: `target_kinds: ["test"]` asks for the rows of test targets, so it turns on
    // `include_tests` when the request does not set it.
    let explicit_include_tests = params
        .include_tests
        .or_else(|| params.skip_tests.map(|skip| !skip));
    // Output-9 step 5: the rows follow the request's `include_examples` (default false), as in
    // every mode; an example or bench kind in `target_kinds` turns it on.
    let (rows_filter, implied_diagnostic) = super::workspace_summary::implied_role_filter(
        "structural",
        "target_kinds",
        params.target_kinds.as_deref().unwrap_or(&[]),
        explicit_include_tests,
        params.include_examples,
    )?;
    let roles = RoleMap::for_snapshot(snap).map_err(internal_error("role_map"))?;
    let mut removed = ExcludedByRole::default();
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut filtered = Vec::new();
    for finding in findings {
        let Some(node) = snap
            .node(&rtxn, finding.target)
            .map_err(internal_error("node"))?
        else {
            continue;
        };
        let target_kind = match node.crate_id {
            Some(cid) => snap
                .node(&rtxn, cid)
                .map_err(internal_error("crate node"))?
                .and_then(|k| k.crate_target_kind),
            None => None,
        };
        if !crate::audits::target_kind_allowed(target_kind.as_deref(), allowed_kinds.as_ref()) {
            continue;
        }
        if let Some(file) = &node.file {
            if !source_scope.admits_path(file) {
                continue;
            }
        }
        let role = roles.role_of_node(finding.target);
        if !rows_filter.admits(role) {
            removed.record(role);
            continue;
        }
        filtered.push((node, finding.dropped_consumer_uses));
    }
    // On-point slice 5 (defect `06 I-2`): every answer says which code counts as a consumer and
    // whether test code does; with `consumer_target_kinds` it also names the uses that the filter
    // did not count (a row with dropped uses is dead only because of the filter).
    let consumer_filter = consumer_filter_summary(
        &options.consumer_target_kinds,
        filtered.iter().map(|(_, dropped)| dropped),
    );
    let total = filtered.len();
    let (list_meta, nodes) = page_list(filtered, page);
    let mut candidates = Vec::new();
    for (idx, (node, dropped)) in nodes.into_iter().enumerate() {
        let mut candidate = candidate_from_node(
            &node,
            MatchSource::Structural,
            ScoreKind::Boolean,
            page.offset + idx + 1,
        );
        if !page.summary && !dropped.is_empty() {
            candidate.details = Some(serde_json::json!({ "dropped_consumer_uses": dropped }));
        }
        candidates.push(candidate);
    }
    let mut response = response_with_candidates(
        "structural",
        directory,
        Some(scope),
        list_meta_with_total(list_meta, total).with_order_by("qualified_name"),
        candidates,
        Vec::new(),
    );
    response
        .summary
        .get_or_insert_with(Default::default)
        .mode_metadata = Some(serde_json::json!({ "consumer_filter": consumer_filter }));
    response.diagnostics.extend(implied_diagnostic);
    // On-point slice 5: the slice 1 stopgap (`dead_pub_name_only`) is gone. The audit follows
    // type references through the signatures and declarations of the used API (Frontend
    // `dead_pub_in_crate_with`); its rule is in the schema.
    if !removed.is_empty() {
        response.diagnostics.push(DiscoverDiagnostic::RoleFilter {
            mode: "structural",
            include_tests: rows_filter.include_tests,
            include_examples: rows_filter.include_examples,
            // The removed rows are findings of this answer.
            unit: Some("findings"),
            excluded_by_role: removed,
            excluded_crates_by_role: ExcludedByRole::default(),
            excluded_crate_targets: Vec::new(),
            unknown_role_items: 0,
            removed_rows_by_role: ExcludedByRole::default(),
            skipped_files_by_role: ExcludedByRole::default(),
            bm25_window: None,
            deprecated_parameter: None,
            message: format!(
                "structural dead_pub: the role filter removed {} test, {} test-support, and {} example/bench rows (pass include_tests=true or include_examples=true to include them)",
                removed.test, removed.test_support, removed.example_bench
            ),
            hidden_hits: None,
        });
    }
    Ok(response)
}

/// The `consumer_filter` block of a `dead_pub` answer: the consumer target kinds that count
/// (`all` without `consumer_target_kinds`), whether test code counts as a consumer, and, with a
/// filter, the uses that it did not count (summed over the rows, by consumer target kind) and how
/// many rows are dead only because of it.
pub(crate) fn consumer_filter_summary<'a>(
    consumer_target_kinds: &BTreeSet<String>,
    rows: impl Iterator<Item = &'a BTreeMap<String, usize>>,
) -> serde_json::Value {
    let test_code_counts =
        consumer_target_kinds.is_empty() || consumer_target_kinds.contains("test");
    if consumer_target_kinds.is_empty() {
        return serde_json::json!({
            "consumer_target_kinds": "all",
            "test_code_counts": test_code_counts,
        });
    }
    let mut dropped = BTreeMap::<String, usize>::new();
    let mut rows_dead_only_by_filter = 0usize;
    for row in rows {
        if !row.is_empty() {
            rows_dead_only_by_filter += 1;
        }
        for (kind, uses) in row {
            *dropped.entry(kind.clone()).or_default() += uses;
        }
    }
    let mut summary = serde_json::json!({
        "consumer_target_kinds": consumer_target_kinds,
        "test_code_counts": test_code_counts,
        "rows_dead_only_by_filter": rows_dead_only_by_filter,
    });
    if !dropped.is_empty() {
        summary["dropped_consumer_uses"] = serde_json::json!(dropped);
    }
    summary
}

/// The read of an audit role (`mut_static`, `missing_docs`, `missing_required_derive`): its
/// crate scope, its role filter, and the compilations that the filter admits. The audit reads
/// only these compilations, and its uncertainties come only from them.
struct AuditRead {
    role: StructuralRole,
    crate_name: Option<String>,
    filter: RoleFilter,
    admitted: BTreeSet<NodeId>,
    /// The admitted compilations that the crate scope selects, by crate name (all of them
    /// without a crate scope), for the scope label.
    scope_names: Vec<String>,
    role_filter: Option<DiscoverDiagnostic>,
}

impl AuditRead {
    fn new(
        snap: &OpenedSnapshot,
        params: &StructuralParams,
        role: StructuralRole,
    ) -> Result<Self, McpError> {
        let crate_name = params
            .scope
            .as_ref()
            .and_then(|scope| scope.crate_name.clone());
        let filter = structural_role_filter(params);
        let admitted_list =
            admitted_compilations(snap, filter).map_err(internal_error("admitted_compilations"))?;
        let admitted = admitted_list
            .iter()
            .map(|compilation| compilation.id)
            .collect::<BTreeSet<_>>();
        let scope_names = admitted_list
            .iter()
            .filter(|compilation| {
                crate_name
                    .as_deref()
                    .is_none_or(|name| compilation.name == name)
            })
            .map(|compilation| compilation.name.clone())
            .collect();
        let role_filter =
            scan_role_filter_diagnostic(snap, crate_name.as_deref(), filter, &admitted, role)?;
        Ok(Self {
            role,
            crate_name,
            filter,
            admitted,
            scope_names,
            role_filter,
        })
    }

    /// The diagnostics of the role: `audit_incomplete` when the compilations that the audit
    /// read have a graph uncertainty, and `role_filter` when the filter skipped source files.
    fn diagnostics<T>(
        &self,
        snap: &OpenedSnapshot,
        output: &ProvedAuditOutput<T>,
    ) -> Vec<DiscoverDiagnostic> {
        let mut diagnostics = Vec::new();
        diagnostics.extend(self.audit_incomplete(snap, output));
        diagnostics.extend(self.role_filter.clone());
        diagnostics
    }

    fn audit_incomplete<T>(
        &self,
        snap: &OpenedSnapshot,
        output: &ProvedAuditOutput<T>,
    ) -> Option<DiscoverDiagnostic> {
        if output.uncertainties.is_empty() {
            return None;
        }
        let role = super::structural_role_name(self.role);
        let names = self
            .scope_names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let scope = match self.crate_name.as_deref() {
            Some(name) if names.is_empty() => format!("crate {name}"),
            crate_name => compilations_label(&names, crate_name.is_none()),
        };
        let by_class = crate::audits::count_uncertainties_by_class(&output.uncertainties);
        let mut largest = by_class.iter().collect::<Vec<_>>();
        largest.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let classes = largest
            .iter()
            .take(3)
            .map(|(class, count)| format!("{count} {class}"))
            .collect::<Vec<_>>()
            .join(", ");
        let more_classes = if largest.len() > 3 { ", …" } else { "" };
        // An expansion file (`__rmc_expansion/<id>.rs`, the source of a macro output that the
        // graph stores) has no path that a reader can open: it is named by the workspace file of
        // its macro call (on-point slice 4b), and one without a known call comes last.
        let mut sites = rmc_tools_common::source_lines::ExpansionSites::new(snap);
        let mut files = output
            .uncertainties
            .iter()
            .filter_map(|uncertainty| uncertainty.file.as_deref())
            .map(|file| {
                sites
                    .call_site(file)
                    .map_or_else(|| file.to_owned(), |(path, ..)| path)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        files.sort_by_key(|file| rmc_tools_common::source_lines::is_expansion_path(file));
        let sample_files = files.into_iter().take(5).collect::<Vec<_>>();
        let mut actions = Vec::new();
        if self.crate_name.is_none() {
            actions.push("set scope.crate_name to read one crate".to_string());
        }
        if self.filter.include_tests {
            actions.push("leave include_tests at false to leave out test code".to_string());
        }
        if self.filter.include_examples {
            actions.push("leave include_examples at false to leave out examples".to_string());
        }
        let unproved = match output.unproved_findings {
            0 => String::new(),
            count => format!(", and {count} findings in uncertain regions are not rows"),
        };
        let message = format!(
            "structural {role}: {} graph uncertainties remain in {scope} ({classes}{more_classes}); the rows are the findings that no uncertain region covers{unproved}, and a miss is not a proof of absence",
            output.uncertainties.len()
        );
        Some(DiscoverDiagnostic::AuditIncomplete {
            mode: "structural",
            role,
            scope,
            uncertainty_count: output.uncertainties.len(),
            by_class,
            unproved_findings: output.unproved_findings,
            sample_files,
            actions,
            message,
        })
    }
}

fn structural_mut_static(
    directory: &str,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let read = AuditRead::new(snap, &params, StructuralRole::MutStatic)?;
    let output = run_mut_static_audit_proved(
        snap,
        MutStaticAuditOptions {
            crate_name: read.crate_name.clone(),
            skip_test_items: !params.include_tests(),
            compilations: Some(read.admitted.clone()),
        },
    )
    .map_err(audit_error("mut_static_audit"))?;
    let diagnostics = read.diagnostics(snap, &output);
    let total = output.findings.len();
    let (list_meta, findings) = page_list(output.findings, page);
    let candidates = findings
        .into_iter()
        .enumerate()
        .map(|(idx, finding)| {
            let mut candidate = candidate_from_finding(
                finding.qualified_name,
                finding.file,
                finding.span,
                MatchSource::Structural,
                page.offset + idx + 1,
                Some(serde_json::json!({
                    "matched_pattern": finding.matched_pattern,
                    "type_string": finding.type_string
                })),
            );
            candidate.kind = Some(NodeKind::Item);
            candidate.item_kind = Some(ItemKind::Static);
            if let Some(id) = parse_node_id_hex(&finding.item) {
                candidate = candidate.with_declaration_node(id);
            }
            candidate
        })
        .collect();
    Ok(response_with_candidates(
        "structural",
        directory,
        params.scope,
        list_meta_with_total(list_meta, total).with_order_by(rmc_graph_audits::statics::ORDER_BY),
        candidates,
        diagnostics,
    ))
}

fn structural_missing_docs(
    directory: &str,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let kind_filter =
        parse_item_kind_set(params.item_kinds.as_deref(), "request.params.item_kinds")?;
    // On-point slice 5 (defect `06 I-4`): the answer names the kinds that it checked.
    let mut kinds_checked = kind_filter
        .clone()
        .unwrap_or_else(rmc_graph_audits::docs::default_kind_filter)
        .into_iter()
        .map(item_kind_label)
        .collect::<Vec<_>>();
    kinds_checked.sort();
    let read = AuditRead::new(snap, &params, StructuralRole::MissingDocs)?;
    let output = run_missing_docs_audit_proved(
        snap,
        MissingDocsAuditOptions {
            crate_name: read.crate_name.clone(),
            kind_filter,
            skip_test_items: !params.include_tests(),
            compilations: Some(read.admitted.clone()),
        },
    )
    .map_err(audit_error("missing_docs_audit"))?;
    let diagnostics = read.diagnostics(snap, &output);
    let withheld_findings = output.unproved_findings;
    let total = output.findings.len();
    let (list_meta, findings) = page_list(output.findings, page);
    let candidates = findings
        .into_iter()
        .enumerate()
        .map(|(idx, finding)| {
            let mut candidate = candidate_from_finding(
                finding.qualified_name,
                finding.file,
                finding.span,
                MatchSource::Structural,
                page.offset + idx + 1,
                None,
            );
            candidate.item_kind = crate::response::parse_item_kind_filter(Some(&finding.item_kind))
                .ok()
                .flatten();
            candidate.kind = candidate.item_kind.map(|_| NodeKind::Item);
            candidate.visibility = rmc_tools_common::declaration::normalize_written_visibility(
                Some(&finding.visibility),
            );
            if let Some(id) = parse_node_id_hex(&finding.target) {
                candidate = candidate.with_declaration_node(id);
            }
            candidate
        })
        .collect();
    let mut response = response_with_candidates(
        "structural",
        directory,
        params.scope,
        list_meta_with_total(list_meta, total).with_order_by(rmc_graph_audits::docs::ORDER_BY),
        candidates,
        diagnostics,
    );
    // `withheld_findings`: undocumented items that an uncertain region covers, so they are not
    // rows (the `audit_incomplete` diagnostic gives the regions).
    response
        .summary
        .get_or_insert_with(Default::default)
        .mode_metadata = Some(serde_json::json!({
        "kinds_checked": kinds_checked,
        "withheld_findings": withheld_findings,
    }));
    Ok(response)
}

/// The lower-case request label of an item kind (`AssocFunction` → `assoc_function`), as
/// `item_kinds` accepts it.
fn item_kind_label(kind: rmc_graph_model::ItemKind) -> String {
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

fn structural_derive(
    directory: &str,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let kind_filter =
        parse_item_kind_set(params.item_kinds.as_deref(), "request.params.item_kinds")?;
    let required_derives = params
        .required_derives
        .clone()
        .unwrap_or_else(|| vec!["Debug".to_string()])
        .into_iter()
        .collect::<HashSet<_>>();
    let read = AuditRead::new(snap, &params, StructuralRole::MissingRequiredDerive)?;
    let output = run_derive_audit_proved(
        snap,
        DeriveAuditOptions {
            crate_name: read.crate_name.clone(),
            kind_filter,
            required_derives,
            pub_only: params.pub_only.unwrap_or(true),
            skip_test_items: !params.include_tests(),
            compilations: Some(read.admitted.clone()),
        },
    )
    .map_err(audit_error("derive_audit"))?;
    let diagnostics = read.diagnostics(snap, &output);
    let total = output.findings.len();
    let (list_meta, findings) = page_list(output.findings, page);
    let candidates = findings
        .into_iter()
        .enumerate()
        .map(|(idx, finding)| {
            let mut candidate = candidate_from_finding(
                finding.qualified_name,
                finding.file,
                finding.span,
                MatchSource::Structural,
                page.offset + idx + 1,
                Some(serde_json::json!({
                    "current_derives": finding.current_derives,
                    "missing_derives": finding.missing_derives
                })),
            );
            candidate.item_kind = crate::response::parse_item_kind_filter(Some(&finding.item_kind))
                .ok()
                .flatten();
            candidate.kind = candidate.item_kind.map(|_| NodeKind::Item);
            candidate.visibility = rmc_tools_common::declaration::normalize_written_visibility(
                Some(&finding.visibility),
            );
            if let Some(id) = parse_node_id_hex(&finding.target) {
                candidate = candidate.with_declaration_node(id);
            }
            candidate
        })
        .collect();
    Ok(response_with_candidates(
        "structural",
        directory,
        params.scope,
        list_meta_with_total(list_meta, total).with_order_by(rmc_graph_audits::derive::ORDER_BY),
        candidates,
        diagnostics,
    ))
}

fn structural_recursion(
    directory: &str,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let crate_name = params
        .scope
        .as_ref()
        .and_then(|scope| scope.crate_name.clone());
    let filter = structural_role_filter(&params);
    let admitted = admitted_compilation_ids(snap, filter)?;
    let role_filter = scan_role_filter_diagnostic(
        snap,
        crate_name.as_deref(),
        filter,
        &admitted,
        StructuralRole::Recursion,
    )?;
    let output = run_recursion_check(
        snap,
        RecursionCheckOptions {
            crate_name,
            max_cycle_length: params.max_cycle_length,
            compilations: Some(admitted),
        },
    )
    .map_err(internal_error("run_recursion_check"))?;
    let total = output.cycles.len();
    let uncertainty_count = output.uncertainties.len();
    let (list_meta, cycles) = page_list(output.cycles, page);
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut candidates = Vec::new();
    for (idx, cycle) in cycles.into_iter().enumerate() {
        let qn = cycle.fns.first().cloned().unwrap_or_default();
        // The file and span of the cycle's first function (its lowest-id member), so the row
        // gives its lines like every other finding.
        let start_id = parse_node_id_hex(&cycle.starting_node_id);
        let start = start_id.and_then(|id| snap.node(&rtxn, id).ok().flatten());
        let file = start.as_ref().and_then(|node| node.file.clone());
        let span = start.as_ref().and_then(|node| node.span);
        let mut candidate = candidate_from_finding(
            qn,
            file,
            span,
            MatchSource::Structural,
            page.offset + idx + 1,
            Some(serde_json::json!({
                "cycle": cycle.fns,
                "cycle_length": cycle.cycle_length,
                "direct_recursion": cycle.direct_recursion,
                "starting_node_id": short_node_id(Some(cycle.starting_node_id.as_str()))
            })),
        );
        if let Some(node) = start.as_ref() {
            candidate.kind = Some(node.kind);
            candidate.item_kind = node.item_kind;
        }
        if let Some(id) = start_id {
            candidate = candidate.with_declaration_node(id);
        }
        candidates.push(candidate);
    }
    let mut diagnostics = if uncertainty_count == 0 {
        Vec::new()
    } else {
        vec![DiscoverDiagnostic::PartialCoverage {
            mode: "structural".to_string(),
            reason: format!(
                "{uncertainty_count} recursion-check region(s) have explicit call-graph uncertainty; inspect suspect call sites with observe (lens: show_callers, include_coverage: true)"
            ),
        }]
    };
    diagnostics.extend(role_filter);
    Ok(response_with_candidates(
        "structural",
        directory,
        params.scope,
        list_meta_with_total(list_meta, total).with_order_by(rmc_graph_audits::recursion::ORDER_BY),
        candidates,
        diagnostics,
    ))
}

fn structural_pub_use_pub_type(
    directory: &str,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let scope = params.scope.clone().unwrap_or_default();
    let crate_name = scope.crate_name.clone().ok_or_else(|| {
        rmc_tools_common::wire_errors::missing_field(
            "request.params.scope.crate_name",
            "structural pub_use_pub_type requires a workspace crate",
        )
    })?;
    let crate_id = resolve_crate_id(snap, &crate_name)?;
    let findings = snap
        .pub_use_pub_type_audit(crate_id)
        .map_err(internal_error("pub_use_pub_type_audit"))?;
    let total = findings.len();
    let (list_meta, findings) = page_list(findings, page);
    let candidates = findings
        .into_iter()
        .enumerate()
        .map(|(idx, finding)| {
            let mut candidate = candidate_from_finding(
                finding.alias_qualified_name,
                finding.file,
                finding.span,
                MatchSource::Structural,
                page.offset + idx + 1,
                Some(serde_json::json!({
                    "alias_node_id": short_node_id(Some(finding.alias_node_id.to_hex().as_str())),
                    "suspicious_pub_use_target_node_id": short_node_id(Some(finding.suspicious_pub_use_target_node_id.to_hex().as_str())),
                    "suspicious_pub_use_visible_name": finding.suspicious_pub_use_visible_name
                })),
            )
            .with_declaration_node(finding.alias_node_id);
            candidate.kind = Some(NodeKind::Item);
            candidate.item_kind = Some(ItemKind::TypeAlias);
            candidate
        })
        .collect();
    Ok(response_with_candidates(
        "structural",
        directory,
        Some(scope),
        list_meta_with_total(list_meta, total).with_order_by("qualified_name"),
        candidates,
        Vec::new(),
    ))
}

#[cfg(test)]
#[path = "../tests/discover_structural_tests.rs"]
mod tests;
