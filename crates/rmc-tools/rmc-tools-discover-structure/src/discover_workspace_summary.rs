//! Workspace overview and paged structural summary rows.
//!
//! Every aggregate here is role-aware (`workspace_roles`): one row for each crate (a target and
//! its `cfg(test)` copy are one crate), each source site and each item counted one time, and
//! production code by default (`include_tests`, `include_examples`).

use super::candidates::candidate_from_node;
use super::model::{
    CrateMetricRow, crate_centrality, crate_metric_row, format_excluded_crate_target_list,
    round_ratio,
};
use super::response::{
    list_meta_with_total, requires_hypergraph_response, response_with_candidates, serialize_error,
};
use super::workspace_roles::{
    AggregateScope, CachedWorkspaceDeclarations, CachedWorkspaceSummary, RoleContext, RoleCrate,
    RoleDeadPub, RoleEdge, RoleEdges, RoleMetrics, RoleOverlaps,
};
use super::{
    DiscoverCandidate, DiscoverDiagnostic, DiscoverResponse, DiscoverSummary, MatchSource,
    ScoreKind, StructuralAggregate, WorkspaceOverview,
};
use crate::params::{
    CrateMetricSortBy, CrateTargetKind, DiscoverScope, StructuralAggregateRole,
    StructuralSummaryParams, WorkspaceOverviewDetail, WorkspaceOverviewParams,
    WorkspaceOverviewProfile,
};
use crate::response::{
    ListMeta, ListPage, page_list, parse_overlap_scope, v2_internal_error as internal_error,
};
use rmc_graph_model::{Node, NodeId};
use rmc_graph_query::model::{
    CrateEdge, CrateMetric, ForbiddenDependencyRule, ForbiddenDependencyViolation, WorkspaceStats,
};
use rmc_graph_query::prelude::SnapshotSurfaceExt;
use rmc_graph_roles::{CodeRole, ExcludedByRole, RoleFilter};
use rmc_tools_common::wire_shape::{
    RoleNode, StatusFacts, WirePage, serialize_snake_map_keys, snake_name,
};
use rmcp::ErrorData as McpError;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The role filter of an aggregate request: production code by default.
fn role_filter(include_tests: Option<bool>, include_examples: Option<bool>) -> RoleFilter {
    RoleFilter {
        include_tests: include_tests.unwrap_or(false),
        include_examples: include_examples.unwrap_or(false),
    }
}

/// Output-7 step 17: the role filter of a request that names target kinds (`because`). A test,
/// example, or bench target kind that the default role filter removes turns on that role for this
/// request, and the advisory `role_filter_implied` diagnostic says so. An `include_tests: false`
/// or `include_examples: false` that the request sets for a kind that it names is a conflict: a
/// request error, because no row can match.
pub(crate) fn implied_role_filter(
    mode: &'static str,
    because: &'static str,
    target_kinds: &[CrateTargetKind],
    include_tests: Option<bool>,
    include_examples: Option<bool>,
) -> Result<(RoleFilter, Option<DiscoverDiagnostic>), McpError> {
    let mut enabled = Vec::new();
    let mut named = Vec::new();
    let mut resolve = |wanted: &[CrateTargetKind],
                       value: Option<bool>,
                       param: &'static str|
     -> Result<bool, McpError> {
        let kinds: Vec<&'static str> = target_kinds
            .iter()
            .filter(|kind| wanted.contains(kind))
            .map(|kind| kind.as_str())
            .collect();
        match (kinds.is_empty(), value) {
            (false, Some(false)) => Err(McpError::invalid_params(
                format!(
                    "{mode}: {because} names {}, but {param} is false, so no row can match; set {param}: true, or remove {} from {because}",
                    kinds.join(", "),
                    kinds.join(", ")
                ),
                Some(serde_json::json!({
                    "kind": "conflicting_fields",
                    "field": format!("request.params.{param}"),
                })),
            )),
            (false, None) => {
                enabled.push(param);
                named.extend(kinds);
                Ok(true)
            }
            (_, value) => Ok(value.unwrap_or(false)),
        }
    };
    let include_tests = resolve(&[CrateTargetKind::Test], include_tests, "include_tests")?;
    let include_examples = resolve(
        &[CrateTargetKind::Example, CrateTargetKind::Bench],
        include_examples,
        "include_examples",
    )?;
    let diagnostic = (!enabled.is_empty()).then(|| DiscoverDiagnostic::RoleFilterImplied {
        mode,
        because,
        message: format!(
            "{mode}: {because} names {}, which the default role filter removes, so this request turned on {}",
            named.join(", "),
            enabled.join(" and ")
        ),
        target_kinds: named,
        enabled,
    });
    Ok((
        RoleFilter {
            include_tests,
            include_examples,
        },
        diagnostic,
    ))
}

/// The role label of a row: absent for production code, which is the default.
fn role_label(role: CodeRole) -> Option<&'static str> {
    (role != CodeRole::Production).then_some(role.label())
}

/// Report the role filter of an aggregate when it removed code or kept code of unknown role.
/// `unit` names what `excluded_by_role` and `unknown` count (items, reference sites, findings).
/// This diagnostic is the one place of these counts: the `totals` of the aggregate do not repeat
/// them (output-7 step 11).
#[allow(clippy::too_many_arguments)]
fn push_role_filter_diagnostic(
    response: &mut DiscoverResponse,
    mode: &'static str,
    filter: RoleFilter,
    excluded_by_role: ExcludedByRole,
    excluded_crates_by_role: ExcludedByRole,
    mut excluded_crate_targets: Vec<String>,
    unknown: usize,
    unit: &'static str,
) {
    if excluded_by_role.is_empty() && excluded_crates_by_role.is_empty() && unknown == 0 {
        return;
    }
    excluded_crate_targets.sort();
    let mut message = format!(
        "{mode}: the role filter removed {} test, {} test-support, and {} example/bench {unit}",
        excluded_by_role.test, excluded_by_role.test_support, excluded_by_role.example_bench
    );
    if !excluded_crates_by_role.is_empty() {
        let total = excluded_crates_by_role.total();
        let noun = if total == 1 {
            "crate target"
        } else {
            "crate targets"
        };
        message.push_str(&format!(
            ", and {} test, {} test-support, and {} example/bench {noun}",
            excluded_crates_by_role.test,
            excluded_crates_by_role.test_support,
            excluded_crates_by_role.example_bench
        ));
        if let Some(list) = format_excluded_crate_target_list(total, &excluded_crate_targets) {
            message.push_str(&format!(" ({list})"));
        }
    }
    message.push_str(&format!(
        " (pass include_tests=true or include_examples=true to include them); {unknown} {unit} have an unknown role and stay."
    ));
    response.diagnostics.push(DiscoverDiagnostic::RoleFilter {
        mode,
        include_tests: filter.include_tests,
        include_examples: filter.include_examples,
        unit: Some(unit),
        excluded_by_role,
        excluded_crates_by_role,
        excluded_crate_targets,
        unknown_role_items: unknown,
        removed_rows_by_role: ExcludedByRole::default(),
        skipped_files_by_role: ExcludedByRole::default(),
        bm25_window: None,
        deprecated_parameter: None,
        message,
        hidden_hits: None,
    });
}

fn role_context(snap: &rmc_graph_store::OpenedSnapshot) -> Result<RoleContext, McpError> {
    RoleContext::new(snap).map_err(internal_error("role_context"))
}

fn workspace_summary(
    snap: &rmc_graph_store::OpenedSnapshot,
    filter: RoleFilter,
) -> Result<std::sync::Arc<CachedWorkspaceSummary>, McpError> {
    CachedWorkspaceSummary::for_snapshot(snap, filter).map_err(internal_error("workspace_summary"))
}

fn push_declarations_diagnostic_cached(
    response: &mut DiscoverResponse,
    snap: &rmc_graph_store::OpenedSnapshot,
    filter: RoleFilter,
    cached: Option<&CachedWorkspaceDeclarations>,
    mode: &'static str,
    meaning: &str,
) {
    if let Some(cached) = cached {
        response
            .diagnostics
            .extend(cached.diagnostic(mode, meaning));
    } else {
        push_declarations_diagnostic(response, snap, filter, mode, meaning);
    }
}

/// F1 (missing-derive-types): when a counted compilation's declarations are not proved
/// complete, the rows miss what the build dropped. The counted compilations are the ones that
/// the role filter admits ([`admitted_compilations`]), in the whole workspace: an aggregate also
/// counts the sites, the uses, and the collisions of the other crates. One
/// `declarations_incomplete` diagnostic names the incomplete compilations (with a cap) and makes
/// the status `incomplete`.
fn push_declarations_diagnostic(
    response: &mut DiscoverResponse,
    snap: &rmc_graph_store::OpenedSnapshot,
    filter: RoleFilter,
    mode: &'static str,
    meaning: &str,
) {
    use super::declarations::{
        DeclarationCheck, admitted_compilations, request_scope_declarations,
    };
    let diagnostic = match admitted_compilations(snap, filter) {
        Ok(admitted) => {
            request_scope_declarations(snap, &admitted, None, None, mode, false, meaning)
        }
        Err(error) => DeclarationCheck::failed(1, format!("{error:#}")).diagnostic(
            mode,
            "the workspace".to_string(),
            false,
            Vec::new(),
            meaning,
        ),
    };
    response.diagnostics.extend(diagnostic);
}

#[derive(Debug, Serialize)]
struct WireNodeKindCounts {
    workspace: usize,
    #[serde(rename = "crate")]
    crate_: usize,
    module: usize,
    item: usize,
    external_symbol: usize,
}

#[derive(Debug, Serialize)]
struct WireVisibilityCounts {
    #[serde(rename = "pub")]
    pub_: usize,
    pub_crate: usize,
    module_private: usize,
    restricted_to: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    unresolved_private_restrictions: Option<usize>,
}

#[derive(Debug, Serialize)]
struct WireWorkspaceStats<'a> {
    nodes: WireNodeKindCounts,
    #[serde(serialize_with = "serialize_snake_map_keys")]
    items_by_kind: &'a BTreeMap<String, usize>,
    #[serde(serialize_with = "serialize_snake_map_keys")]
    bindings_by_kind: &'a BTreeMap<String, usize>,
    visibility: WireVisibilityCounts,
    pub_crate_share: f64,
}

/// The `graph_stats_all_compilations` block of `workspace_overview detail: full`: native
/// envelope-v2 graph statistics with snake_case kind maps, `nodes.crate`, and one visibility
/// bucket per visibility (`pub`, `pub_crate`, `module_private`, `restricted_to`, and optional
/// `unresolved_private_restrictions`). `pub_crate_share` has 3 decimals.
fn discover_graph_stats(stats: &WorkspaceStats) -> Result<serde_json::Value, McpError> {
    let unresolved_private_restrictions = (stats.visibility.private
        > stats.visibility.module_private)
        .then_some(stats.visibility.private - stats.visibility.module_private);
    let wire = WireWorkspaceStats {
        nodes: WireNodeKindCounts {
            workspace: stats.nodes.workspace,
            crate_: stats.nodes.crate_,
            module: stats.nodes.module,
            item: stats.nodes.item,
            external_symbol: stats.nodes.external_symbol,
        },
        items_by_kind: &stats.items_by_kind,
        bindings_by_kind: &stats.bindings_by_kind,
        visibility: WireVisibilityCounts {
            pub_: stats.visibility.pub_,
            pub_crate: stats.visibility.pub_crate,
            module_private: stats.visibility.module_private,
            restricted_to: stats.visibility.restricted_to,
            unresolved_private_restrictions,
        },
        pub_crate_share: (stats.pub_crate_share * 1000.0).round() / 1000.0,
    };
    serde_json::to_value(wire).map_err(serialize_error)
}

const COUNTS_ARE_LOWER_BOUNDS: &str = "the counts are lower bounds, and the ratios can change: a dropped declaration and its uses are not counted";

/// Build the `workspace_overview` landing response.
///
/// TM-03 shape rules:
/// - A crate TARGET, not a crate name, is the unit: a lib and an integration test can share one
///   `qualified_name`, so every candidate carries its `target_kind`, and metrics are joined by
///   crate node id (never by name). A target and its `cfg(test)` copy are one crate row.
/// - Production code by default: the rows, the metrics, and the totals count only the crates and
///   items that the role filter admits (`include_tests`, `include_examples`).
/// - One list: the metrics of a crate (`include_metrics`, or `detail: full`) are in its candidate
///   `details`, so they describe the returned page only.
/// - `detail: compact` (the default) keeps headline totals plus the candidate centrality;
///   `detail: full` adds the whole `graph_stats_all_compilations` block and every metric of each candidate
///   (no preview text, which would only repeat the metrics).
pub fn workspace_overview(
    directory: &str,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: WorkspaceOverviewParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response(
            "workspace_overview",
            directory,
            page,
        ));
    };
    let include_metrics = params.include_metrics.unwrap_or(false);
    let detail = params.detail.unwrap_or_default();
    let (filter, implied) = implied_role_filter(
        "workspace_overview",
        "include_target_kinds",
        params.include_target_kinds.as_deref().unwrap_or(&[]),
        params.include_tests,
        params.include_examples,
    )?;
    let cached = workspace_summary(snap, filter)?;
    let stats = cached
        .workspace_stats(snap)
        .map_err(internal_error("workspace_stats"))?;
    let metrics = &cached.metrics;
    let metric_by_id: HashMap<NodeId, CrateMetric> = metrics
        .metrics
        .iter()
        .map(|metric| (metric.krate.id, metric.metric.clone()))
        .collect();
    let target_filter = workspace_overview_target_filter(&params);
    let mut target_kind_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut excluded_crates_by_role = ExcludedByRole::default();
    let mut excluded_crate_targets = Vec::new();
    let mut rows = Vec::new();
    for krate in cached.crates.values() {
        if !target_filter.is_empty() && !target_filter.contains(&krate.target_kind) {
            continue;
        }
        if !filter.admits(krate.role) {
            excluded_crates_by_role.record(krate.role);
            excluded_crate_targets.push(krate.label());
            continue;
        }
        let Some(node) = cached.crate_nodes.get(&krate.id) else {
            continue;
        };
        *target_kind_counts
            .entry(krate.target_kind.as_str().to_string())
            .or_insert(0) += 1;
        rows.push((krate.id, node.clone(), krate.target_kind));
    }
    sort_workspace_overview_rows(&mut rows, &metric_by_id);
    let overview_order_by = workspace_overview_order_by(
        params.include_target_kinds.is_some(),
        params.profile.unwrap_or_default(),
    );
    // On-point slice 5b (defect `01 I-3`): the landing profile lists the lib targets first, then
    // the bin targets (a stable sort keeps the centrality order inside each group).
    if params.include_target_kinds.is_none()
        && params.profile.unwrap_or_default() == WorkspaceOverviewProfile::Landing
    {
        rows.sort_by_key(|(_, _, kind)| *kind != CrateTargetKind::Lib);
    }
    let total = rows.len();
    let module_count_by_id: HashMap<NodeId, u32> = metrics
        .metrics
        .iter()
        .map(|metric| (metric.krate.id, metric.module_count))
        .collect();
    let matched = MatchedTotals {
        crate_targets: total,
        items: rows
            .iter()
            .filter_map(|(id, _, _)| metric_by_id.get(id))
            .map(|metric| metric.item_count as usize)
            .sum(),
        modules: rows
            .iter()
            .filter_map(|(id, _, _)| module_count_by_id.get(id))
            .map(|count| *count as usize)
            .sum(),
    };
    let (list_meta, rows) = page_list(rows, page);
    let mut candidates = Vec::new();
    for (idx, (id, node, target_kind)) in rows.iter().enumerate() {
        let rank = page.offset + idx + 1;
        let mut candidate =
            candidate_from_node(node, MatchSource::Structural, ScoreKind::None, rank);
        candidate.target_kind = Some(*target_kind);
        let role = cached
            .crates
            .get(id)
            .and_then(|krate| role_label(krate.role));
        if let Some(metric) = metric_by_id.get(id) {
            // The metrics live in the crate row itself (one list): `include_metrics` adds
            // them in every mode, also with `summary`.
            if include_metrics || (!page.summary && detail == WorkspaceOverviewDetail::Full) {
                candidate.details = Some(workspace_overview_metrics(metric));
            } else if !page.summary {
                candidate.details = Some(serde_json::json!({
                    "centrality": crate_centrality(metric),
                }));
            }
            // No `preview`: with `detail: full` the details already give every metric, and a
            // preview text would only repeat them (output-7 step 11).
        }
        if let Some(role) = role {
            let details = candidate
                .details
                .get_or_insert_with(|| serde_json::json!({}));
            details["role"] = serde_json::json!(role);
        }
        candidates.push(candidate);
    }
    let summary = WorkspaceOverview {
        ranking: "dependency_centrality_then_name",
        // Sorted: a set has no order of its own (the landing profile now names two kinds).
        target_kind_filter: {
            let mut kinds: Vec<CrateTargetKind> = target_filter.into_iter().collect();
            kinds.sort();
            kinds
        },
        filtered_target_counts: target_kind_counts,
        totals: workspace_overview_totals(&stats, cached.crates.len(), metrics, &matched),
        graph_stats_all_compilations: (detail == WorkspaceOverviewDetail::Full)
            .then(|| discover_graph_stats(&stats))
            .transpose()?,
    };
    let mut response = DiscoverResponse {
        request_kind: "workspace_overview",
        status: StatusFacts::of_word("ok"),
        next_cursor: None,
        directory: directory.to_string(),
        include_coverage: false,
        scope: None,
        list_meta: ListMeta {
            total_match_count: total,
            ..list_meta
        }
        .with_order_by(overview_order_by),
        page: None,
        candidates,
        rows_only: false,
        outline: None,
        summary: Some(DiscoverSummary {
            workspace_overview: Some(summary),
            ..Default::default()
        }),
        diagnostics: Vec::new(),
        work: None,
        readiness: None,
        timings: None,
        token_cost: 0,
    };
    response.diagnostics.extend(implied);
    push_role_filter_diagnostic(
        &mut response,
        "workspace_overview",
        filter,
        metrics.excluded_by_role,
        excluded_crates_by_role,
        excluded_crate_targets,
        metrics.unknown_role_items,
        "items",
    );
    push_declarations_diagnostic_cached(
        &mut response,
        snap,
        filter,
        cached.declarations.as_ref(),
        "workspace_overview",
        COUNTS_ARE_LOWER_BOUNDS,
    );
    Ok(response)
}

fn workspace_overview_target_filter(params: &WorkspaceOverviewParams) -> HashSet<CrateTargetKind> {
    if let Some(kinds) = &params.include_target_kinds {
        return kinds.iter().copied().collect();
    }
    // On-point slice 5b (defect `01 I-3`, decided): the landing profile shows the lib and the
    // bin targets, the code that ships; a workspace's binary is where it starts, so it is not
    // hidden. `all` adds every other kind (build scripts; tests, examples and benches with their
    // role flags).
    match params.profile.unwrap_or_default() {
        WorkspaceOverviewProfile::All => HashSet::new(),
        WorkspaceOverviewProfile::Landing => [CrateTargetKind::Lib, CrateTargetKind::Bin]
            .into_iter()
            .collect(),
    }
}

/// Co-located sort order label for [`workspace_overview`] and [`sort_workspace_overview_rows`]
/// (`15 I-13`).
pub(crate) fn workspace_overview_order_by(
    has_explicit_target_kinds: bool,
    profile: WorkspaceOverviewProfile,
) -> &'static str {
    if !has_explicit_target_kinds && profile == WorkspaceOverviewProfile::Landing {
        "lib_first_then_centrality_desc_then_name"
    } else {
        "centrality_desc_then_name"
    }
}

pub(crate) fn sort_workspace_overview_rows(
    rows: &mut [(NodeId, Node, CrateTargetKind)],
    metric_by_id: &HashMap<NodeId, CrateMetric>,
) {
    rows.sort_by(|(a_id, a, a_kind), (b_id, b, b_kind)| {
        let a_centrality = metric_by_id.get(a_id).map(crate_centrality).unwrap_or(0);
        let b_centrality = metric_by_id.get(b_id).map(crate_centrality).unwrap_or(0);
        b_centrality
            .cmp(&a_centrality)
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            .then_with(|| a_kind.cmp(b_kind))
    });
}

/// The totals of the crate rows that match the target-kind filter (before paging).
pub(crate) struct MatchedTotals {
    pub(crate) crate_targets: usize,
    pub(crate) items: usize,
    pub(crate) modules: usize,
}

/// Headline counters that stay in EVERY overview: the bulky per-kind
/// `graph_stats_all_compilations` breakdown is opt-in behind `detail: full` (TM-03).
///
/// `crate_targets` counts crates (a target and its `cfg(test)` copy are one); `compilations`
/// counts the graph's compilations. `modules` and `items` count each admitted module and item one
/// time for each crate that compiles it, in every crate of the workspace. The `matched_*`
/// counters count the same, but only in the crates that match the target-kind filter (the rows
/// of the response). The items that the role filter removed, and the items of unknown role, are
/// in the `role_filter` diagnostic only.
pub(crate) fn workspace_overview_totals(
    stats: &WorkspaceStats,
    crate_targets: usize,
    metrics: &RoleMetrics,
    matched: &MatchedTotals,
) -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "crate_targets": crate_targets,
        "compilations": stats.nodes.crate_,
        "modules": metrics.modules,
        "items": metrics.items,
        "matched_crate_targets": matched.crate_targets,
        "matched_modules": matched.modules,
        "matched_items": matched.items,
    }))
}

/// The dependency metrics of one crate row (`include_metrics`, or `detail: full`). The crate
/// row already carries `target_kind`. ID policy (PR-7): no raw `crate_id`.
pub(crate) fn workspace_overview_metrics(metric: &CrateMetric) -> serde_json::Value {
    serde_json::json!({
        "centrality": crate_centrality(metric),
        "afferent": metric.afferent,
        "efferent": metric.efferent,
        "instability": round_ratio(metric.instability),
        "abstractness": round_ratio(metric.abstractness),
        "item_count": metric.item_count
    })
}

/// Default edge page limit for `structural_summary(role="crate_edges")` when top-level `limit`
/// is omitted, keeping default responses under the 4,000-token lean guard.
pub const CRATE_EDGES_DEFAULT_LIMIT: usize = 20;

/// Default finding page limit for `structural_summary(role="name_collisions")` when top-level
/// `limit` is omitted, keeping multi-location collision pages comfortably under 4,000 tokens.
pub const NAME_COLLISIONS_DEFAULT_LIMIT: usize = 12;

/// Default candidate page limit for `structural_summary(role="dead_pub_report")` when top-level
/// `limit` is omitted, keeping initial summary responses compact alongside the complete per-crate
/// breakdown in `summary.structural_aggregate.rows.crates`.
pub const DEAD_PUB_REPORT_DEFAULT_LIMIT: usize = 10;

/// Return the default page limit for a `structural_summary` role when top-level `limit` is
/// omitted.
#[must_use]
pub const fn structural_summary_default_limit(role: StructuralAggregateRole) -> usize {
    match role {
        StructuralAggregateRole::CrateEdges => CRATE_EDGES_DEFAULT_LIMIT,
        StructuralAggregateRole::NameCollisions => NAME_COLLISIONS_DEFAULT_LIMIT,
        StructuralAggregateRole::DeadPubReport => DEAD_PUB_REPORT_DEFAULT_LIMIT,
        StructuralAggregateRole::CrateMetrics | StructuralAggregateRole::ForbiddenDependencies => {
            crate::response::DEFAULT_LIST_LIMIT
        }
    }
}

/// Resolve the effective [`ListPage`] for `structural_summary`, applying each role's lean default
/// limit when `limit` is omitted while preserving explicit `limit` opt-in verbatim.
pub fn structural_summary_page(
    role: StructuralAggregateRole,
    pagination: &crate::params::ListPaginationParams,
) -> ListPage {
    let mut page = crate::response::list_page(pagination);
    if pagination.limit.is_none() {
        page.limit = structural_summary_default_limit(role);
    }
    page
}

/// Fail-closed validation of `StructuralSummaryParams::crate_names`, shared by both
/// `discover::validate_structural_summary_params` and `structural_summary`.
pub fn validate_crate_names(params: &StructuralSummaryParams) -> Result<(), McpError> {
    use rmc_tools_common::wire_errors::{conflicting_fields, option_not_applicable, request_error};
    let Some(crate_names) = params.crate_names.as_ref() else {
        return Ok(());
    };
    if params.role != StructuralAggregateRole::CrateEdges {
        let got = format!("role {}", snake_name(&format!("{:?}", params.role)));
        return Err(option_not_applicable(
            "request.params.crate_names",
            "role crate_edges",
            &got,
        ));
    }
    if crate_names.is_empty() {
        return Err(request_error("invalid_value", "request.params.crate_names")
            .value(serde_json::json!([]))
            .detail("crate_names must contain at least one workspace crate name")
            .into_error());
    }
    if let Some(scope) = params.scope.as_ref()
        && let Some(other) = scope
            .crate_name
            .as_ref()
            .map(|_| "request.params.scope.crate_name")
            .or_else(|| scope.module.as_ref().map(|_| "request.params.scope.module"))
    {
        return Err(conflicting_fields(
            "request.params.crate_names",
            &[other],
            "use crate_names for a multi-crate subgraph, or scope for a single crate/module",
        ));
    }
    Ok(())
}

pub fn structural_summary(
    directory: &str,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: StructuralSummaryParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response(
            "structural_summary",
            directory,
            page,
        ));
    };
    if params.role != StructuralAggregateRole::ForbiddenDependencies && params.rules.is_some() {
        return Err(McpError::invalid_params(
            "structural_summary.rules is only supported for role forbidden_dependencies",
            Some(serde_json::json!({
                "kind": "option_not_applicable",
                "field": "request.params.rules",
            })),
        ));
    }
    if params.role != StructuralAggregateRole::CrateMetrics && params.sort_by.is_some() {
        return Err(McpError::invalid_params(
            "structural_summary.sort_by is only supported for role crate_metrics",
            Some(serde_json::json!({
                "kind": "option_not_applicable",
                "field": "request.params.sort_by",
            })),
        ));
    }
    if params.role != StructuralAggregateRole::NameCollisions && params.source_scope.is_some() {
        return Err(McpError::invalid_params(
            "structural_summary.source_scope is only supported for role name_collisions",
            Some(serde_json::json!({
                "kind": "option_not_applicable",
                "field": "request.params.source_scope",
            })),
        ));
    }
    if params.role == StructuralAggregateRole::ForbiddenDependencies && params.rules.is_none() {
        return Err(McpError::invalid_params(
            "structural_summary role forbidden_dependencies requires `rules`",
            Some(serde_json::json!({
                "kind": "missing_field",
                "field": "request.params.rules",
            })),
        ));
    }
    validate_crate_names(&params)?;
    // PR-7 payload discipline: bulky nested member lists are OFF by default and
    // opt-in via `include_symbols`; each role response fn additionally enforces
    // that `summary:true` wins over the opt-in.
    let include_symbols = params.include_symbols.unwrap_or(false);
    let mut filter = role_filter(params.include_tests, params.include_examples);
    super::navigation::validate_scope_if_snapshot(Some(snap), params.scope.as_ref())?;
    let scope = if let Some(crate_names) = params.crate_names.as_deref() {
        for name in crate_names {
            super::navigation::resolve_crate_id_in(snap, "request.params.crate_names", name)?;
        }
        AggregateScope::with_crates(crate_names.iter().cloned())
    } else {
        aggregate_scope(params.role, params.scope.as_ref())?
    };
    let mut cached_summary: Option<std::sync::Arc<CachedWorkspaceSummary>> = None;
    let response = match params.role {
        StructuralAggregateRole::CrateMetrics => {
            let summary = workspace_summary(snap, filter)?;
            let scoped_metrics;
            let metrics = if scope.is_scoped() {
                scoped_metrics = summary.metrics_in_crate_scope(&scope);
                &scoped_metrics
            } else {
                &summary.metrics
            };
            let mut response = crate_metrics_response_sorted(
                directory,
                params.scope,
                metrics,
                page,
                params.sort_by,
            )?;
            push_role_filter_diagnostic(
                &mut response,
                "structural_summary",
                filter,
                metrics.excluded_by_role,
                metrics.excluded_crates_by_role,
                summary.excluded_crate_labels(&scope),
                metrics.unknown_role_items,
                "items",
            );
            cached_summary = Some(summary);
            response
        }
        StructuralAggregateRole::CrateEdges => {
            let symbol_page = EdgeSymbolPage::from_params(
                params.symbol_offset,
                params.symbol_limit,
                params.include_variants,
            );
            let (mut response, excluded, unknown) = if scope.module.is_none() {
                let summary = workspace_summary(snap, filter)?;
                let (edge_refs, excluded, unknown) = summary.edge_refs_in_crate_scope(&scope);
                let response = crate_edges_response_from_refs(
                    directory,
                    params.scope,
                    edge_refs,
                    page,
                    include_symbols,
                    symbol_page,
                )?;
                cached_summary = Some(summary);
                (response, excluded, unknown)
            } else {
                let context = role_context(snap)?;
                let edges = context
                    .edges_in(snap, filter, &scope)
                    .map_err(internal_error("crate_edges"))?;
                let (excluded, unknown) = (edges.excluded_by_role, edges.unknown_role_refs);
                let response = crate_edges_response_with_symbol_page(
                    directory,
                    params.scope,
                    edges,
                    page,
                    include_symbols,
                    symbol_page,
                )?;
                (response, excluded, unknown)
            };
            push_role_filter_diagnostic(
                &mut response,
                "structural_summary",
                filter,
                excluded,
                ExcludedByRole::default(),
                Vec::new(),
                unknown,
                "reference sites",
            );
            response
        }
        StructuralAggregateRole::NameCollisions => {
            let context = role_context(snap)?;
            let overlap_scope = match params.source_scope.as_deref() {
                Some(raw) => parse_overlap_scope(Some(raw))?,
                None => rmc_graph_query::model::OverlapScope::All,
            };
            let overlaps = context.overlaps_in_scope(filter, &scope, overlap_scope);
            let (excluded, excluded_crates, unknown) = (
                overlaps.excluded_by_role,
                overlaps.excluded_crates_by_role,
                overlaps.unknown_role_items,
            );
            let mut response =
                name_collisions_response(directory, params.scope, overlaps, page, include_symbols)?;
            push_role_filter_diagnostic(
                &mut response,
                "structural_summary",
                filter,
                excluded,
                excluded_crates,
                context.excluded_crate_labels(filter, &scope),
                unknown,
                "items",
            );
            response
        }
        StructuralAggregateRole::DeadPubReport => {
            let context = role_context(snap)?;
            let report = snap
                .dead_pub_report()
                .map_err(internal_error("dead_pub_report"))?;
            let merged = context.dead_pub_in(filter, &report, &scope);
            let mut candidates = Vec::new();
            for krate in &merged.crates {
                for finding in &krate.findings {
                    if let Some(node) = context.nodes.get(&finding.finding.target) {
                        candidates.push(candidate_from_node(
                            node,
                            MatchSource::Structural,
                            ScoreKind::Boolean,
                            candidates.len() + 1,
                        ));
                    }
                }
            }
            let mut response = dead_pub_report_response(
                directory,
                params.scope,
                &merged,
                candidates,
                page,
                include_symbols,
            )?;
            if params.include_symbols == Some(true) {
                response.diagnostics.push(DiscoverDiagnostic::RequestNotice {
                    notice: "not_applied",
                    field: "request.params.include_symbols".to_owned(),
                    requested: Some(serde_json::json!(true)),
                    applied: None,
                    message: "dead_pub_report: every finding is a row of `candidates` (paged by `page`), so include_symbols adds no list to the crate rows".to_owned(),
                });
            }
            push_role_filter_diagnostic(
                &mut response,
                "structural_summary",
                filter,
                merged.excluded_by_role,
                merged.excluded_crates_by_role,
                context.excluded_crate_labels(filter, &scope),
                merged.unknown_role_items,
                "findings",
            );
            response
        }
        StructuralAggregateRole::ForbiddenDependencies => {
            let rules = params.rules.unwrap_or_default();
            let explicit_rule_kinds = rule_consumer_target_kinds(&rules);
            let (effective_filter, implied) = implied_role_filter(
                "structural_summary",
                "rules.consumer_kinds",
                &explicit_rule_kinds,
                params.include_tests,
                params.include_examples,
            )?;
            filter = effective_filter;
            let summary = workspace_summary(snap, filter)?;
            let (edge_refs, excluded, unknown) = summary.edge_refs_in_crate_scope(&scope);
            let mut response =
                forbidden_dependencies_response(directory, params.scope, &edge_refs, &rules, page)?;
            response
                .diagnostics
                .extend(unmatched_rule_patterns(&summary.crates, &rules));
            if let Some(diagnostic) = implied {
                response.diagnostics.push(diagnostic);
            }
            push_role_filter_diagnostic(
                &mut response,
                "structural_summary",
                filter,
                excluded,
                ExcludedByRole::default(),
                Vec::new(),
                unknown,
                "reference sites",
            );
            cached_summary = Some(summary);
            response
        }
    };
    let mut response = response;
    // A scoped `crate_edges` or `name_collisions` keeps the workspace as the declaration scope:
    // the rows of a crate are edges and collisions with other crates, and a declaration that the
    // build dropped in any crate (a use of the scope crate, or a type with a colliding name) can
    // hide one of them. The text says so, so that a gap of another crate in the sample is not a
    // surprise.
    let scope_module = response
        .scope
        .as_ref()
        .and_then(|scope| scope.module.clone());
    let scoped = response
        .scope
        .as_ref()
        .and_then(|scope| scope.module.clone().or_else(|| scope.crate_name.clone()));
    let scoped_meaning = scoped.as_deref().map(|scope| match params.role {
        StructuralAggregateRole::NameCollisions => format!(
            "the scope is the workspace, because a type that the build dropped in any crate can collide with a type of `{scope}`: the collisions are lower bounds"
        ),
        // On-point slice 1 (defect `07 I-12`): `scope.module` keeps the edges out of the module,
        // the consumer side, so the text says which uses can be missing.
        StructuralAggregateRole::CrateEdges if scope_module.is_some() => format!(
            "the rows are the uses that `{scope}` makes of other crates (the consumer side), and the scope is the workspace: a use in a declaration of `{scope}` that the build dropped, or a use of a dropped declaration of another crate, can be missing, so the counts are lower bounds"
        ),
        _ => format!(
            "the scope is the workspace, because a use of `{scope}` in a declaration that the build dropped in any crate can hide an edge: the counts are lower bounds"
        ),
    });
    let meaning = match params.role {
        StructuralAggregateRole::CrateEdges | StructuralAggregateRole::NameCollisions
            if scoped_meaning.is_some() =>
        {
            scoped_meaning.as_deref().unwrap_or(COUNTS_ARE_LOWER_BOUNDS)
        }
        StructuralAggregateRole::CrateMetrics
        | StructuralAggregateRole::CrateEdges
        | StructuralAggregateRole::ForbiddenDependencies => COUNTS_ARE_LOWER_BOUNDS,
        StructuralAggregateRole::NameCollisions => {
            "collisions with a dropped declaration are missing, so the counts are lower bounds"
        }
        StructuralAggregateRole::DeadPubReport => {
            "the findings can be wrong in both directions: a dropped declaration hides its finding, and a dropped use can make a used item look unused"
        }
    };
    push_declarations_diagnostic_cached(
        &mut response,
        snap,
        filter,
        cached_summary
            .as_ref()
            .and_then(|summary| summary.declarations.as_ref()),
        "structural_summary",
        meaning,
    );
    // On-point slice 5: the slice 1 stopgap (`dead_pub_name_only`) is gone; `dead_pub_report`
    // follows type references like `dead_pub`, and counts every target kind as a consumer.
    Ok(response)
}

fn rule_consumer_target_kinds(rules: &[ForbiddenDependencyRule]) -> Vec<CrateTargetKind> {
    let mut kinds = Vec::new();
    for rule in rules {
        let Some(consumer_kinds) = rule.consumer_kinds.as_ref() else {
            continue;
        };
        for raw in consumer_kinds {
            let normalized = normalize_consumer_kind(raw);
            let parsed = match normalized.as_str() {
                "lib" => Some(CrateTargetKind::Lib),
                "bin" => Some(CrateTargetKind::Bin),
                "example" => Some(CrateTargetKind::Example),
                "test" => Some(CrateTargetKind::Test),
                "bench" => Some(CrateTargetKind::Bench),
                "build" => Some(CrateTargetKind::Build),
                _ => None,
            };
            if let Some(kind) = parsed
                && !kinds.contains(&kind)
            {
                kinds.push(kind);
            }
        }
    }
    kinds
}

fn forbidden_dependencies_response(
    directory: &str,
    scope: Option<DiscoverScope>,
    role_edges: &[&RoleEdge],
    rules: &[ForbiddenDependencyRule],
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let mut violations: Vec<ForbiddenDependencyViolation> = Vec::new();
    for &role_edge in role_edges {
        let consumer_kind = role_edge.consumer.target_kind.as_str();
        for (idx, rule) in rules.iter().enumerate() {
            if !rule_allows_consumer_kind(rule, consumer_kind) {
                continue;
            }
            if !glob_match(&rule.consumer, &role_edge.consumer.name) {
                continue;
            }
            if !glob_match(&rule.producer, &role_edge.producer.name) {
                continue;
            }
            if let Some(except) = rule.except.as_ref()
                && glob_match(except, &role_edge.consumer.name)
            {
                continue;
            }
            let total_refs =
                role_edge.edge.total_refs_via_imports + role_edge.edge.total_refs_via_usages;
            let sample_symbol = role_edge
                .edge
                .symbols
                .first()
                .map(|s| s.target_qualified.clone());
            violations.push(ForbiddenDependencyViolation {
                rule_index: idx,
                consumer_crate: role_edge.edge.consumer_crate.clone(),
                producer_crate: role_edge.edge.producer_crate.clone(),
                severity: rule.severity.clone(),
                message: rule.message.clone(),
                sample_symbol,
                unique_symbols: role_edge.edge.unique_symbols,
                total_refs,
            });
        }
    }
    violations.sort_by(|a, b| {
        a.rule_index
            .cmp(&b.rule_index)
            .then_with(|| a.consumer_crate.cmp(&b.consumer_crate))
            .then_with(|| a.producer_crate.cmp(&b.producer_crate))
            .then_with(|| a.sample_symbol.cmp(&b.sample_symbol))
    });
    let total = violations.len();
    // On-point slice 6b (proposal 12, richer answers; defect `07 I-13`): one verdict for each
    // rule, with the patterns it was checked with, and what the check reads: the direct crate
    // edges, so a dependency through another crate is no violation.
    let verdicts = rules
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            let count = violations
                .iter()
                .filter(|violation| violation.rule_index == index)
                .count();
            let mut verdict = serde_json::json!({
                "rule_index": index,
                "consumer": rule.consumer,
                "producer": rule.producer,
                "verdict": if count == 0 { "pass" } else { "fail" },
                "violation_count": count,
            });
            if let Some(except) = &rule.except {
                verdict["except"] = serde_json::json!(except);
            }
            if let Some(kinds) = &rule.consumer_kinds {
                verdict["consumer_kinds"] = serde_json::json!(kinds);
            }
            verdict
        })
        .collect::<Vec<_>>();
    let (rows_meta, paged_violations) = page_list(violations, page);
    let wire_violations: Vec<WireForbiddenViolation> = paged_violations
        .iter()
        .map(WireForbiddenViolation::from_violation)
        .collect();
    let rows = serde_json::json!({
        "totals": {
            "rule_count": rules.len(),
            "violation_count": total,
        },
        "rules": verdicts,
        "edges_checked": "direct",
        "violations": serde_json::to_value(&wire_violations).map_err(serialize_error)?,
    });
    Ok(rows_only_aggregate_response(
        "forbidden_dependencies",
        directory,
        scope,
        rows,
        rows_meta,
    ))
}

/// Local envelope-v2 wire wrapper for `rmc_graph_query::model::ForbiddenDependencyViolation`
/// (keeps `../rust-frontend` untouched): wraps `consumer`, `producer`, and `sample_symbol` as
/// [`RoleNode`]s.
#[derive(Debug, Serialize)]
struct WireForbiddenViolation {
    rule_index: usize,
    consumer: RoleNode,
    producer: RoleNode,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sample_symbol: Option<RoleNode>,
    unique_symbols: usize,
    total_refs: usize,
}

impl WireForbiddenViolation {
    fn from_violation(v: &ForbiddenDependencyViolation) -> Self {
        Self {
            rule_index: v.rule_index,
            consumer: RoleNode::named(&v.consumer_crate),
            producer: RoleNode::named(&v.producer_crate),
            severity: v.severity.clone(),
            message: v.message.clone(),
            sample_symbol: v.sample_symbol.as_deref().map(RoleNode::named),
            unique_symbols: v.unique_symbols,
            total_refs: v.total_refs,
        }
    }
}

/// The most crate names that an unmatched-pattern notice lists.
const UNMATCHED_NAME_LIMIT: usize = 20;

/// On-point slice 1 (proposal 7.4.8, defect `07 I-13`): a rule pattern that no workspace crate
/// matches can never report a violation, so it gets a `never_matches` notice: a `consumer` glob
/// that names no crate of the rule's consumer kinds (for example the package name `cli` of the
/// crate `coding_agent`), a `producer` glob that names no crate, and an `except` glob that names
/// no crate that the rule's `consumer` matches. `except` is tested against the consumer crate
/// only. A crate with no edge is a crate: a rule about it passes, and gets no notice.
fn unmatched_rule_patterns(
    crates: &BTreeMap<NodeId, super::workspace_roles::RoleCrate>,
    rules: &[ForbiddenDependencyRule],
) -> Vec<DiscoverDiagnostic> {
    let names = |pick: &dyn Fn(&super::workspace_roles::RoleCrate) -> bool| {
        let names = crates
            .values()
            .filter(|krate| pick(krate))
            .map(|krate| krate.name.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let listed = names
            .iter()
            .take(UNMATCHED_NAME_LIMIT)
            .cloned()
            .collect::<Vec<_>>();
        (names, listed.join(", "))
    };
    let mut notices = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let (consumers, consumer_list) =
            names(&|krate| rule_allows_consumer_kind(rule, krate.target_kind.as_str()));
        let (producers, producer_list) = names(&|_| true);
        let mut notice = |field: &str, pattern: &str, message: String| {
            notices.push(DiscoverDiagnostic::RequestNotice {
                notice: "never_matches",
                field: format!("request.params.rules[{index}].{field}"),
                requested: Some(serde_json::json!(pattern)),
                applied: None,
                message,
            });
        };
        if !consumers
            .iter()
            .any(|name| glob_match(&rule.consumer, name))
        {
            notice(
                "consumer",
                &rule.consumer,
                format!(
                    "forbidden_dependencies rule {index}: consumer `{}` matches no workspace crate of the rule's consumer kinds, so the rule can report no violation (crate names, not package names: {consumer_list})",
                    rule.consumer
                ),
            );
        }
        if !producers
            .iter()
            .any(|name| glob_match(&rule.producer, name))
        {
            notice(
                "producer",
                &rule.producer,
                format!(
                    "forbidden_dependencies rule {index}: producer `{}` matches no workspace crate, so the rule can report no violation (crate names: {producer_list})",
                    rule.producer
                ),
            );
        }
        if let Some(except) = rule.except.as_deref()
            && !consumers
                .iter()
                .any(|name| glob_match(&rule.consumer, name) && glob_match(except, name))
        {
            let producer_hit = producers.iter().any(|name| glob_match(except, name));
            notice(
                "except",
                except,
                format!(
                    "forbidden_dependencies rule {index}: except `{except}` matches no consumer crate that consumer `{}` matches, so it never removes a violation; except is tested against the consumer crate only{}",
                    rule.consumer,
                    if producer_hit {
                        " (it matches a producer crate, which except does not read)"
                    } else {
                        ""
                    }
                ),
            );
        }
    }
    notices
}

fn rule_allows_consumer_kind(rule: &ForbiddenDependencyRule, consumer_kind: &str) -> bool {
    let allowed = match rule
        .consumer_kinds
        .as_ref()
        .filter(|kinds| !kinds.is_empty())
    {
        Some(kinds) => kinds.as_slice(),
        None => return matches!(consumer_kind, "lib" | "bin"),
    };
    allowed.iter().any(|kind| {
        let kind = normalize_consumer_kind(kind);
        kind == "*" || kind == consumer_kind
    })
}

fn normalize_consumer_kind(kind: &str) -> String {
    match kind.trim() {
        "custom-build" => "build".to_string(),
        other => other.to_ascii_lowercase(),
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut cursor: usize = 0;
    let last = parts.len() - 1;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            if i == last {
                return true;
            }
            continue;
        }
        if i == 0 {
            if !text[cursor..].starts_with(part) {
                return false;
            }
            cursor += part.len();
        } else if i == last {
            return text[cursor..].ends_with(part) && text.len() - cursor >= part.len();
        } else {
            match text[cursor..].find(part) {
                Some(pos) => cursor += pos + part.len(),
                None => return false,
            }
        }
    }
    true
}

/// The scope that a `structural_summary` role applies. Every role applies `scope.crate_name` (the
/// rows of the crates with that name, and the edges, collisions, and findings that they take
/// part in). `crate_edges` and `dead_pub_report` also apply `scope.module` (the sites and the
/// findings in the module). `crate_metrics`, `name_collisions`, and `forbidden_dependencies`
/// evaluate whole crates, so they refuse a module scope.
fn aggregate_scope(
    role: StructuralAggregateRole,
    scope: Option<&DiscoverScope>,
) -> Result<AggregateScope, McpError> {
    let Some(scope) = scope else {
        return Ok(AggregateScope::default());
    };
    if let Some(module) = scope.module.as_deref() {
        let role_name = match role {
            StructuralAggregateRole::CrateMetrics => Some("crate_metrics"),
            StructuralAggregateRole::NameCollisions => Some("name_collisions"),
            StructuralAggregateRole::ForbiddenDependencies => Some("forbidden_dependencies"),
            StructuralAggregateRole::CrateEdges | StructuralAggregateRole::DeadPubReport => None,
        };
        if let Some(role_name) = role_name {
            return Err(McpError::invalid_params(
                format!(
                    "structural_summary {role_name} counts whole crates and cannot apply scope.module `{module}`; use scope.crate_name, or the role crate_edges or dead_pub_report for a module"
                ),
                Some(serde_json::json!({
                    "kind": "option_not_applicable",
                    "field": "request.params.scope.module",
                })),
            ));
        }
    }
    Ok(AggregateScope::new(
        scope.crate_name.as_deref(),
        scope.module.as_deref(),
    ))
}

/// Tail for a `structural_summary` role whose candidates are its list and whose rows are a short
/// summary (`dead_pub_report`: the findings, and one row for each crate): the response
/// `list_meta` pages the candidates (omitted when `page.summary` is true, leaving only the
/// per-crate rows and totals), and the rows are not paged, so the response has one list meta.
fn structural_aggregate_response(
    role: &'static str,
    directory: &str,
    scope: Option<DiscoverScope>,
    page: ListPage,
    candidates: Vec<DiscoverCandidate>,
    rows: serde_json::Value,
) -> DiscoverResponse {
    let total = candidates.len();
    let (list_meta, candidates) = if page.summary {
        (
            ListMeta {
                total_match_count: total,
                offset: page.offset,
                limit: page.limit,
                summary: true,
                returned_match_count: 0,
                ..ListMeta::default()
            },
            Vec::new(),
        )
    } else {
        page_list(candidates, page)
    };
    let mut response = response_with_candidates(
        "structural_summary",
        directory,
        scope,
        list_meta_with_total(list_meta, total),
        candidates,
        Vec::new(),
    );
    response.summary = Some(DiscoverSummary {
        structural_aggregate: Some(StructuralAggregate {
            role: role.to_string(),
            rows,
            rows_meta: None,
        }),
        ..Default::default()
    });
    response
}

/// Tail for a `structural_summary` role whose rows are its only list (`crate_edges`,
/// `crate_metrics`): no candidate list, and the response `list_meta` pages the rows.
fn rows_only_aggregate_response(
    role: &'static str,
    directory: &str,
    scope: Option<DiscoverScope>,
    rows: serde_json::Value,
    rows_meta: ListMeta,
) -> DiscoverResponse {
    let mut response = response_with_candidates(
        "structural_summary",
        directory,
        scope,
        rows_meta,
        Vec::new(),
        Vec::new(),
    );
    response.rows_only = true;
    response.summary = Some(DiscoverSummary {
        structural_aggregate: Some(StructuralAggregate {
            role: role.to_string(),
            rows,
            rows_meta: None,
        }),
        ..Default::default()
    });
    response
}

/// Build the `structural_summary(crate_metrics)` response. Pure given the role-aware
/// `metrics`. Shape rules (crate_edges idiom):
/// - One row for each crate (a target and its `cfg(test)` copy are one), ordered by
///   dependency centrality (afferent + efferent) descending, then crate name, then target kind —
///   the same ranking workspace_overview uses.
/// - `summary.rows` = `{ totals, metrics }` with compact per-crate rows (no raw `crate_id`, but
///   always a `target_kind`, and a `role` when it is not production code), paged by the shared
///   offset/limit knobs (the response `list_meta`). `totals.item_count` is the sum of the rows.
///   The items and crates that the role filter removed are in the `role_filter` diagnostic only.
/// - No candidate list: each candidate only repeated its metric row.
#[cfg(test)]
pub(crate) fn crate_metrics_response(
    directory: &str,
    scope: Option<DiscoverScope>,
    metrics: &RoleMetrics,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    crate_metrics_response_sorted(directory, scope, metrics, page, None)
}

pub(crate) fn crate_metrics_response_sorted(
    directory: &str,
    scope: Option<DiscoverScope>,
    metrics: &RoleMetrics,
    page: ListPage,
    sort_by: Option<CrateMetricSortBy>,
) -> Result<DiscoverResponse, McpError> {
    let sort_by = sort_by.unwrap_or(CrateMetricSortBy::Centrality);
    let mut rows: Vec<_> = metrics.metrics.iter().collect();
    rows.sort_by(|a, b| {
        let primary = match sort_by {
            CrateMetricSortBy::Centrality => {
                crate_centrality(&b.metric).cmp(&crate_centrality(&a.metric))
            }
            CrateMetricSortBy::Afferent => b.metric.afferent.cmp(&a.metric.afferent),
            CrateMetricSortBy::Efferent => b.metric.efferent.cmp(&a.metric.efferent),
            CrateMetricSortBy::Instability => b.metric.instability.total_cmp(&a.metric.instability),
            CrateMetricSortBy::ItemCount => b.metric.item_count.cmp(&a.metric.item_count),
            CrateMetricSortBy::Name => a.krate.name.cmp(&b.krate.name),
        };
        primary
            .then_with(|| a.krate.name.cmp(&b.krate.name))
            .then_with(|| a.krate.target_kind.cmp(&b.krate.target_kind))
    });
    let totals = serde_json::json!({
        "crate_count": rows.len(),
        "item_count": rows.iter().map(|row| u64::from(row.metric.item_count)).sum::<u64>(),
    });
    let compact_rows: Vec<CrateMetricRow<'_>> = rows
        .iter()
        .map(|row| {
            crate_metric_row(&row.metric, row.krate.target_kind)
                .with_role(role_label(row.krate.role))
        })
        .collect();
    let (rows_meta, paged_rows) = page_list(compact_rows, page);
    let rows_meta = rows_meta.with_order_by(match sort_by {
        CrateMetricSortBy::Centrality => "centrality_desc",
        CrateMetricSortBy::Afferent => "afferent_desc",
        CrateMetricSortBy::Efferent => "efferent_desc",
        CrateMetricSortBy::Instability => "instability_desc",
        CrateMetricSortBy::ItemCount => "item_count_desc",
        CrateMetricSortBy::Name => "name",
    });
    let rows = serde_json::json!({
        "totals": totals,
        "metrics": serde_json::to_value(paged_rows).map_err(serialize_error)?,
    });
    Ok(rows_only_aggregate_response(
        "crate_metrics",
        directory,
        scope,
        rows,
        rows_meta,
    ))
}

/// Flatten the name collisions into one compact finding row per entry, tagged
/// by `finding` family. A cross-crate collision gives its `locations` (each with its qualified
/// name, crate, and item kind) unless `summary` is on (`with_locations` false). The bulky member
/// lists of the other families (`qualified_names`, `crates`) are attached only when
/// `include_symbols` is on.
fn name_collision_rows(
    overlaps: &RoleOverlaps,
    include_symbols: bool,
    with_locations: bool,
) -> Vec<serde_json::Value> {
    let mut rows = Vec::new();
    for collision in &overlaps.cross_crate_type_collisions {
        let mut row = serde_json::json!({
            "finding": "cross_crate_type_collision",
            "name": collision.name,
            "location_count": collision.locations.len(),
        });
        if with_locations {
            row["locations"] = serde_json::json!(collision.locations);
        }
        rows.push(row);
    }
    for shadow in &overlaps.module_shadows {
        let mut row = serde_json::json!(shadow);
        row["finding"] = serde_json::json!("module_shadow");
        rows.push(row);
    }
    for duplicate in &overlaps.within_crate_type_duplicates {
        let mut row = serde_json::json!({
            "finding": "within_crate_type_duplicate",
            "crate_name": duplicate.crate_name,
            "name": duplicate.name,
            "duplicate_count": duplicate.qualified_names.len(),
        });
        if duplicate.target_kind != CrateTargetKind::Lib {
            row["target_kind"] = serde_json::json!(duplicate.target_kind);
        }
        if with_locations {
            row["locations"] = serde_json::json!(duplicate.locations);
        }
        if include_symbols {
            row["qualified_names"] = serde_json::json!(duplicate.qualified_names);
        }
        rows.push(row);
    }
    for common in &overlaps.common_fn_names {
        let mut row = serde_json::json!({
            "finding": "common_fn_name",
            "name": common.name,
            "crate_count": common.crates.len(),
        });
        if include_symbols {
            row["crates"] = serde_json::json!(common.crates);
        }
        rows.push(row);
    }
    rows
}

/// Build the `structural_summary(name_collisions)` response. Pure given
/// `overlaps`. Shape rules (crate_edges idiom):
/// - An item and its own `cfg(test)` copy are one item, so they never collide;
///   test code is admitted only with `include_tests`.
/// - Candidates: one per cross-crate collision location, with the small
///   `{collision, crate_name, item_kind}` details (plus `target_kind` and
///   `role` when they are not `lib` and `production`); `summary:true` drops
///   details.
/// - `summary.rows` = `{ totals, findings }`: per-family totals plus ONE
///   unified compact finding list (tagged rows in report order:
///   collisions, module shadows, within-crate duplicates, common fn names),
///   paged by the shared offset/limit knobs (`rows_meta`).
/// - Bulky member lists are opt-in via `include_symbols` and never emitted in
///   summary mode.
pub(crate) fn name_collisions_response(
    directory: &str,
    scope: Option<DiscoverScope>,
    overlaps: RoleOverlaps,
    page: ListPage,
    include_symbols: bool,
) -> Result<DiscoverResponse, McpError> {
    let include_symbols = include_symbols && !page.summary;
    let totals = serde_json::json!({
        "crate_count": overlaps.crate_count,
        "cross_crate_type_collisions": overlaps.cross_crate_type_collisions.len(),
        "module_shadows": overlaps.module_shadows.len(),
        "within_crate_type_duplicates": overlaps.within_crate_type_duplicates.len(),
        "common_fn_names": overlaps.common_fn_names.len(),
    });
    // One list: the finding rows, paged by the response `list_meta`. A cross-crate collision
    // row gives its locations (a candidate for each location only repeated them).
    let (rows_meta, paged_rows) = page_list(
        name_collision_rows(&overlaps, include_symbols, !page.summary),
        page,
    );
    let rows = serde_json::json!({
        "totals": totals,
        "findings": paged_rows,
    });
    Ok(rows_only_aggregate_response(
        "name_collisions",
        directory,
        scope,
        rows,
        rows_meta,
    ))
}

/// Build the `structural_summary(dead_pub_report)` response. Pure given the
/// merged report and prebuilt per-finding candidates. Shape rules (crate_edges
/// idiom):
/// - One row for each crate (a target and its `cfg(test)` copy are one), and
///   one finding for each item: the copy that the crate's own target compiles
///   decides whether the item is dead.
/// - Candidates: one per dead-pub finding (node-derived, carries file/span).
/// - `summary.rows` = `{ totals, crates }` with compact per-crate rows
///   `{crate, finding_count}` (plus `target_kind` and `role` when they are not
///   `lib` and `production`), paged by the shared offset/limit knobs
///   (`rows_meta`).
/// - `include_symbols` attaches a compact per-crate `findings` list
///   (`qualified_name`/`item_kind`/`declared_visibility` label, `role` when it
///   is not production, still no raw ids); never emitted in summary mode.
pub(crate) fn dead_pub_report_response(
    directory: &str,
    scope: Option<DiscoverScope>,
    report: &RoleDeadPub,
    candidates: Vec<DiscoverCandidate>,
    page: ListPage,
    include_symbols: bool,
) -> Result<DiscoverResponse, McpError> {
    // On-point slice 6b (report section 11, the remaining cuts): a crate row no longer lists its
    // findings (`include_symbols`): they are the rows of `candidates`, paged. The caller gives the
    // option a `not_applied` notice.
    let _ = include_symbols;
    let totals = serde_json::json!({
        "crate_count": report.crates.len(),
        "crates_with_findings": report
            .crates
            .iter()
            .filter(|krate| !krate.findings.is_empty())
            .count(),
        "finding_count": report
            .crates
            .iter()
            .map(|krate| krate.findings.len())
            .sum::<usize>(),
    });
    let compact_rows: Vec<serde_json::Value> = report
        .crates
        .iter()
        .map(|krate| {
            let mut row = serde_json::json!({
                "qualified_name": krate.krate.name,
                "finding_count": krate.findings.len(),
            });
            add_crate_labels(&mut row, &krate.krate);
            row
        })
        .collect();
    // The findings are the candidates, paged by the response `list_meta`. The crate rows are a
    // short summary of all crates (one row for each crate), so they are not paged: one list meta.
    let rows = serde_json::json!({
        "totals": totals,
        "crates": compact_rows,
    });
    Ok(structural_aggregate_response(
        "dead_pub_report",
        directory,
        scope,
        page,
        candidates,
        rows,
    ))
}

/// Add `target_kind` (when not `lib`) and `role` (when not `production`) to a crate row.
fn add_crate_labels(row: &mut serde_json::Value, krate: &RoleCrate) {
    if krate.target_kind != CrateTargetKind::Lib {
        row["target_kind"] = serde_json::json!(krate.target_kind);
    }
    if let Some(role) = role_label(krate.role) {
        row["role"] = serde_json::json!(role);
    }
}

/// Per-edge row for `summary.structural_aggregate.rows.edges` in
/// `structural_summary(crate_edges)`: the per-edge aggregate counts, plus the
/// bulky `symbols` list only under the `include_symbols` opt-in (and only when
/// `summary` is off).
///
/// The crates of a row are labeled so that rows never look alike:
/// `consumer_target_kind` always; `producer_target_kind` when it is not `lib`;
/// `consumer_role` when it is not production code; `consumer_package` (the
/// package directory) for a test, example, or bench consumer. `direct_cargo_dep`
/// is `true` for a direct `Cargo.toml` dependency and `false` for transitive
/// facade usage. `unknown_refs` counts the sites of unknown role, and
/// `refs_by_role` splits the sites when they have more than one role (with
/// `include_tests` or `include_examples`).
#[derive(Debug, Serialize)]
struct CrateEdgeRow<'a> {
    consumer: RoleNode,
    #[serde(skip_serializing_if = "Option::is_none")]
    consumer_role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    consumer_package: Option<&'a str>,
    producer: RoleNode,
    #[serde(skip_serializing_if = "Option::is_none")]
    producer_target_kind: Option<CrateTargetKind>,
    direct_cargo_dep: bool,
    unique_symbols: usize,
    total_refs_via_imports: usize,
    total_refs_via_usages: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    unknown_refs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refs_by_role: Option<&'a BTreeMap<CodeRole, usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbols: Option<Vec<EdgeSymbolRow<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbols_page: Option<WirePage>,
    /// The enum variants that the symbol list left out (on-point slice 5): a variant is reached
    /// through its enum, so it is listed only with `include_variants`.
    #[serde(skip_serializing_if = "Option::is_none")]
    variants_left_out: Option<usize>,
}

/// The most symbols that one `crate_edges` row lists with `include_symbols`: the symbols with the
/// most references come first, and `symbols_page` gives the count of the rest.
pub(crate) const EDGE_SYMBOL_LIMIT: usize = 20;

/// One symbol of a `crate_edges` row in native envelope-v2 shape: `qualified_name`, `item_kind` or
/// `node_kind` (never non-Cargo `target_kind`), and snake_case `binding_kind`.
#[derive(Debug, Serialize)]
struct EdgeSymbolRow<'a> {
    qualified_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    item_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reached_by: Option<&'static str>,
    import_count: usize,
    usage_count: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct EdgeSymbolPage {
    pub offset: usize,
    /// `None` returns all symbols from `offset` onward (`symbol_limit == Some(0)`).
    pub limit: Option<usize>,
    /// List enum variants as symbols (on-point slice 5; default false).
    pub include_variants: bool,
}

impl Default for EdgeSymbolPage {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: Some(EDGE_SYMBOL_LIMIT),
            include_variants: false,
        }
    }
}

impl EdgeSymbolPage {
    pub(crate) fn from_params(
        offset: Option<usize>,
        limit: Option<usize>,
        include_variants: Option<bool>,
    ) -> Self {
        Self {
            offset: offset.unwrap_or(0),
            limit: match limit {
                Some(0) => None,
                Some(n) => Some(n),
                None => Some(EDGE_SYMBOL_LIMIT),
            },
            include_variants: include_variants.unwrap_or(false),
        }
    }
}

/// Whether an edge symbol is an enum variant.
fn is_variant_symbol(symbol: &rmc_graph_query::model::EdgeSymbol) -> bool {
    symbol
        .target_kind
        .strip_prefix("Item.")
        .unwrap_or(&symbol.target_kind)
        == "EnumVariant"
}

fn edge_symbol_row(symbol: &rmc_graph_query::model::EdgeSymbol) -> EdgeSymbolRow<'_> {
    const GRAPH_NODE_KINDS: &[&str] = &[
        "Workspace",
        "Crate",
        "Module",
        "Item",
        "ExternalSymbol",
        "File",
    ];
    let raw = symbol.target_kind.as_str();
    let (node_kind, item_kind) = if let Some(item) = raw.strip_prefix("Item.") {
        (None, Some(snake_name(item)))
    } else if GRAPH_NODE_KINDS.contains(&raw) {
        (Some(snake_name(raw)), None)
    } else {
        (None, Some(snake_name(raw)))
    };
    EdgeSymbolRow {
        qualified_name: &symbol.target_qualified,
        node_kind,
        item_kind,
        binding_kind: symbol.binding_kind.as_deref().map(snake_name),
        reached_by: symbol
            .binding_kind
            .is_none()
            .then_some(if symbol.import_count == 0 {
                "path"
            } else {
                "unknown"
            }),
        import_count: symbol.import_count,
        usage_count: symbol.usage_count,
    }
}

/// Co-located sort order label for [`edge_symbol_rows`] (`symbols_page.order_by`).
pub const EDGE_SYMBOLS_ORDER_BY: &str = "refs_desc_then_qualified_name";

/// The symbols of one edge row, ranked by reference count (imports + uses) and sliced by
/// `symbol_page` (default top [`EDGE_SYMBOL_LIMIT`], or all symbols when `limit` is `None`).
/// Emits `symbols_page: WirePage` whenever the returned slice omits any symbols from the ranked list.
fn edge_symbol_rows(
    symbols: &[rmc_graph_query::model::EdgeSymbol],
    symbol_page: EdgeSymbolPage,
) -> (Vec<EdgeSymbolRow<'_>>, Option<WirePage>) {
    let mut ranked: Vec<&rmc_graph_query::model::EdgeSymbol> = symbols
        .iter()
        .filter(|symbol| symbol_page.include_variants || !is_variant_symbol(symbol))
        .collect();
    ranked.sort_by(|a, b| {
        (b.import_count + b.usage_count)
            .cmp(&(a.import_count + a.usage_count))
            .then_with(|| a.target_qualified.cmp(&b.target_qualified))
    });
    let total = ranked.len();
    let rows: Vec<EdgeSymbolRow<'_>> = match symbol_page.limit {
        Some(limit) => ranked
            .into_iter()
            .skip(symbol_page.offset)
            .take(limit)
            .map(edge_symbol_row)
            .collect(),
        None => ranked
            .into_iter()
            .skip(symbol_page.offset)
            .map(edge_symbol_row)
            .collect(),
    };
    let returned = rows.len();
    let has_more = symbol_page.offset.saturating_add(returned) < total;
    let symbols_page = (symbol_page.offset > 0 || has_more).then(|| {
        WirePage::from_cut_window(
            (symbol_page.offset > 0).then_some(symbol_page.offset),
            None,
            returned,
            Some(total),
            has_more,
            None,
            None,
        )
        .with_order_by(EDGE_SYMBOLS_ORDER_BY)
    });
    (rows, symbols_page)
}

fn crate_edge_weight(edge: &CrateEdge) -> usize {
    edge.total_refs_via_imports + edge.total_refs_via_usages
}

fn crate_edge_row(
    edge: &RoleEdge,
    include_symbols: bool,
    symbol_page: EdgeSymbolPage,
) -> CrateEdgeRow<'_> {
    let consumer = &edge.consumer;
    let labeled_package = matches!(
        consumer.target_kind,
        CrateTargetKind::Test | CrateTargetKind::Example | CrateTargetKind::Bench
    );
    let unknown = edge.unknown_refs();
    let (symbols, symbols_page) = if include_symbols {
        let (rows, page) = edge_symbol_rows(&edge.edge.symbols, symbol_page);
        (Some(rows), page)
    } else {
        (None, None)
    };
    let variants_left_out = (include_symbols && !symbol_page.include_variants)
        .then(|| {
            edge.edge
                .symbols
                .iter()
                .filter(|symbol| is_variant_symbol(symbol))
                .count()
        })
        .filter(|count| *count > 0);
    CrateEdgeRow {
        consumer: RoleNode::named(&edge.edge.consumer_crate)
            .with_target_kind(consumer.target_kind.as_str()),
        consumer_role: role_label(consumer.role),
        consumer_package: labeled_package
            .then_some(consumer.package_dir.as_deref())
            .flatten(),
        producer: RoleNode::named(&edge.edge.producer_crate),
        producer_target_kind: (edge.producer.target_kind != CrateTargetKind::Lib)
            .then_some(edge.producer.target_kind),
        direct_cargo_dep: edge.edge.direct_cargo_dep,
        unique_symbols: edge.edge.unique_symbols,
        total_refs_via_imports: edge.edge.total_refs_via_imports,
        total_refs_via_usages: edge.edge.total_refs_via_usages,
        unknown_refs: (unknown > 0).then_some(unknown),
        refs_by_role: (edge.refs_by_role.len() > 1).then_some(&edge.refs_by_role),
        symbols,
        symbols_page,
        variants_left_out,
    }
}

/// Build the full `structural_summary(crate_edges)` response from the role-aware
/// edge list. Pure given `edges`, so the shaping rules are unit-testable without a
/// snapshot.
///
/// Shape rules:
/// - One row for each consumer/producer crate pair (a target and its `cfg(test)`
///   copy are one crate), over the reference sites that the role filter admits;
///   each source site counts one time.
/// - Edges are ordered heaviest-first (total refs descending, then
///   consumer/producer name and target kind), so the first page holds the top edges.
/// - The edge rows are the only list: no candidate list. The response `list_meta`
///   pages `summary.rows.edges` with the shared offset/limit knobs.
/// - `summary.rows` is workspace `totals` plus the paged per-edge rows. The totals
///   are the sums of all rows. The reference sites that the role filter removed, and
///   the admitted sites of unknown role, are in the `role_filter` diagnostic only.
/// - PR-7 hard-cut: the bulky nested symbol list is opt-in via
///   `include_symbols`, on the edge row.
/// - `summary:true` wins over `include_symbols`, so no symbol list is emitted
///   anywhere in summary mode.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn crate_edges_response(
    directory: &str,
    scope: Option<DiscoverScope>,
    edges: RoleEdges,
    page: ListPage,
    include_symbols: bool,
) -> Result<DiscoverResponse, McpError> {
    crate_edges_response_with_symbol_page(
        directory,
        scope,
        edges,
        page,
        include_symbols,
        EdgeSymbolPage::default(),
    )
}

pub(crate) fn crate_edges_response_with_symbol_page(
    directory: &str,
    scope: Option<DiscoverScope>,
    edges: RoleEdges,
    page: ListPage,
    include_symbols: bool,
    symbol_page: EdgeSymbolPage,
) -> Result<DiscoverResponse, McpError> {
    crate_edges_response_from_refs(
        directory,
        scope,
        edges.edges.iter().collect(),
        page,
        include_symbols,
        symbol_page,
    )
}

fn crate_edges_response_from_refs(
    directory: &str,
    scope: Option<DiscoverScope>,
    mut edges: Vec<&RoleEdge>,
    page: ListPage,
    include_symbols: bool,
    symbol_page: EdgeSymbolPage,
) -> Result<DiscoverResponse, McpError> {
    let include_symbols = include_symbols && !page.summary;
    edges.sort_by(|a, b| {
        crate_edge_weight(&b.edge)
            .cmp(&crate_edge_weight(&a.edge))
            .then_with(|| a.edge.consumer_crate.cmp(&b.edge.consumer_crate))
            .then_with(|| a.edge.producer_crate.cmp(&b.edge.producer_crate))
            .then_with(|| a.consumer.target_kind.cmp(&b.consumer.target_kind))
            .then_with(|| a.producer.target_kind.cmp(&b.producer.target_kind))
    });
    let totals = serde_json::json!({
        "edge_count": edges.len(),
        "unique_symbols": edges.iter().map(|edge| edge.edge.unique_symbols).sum::<usize>(),
        "refs_via_imports": edges.iter().map(|edge| edge.edge.total_refs_via_imports).sum::<usize>(),
        "refs_via_usages": edges.iter().map(|edge| edge.edge.total_refs_via_usages).sum::<usize>(),
    });
    let edge_rows: Vec<CrateEdgeRow<'_>> = edges
        .iter()
        .map(|edge| crate_edge_row(edge, include_symbols, symbol_page))
        .collect();
    let (rows_meta, paged_rows) = page_list(edge_rows, page);
    let rows = serde_json::json!({
        "totals": totals,
        "edges": serde_json::to_value(paged_rows).map_err(serialize_error)?,
    });
    Ok(rows_only_aggregate_response(
        "crate_edges",
        directory,
        scope,
        rows,
        rows_meta,
    ))
}

#[cfg(test)]
#[path = "../tests/discover_workspace_summary_tests.rs"]
mod tests;
