//! Syntax audits and sound candidate mapping for their findings.

use super::response::{list_meta_with_total, response_with_candidates};
use super::structural::{
    admitted_compilation_ids, scan_role_filter_diagnostic, structural_role_filter,
};
use super::{
    DiscoverCandidate, DiscoverDiagnostic, DiscoverMatch, DiscoverResponse, DiscoverSummary,
    DiscoverTarget, DiscoverTimings, MatchSource, ScoreKind, StructuralAggregate,
};
use crate::params::{StructuralParams, StructuralRole};
use crate::response::{ListMeta, ListPage, page_list};
use crate::response_shape::SHORT_ID_HEX_LEN;
use rmc_graph_audits::{
    ChannelCapacityAuditOptions, FnBodyAuditOptions, GraphAuditError, run_channel_capacity_audit,
    run_fn_body_audit,
};
use rmc_graph_model::{Node, NodeId};
use rmc_graph_query::model::{
    ChannelCapacityFinding, FnBodyAuditFinding, UnsafeAuditFinding, UnsafeKind,
};
use rmc_graph_store::OpenedSnapshot;
use rmcp::ErrorData as McpError;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

pub(crate) async fn structural_unsafe(
    directory: &str,
    dir_path: &Path,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    // Output-9 step 5: `unsafe` follows the role rule of every mode: production code by default,
    // test code with `include_tests`, examples and benches with `include_examples`. A test,
    // example, or bench kind in `target_kinds` turns on that role (`role_filter_implied`); a
    // `false` flag with such a kind is a request error.
    let explicit_include_tests = params
        .include_tests
        .or_else(|| params.skip_tests.map(|skip| !skip));
    let (filter, implied_diagnostic) = super::workspace_summary::implied_role_filter(
        "structural",
        "target_kinds",
        params.target_kinds.as_deref().unwrap_or(&[]),
        explicit_include_tests,
        params.include_examples,
    )?;
    let admitted = admitted_compilation_ids(snap, filter)?;
    let role_filter = scan_role_filter_diagnostic(
        snap,
        params
            .scope
            .as_ref()
            .and_then(|scope| scope.crate_name.as_deref()),
        filter,
        &admitted,
        StructuralRole::Unsafe,
    )?;
    let scope = params.scope;
    let crate_name = scope.as_ref().and_then(|s| s.crate_name.clone());
    let source_scope = params.source_scope.unwrap_or_default();
    let allowed_kinds = crate::audits::normalize_target_kinds(&params.target_kinds);
    let audit_started = Instant::now();
    let snapshot = snap.clone();
    let output = tokio::task::spawn_blocking(move || {
        rmc_graph_audits::run_unsafe_audit_with(
            &snapshot,
            rmc_graph_audits::UnsafeAuditOptions {
                crate_name,
                skip_test_fns: !filter.include_tests,
                compilations: Some(admitted),
            },
        )
    })
    .await
    .map_err(audit_join_error)?
    .map_err(audit_error("unsafe_audit"))?;
    let audit_ms = audit_started.elapsed().as_millis() as u64;
    let findings = crate::audits::filter_unsafe_findings(
        output.findings,
        allowed_kinds.as_ref(),
        source_scope,
    );
    let uncertainties = crate::audits::filter_uncertainties(output.uncertainties, source_scope);
    let total = findings.len();
    let uncertainty_count = uncertainties.len();
    let uncertainties_by_reason = crate::audits::count_uncertainties_by_reason(&uncertainties);
    let totals_by_target_kind = crate::audits::count_findings_by_target_kind(&findings);
    let (list_meta, findings) = if page.summary {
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
        page_list(findings, page)
    };
    let candidates = findings
        .into_iter()
        .enumerate()
        .map(|(idx, finding)| unsafe_finding_candidate(snap, finding, page.offset + idx + 1))
        .collect();
    let mut response = response_with_candidates(
        "structural",
        directory,
        scope,
        list_meta_with_total(list_meta, total)
            .with_order_by(rmc_graph_audits::unsafe_blocks::ORDER_BY),
        candidates,
        audit_diagnostics(StructuralRole::Unsafe, uncertainty_count),
    );
    response.diagnostics.extend(implied_diagnostic);
    response.diagnostics.extend(role_filter);
    // Compact honesty: grouped counts only — never serialize the full uncertainty vector.
    response.summary = Some(DiscoverSummary {
        workspace_overview: None,
        clusters: None,
        structural_aggregate: Some(StructuralAggregate {
            role: "unsafe".to_string(),
            rows: serde_json::json!({
                "finding_total": total,
                "uncertainty_total": uncertainty_count,
                "uncertainties_by_reason": uncertainties_by_reason,
                "totals_by_target_kind": totals_by_target_kind,
            }),
            rows_meta: None,
        }),
        mode_metadata: None,
        coverage: None,
    });
    let _ = dir_path;
    set_syntax_audit_timing(&mut response, audit_ms);
    Ok(response)
}

pub(crate) async fn structural_unbounded_channel(
    directory: &str,
    dir_path: &Path,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let (admitted, role_filter) = scan_compilations(snap, &params)?;
    let skip_test_fns = !params.include_tests();
    let include_bounded = params.include_bounded.unwrap_or(false);
    let scope = params.scope;
    let crate_name = scope.as_ref().and_then(|scope| scope.crate_name.clone());
    let audit_started = Instant::now();
    let directory_path = dir_path.to_path_buf();
    let snapshot = snap.clone();
    let mut output = tokio::task::spawn_blocking(move || {
        run_channel_capacity_audit(
            &directory_path,
            &snapshot,
            ChannelCapacityAuditOptions {
                crate_name,
                skip_test_fns,
                compilations: Some(admitted),
            },
        )
    })
    .await
    .map_err(audit_join_error)?
    .map_err(audit_error("channel_capacity_audit"))?;
    if !include_bounded {
        output.findings.retain(|finding| !finding.bounded);
    }
    let audit_ms = audit_started.elapsed().as_millis() as u64;
    let total = output.findings.len();
    let uncertainty_count = output.uncertainties.len();
    let (list_meta, findings) = page_list(output.findings, page);
    let candidates = findings
        .into_iter()
        .enumerate()
        .map(|(idx, finding)| channel_finding_candidate(snap, finding, page.offset + idx + 1))
        .collect();
    let mut response = response_with_candidates(
        "structural",
        directory,
        scope,
        list_meta_with_total(list_meta, total).with_order_by(rmc_graph_audits::channel::ORDER_BY),
        candidates,
        audit_diagnostics(StructuralRole::UnboundedChannel, uncertainty_count),
    );
    response.diagnostics.extend(role_filter);
    set_syntax_audit_timing(&mut response, audit_ms);
    Ok(response)
}

/// The compilations that a source-scan role reads (the role filter of the request), and the
/// `role_filter` diagnostic of the source files that the scan skips.
fn scan_compilations(
    snap: &OpenedSnapshot,
    params: &StructuralParams,
) -> Result<(BTreeSet<NodeId>, Option<DiscoverDiagnostic>), McpError> {
    let filter = structural_role_filter(params);
    let admitted = admitted_compilation_ids(snap, filter)?;
    let crate_name = params
        .scope
        .as_ref()
        .and_then(|scope| scope.crate_name.as_deref());
    let role_filter =
        scan_role_filter_diagnostic(snap, crate_name, filter, &admitted, params.role)?;
    Ok((admitted, role_filter))
}

pub(crate) async fn structural_function_body_pattern(
    directory: &str,
    dir_path: &Path,
    snap: &OpenedSnapshot,
    params: StructuralParams,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let (admitted, role_filter) = scan_compilations(snap, &params)?;
    let skip_test_fns = !params.include_tests();
    let scope = params.scope;
    let crate_name = scope.as_ref().and_then(|scope| scope.crate_name.clone());
    let patterns = params.patterns.map(|patterns| {
        patterns
            .into_iter()
            .map(|pattern| pattern.as_str().to_string())
            .collect()
    });
    let audit_started = Instant::now();
    let directory_path = dir_path.to_path_buf();
    let snapshot = snap.clone();
    let output = tokio::task::spawn_blocking(move || {
        run_fn_body_audit(
            &directory_path,
            &snapshot,
            FnBodyAuditOptions {
                crate_name,
                patterns,
                skip_test_fns,
                compilations: Some(admitted),
            },
        )
    })
    .await
    .map_err(audit_join_error)?
    .map_err(audit_error("fn_body_audit"))?;
    let audit_ms = audit_started.elapsed().as_millis() as u64;
    let total = output.findings.len();
    let uncertainty_count = output.uncertainties.len();
    let patterns_used = output.patterns_used.clone();
    let (list_meta, findings) = page_list(output.findings, page);
    let candidates = findings
        .into_iter()
        .enumerate()
        .map(|(idx, finding)| {
            fn_body_finding_candidate(snap, finding, page.offset + idx + 1, page.summary)
        })
        .collect();
    let mut response = response_with_candidates(
        "structural",
        directory,
        scope,
        list_meta_with_total(list_meta, total).with_order_by(rmc_graph_audits::fn_body::ORDER_BY),
        candidates,
        audit_diagnostics(StructuralRole::FunctionBodyPattern, uncertainty_count),
    );
    response.diagnostics.extend(role_filter);
    response.summary = Some(fn_body_summary(patterns_used));
    set_syntax_audit_timing(&mut response, audit_ms);
    Ok(response)
}

fn audit_join_error(error: tokio::task::JoinError) -> McpError {
    McpError::internal_error(
        format!("spawn_blocking join error: {error}"),
        Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
    )
}

pub(crate) fn audit_error(label: &'static str) -> impl FnOnce(anyhow::Error) -> McpError {
    move |error| {
        let message = format!("{error:#}");
        if error.downcast_ref::<GraphAuditError>().is_some() {
            McpError::invalid_params(
                message,
                Some(serde_json::json!({
                    "kind": "invalid_value",
                    "field": "request.params",
                })),
            )
        } else {
            McpError::internal_error(
                format!("{label}: {message}"),
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            )
        }
    }
}

/// The diagnostics of a source-scan role. On-point slice 6b (report section 11, fixed prose): the
/// `cost_note` that said how the scan reads the code (the persisted sources, with `syn`) is gone;
/// `tool_schema(name="discover")` says it, the scan time is `timings.syntax_audit_ms`, and the
/// finding count is `page.total`.
fn audit_diagnostics(_role: StructuralRole, uncertainty_count: usize) -> Vec<DiscoverDiagnostic> {
    let mut diagnostics = Vec::new();
    if uncertainty_count > 0 {
        diagnostics.push(DiscoverDiagnostic::PartialCoverage {
            mode: "structural".to_string(),
            reason: format!(
                "{uncertainty_count} audit regions have syntax or semantic uncertainty; include_coverage=true shows the affected items"
            ),
        });
    }
    diagnostics
}

fn set_syntax_audit_timing(response: &mut DiscoverResponse, syntax_audit_ms: u64) {
    response.timings = Some(DiscoverTimings {
        total_ms: 0,
        syntax_audit_ms: Some(syntax_audit_ms),
    });
}

fn unsafe_finding_candidate(
    snap: &OpenedSnapshot,
    finding: UnsafeAuditFinding,
    rank: usize,
) -> DiscoverCandidate {
    let target_node = sound_syntax_target_node(
        snap,
        finding.enclosing_function.as_deref(),
        &finding.file,
        finding.span,
    );
    let enclosing_function = finding.enclosing_function_name.as_ref().map(|name| {
        let mut node = rmc_tools_common::wire_shape::RoleNode::named(name.clone());
        if let Some(id) = short_node_id(finding.enclosing_function.as_deref()) {
            node = node.with_id(id);
        }
        node
    });
    let kind_label = match finding.kind {
        UnsafeKind::Block => "unsafe block",
        UnsafeKind::Function => "unsafe function",
        UnsafeKind::Trait => "unsafe trait",
        UnsafeKind::Impl => "unsafe impl",
    };
    let details = serde_json::json!({
        "role": "unsafe",
        "kind": finding.kind,
        "line_count": finding.line_count,
        "has_safety_comment": finding.has_safety_comment,
        "enclosing_function": enclosing_function,
        "target_kind": finding.target_kind,
        // Output-9 step 5: `unsafe` syntax in a macro output: the row is the macro call site,
        // and this names the stored expansion that holds the syntax.
        "macro_output": finding.macro_output,
    });
    candidate_from_syntax_finding(
        finding.enclosing_function_name,
        target_node.as_ref().map(|(id, node)| (*id, node)),
        kind_label,
        finding.file,
        finding.span,
        rank,
        Some(details),
    )
}

fn channel_finding_candidate(
    snap: &OpenedSnapshot,
    finding: ChannelCapacityFinding,
    rank: usize,
) -> DiscoverCandidate {
    let target_node = sound_syntax_target_node(
        snap,
        finding.enclosing_function.as_deref(),
        &finding.file,
        finding.span,
    );
    let enclosing_function = finding.enclosing_function_name.as_ref().map(|name| {
        let mut node = rmc_tools_common::wire_shape::RoleNode::named(name.clone());
        if let Some(id) = short_node_id(finding.enclosing_function.as_deref()) {
            node = node.with_id(id);
        }
        node
    });
    let details = serde_json::json!({
        "role": "unbounded_channel",
        "crate_name": finding.crate_name,
        "channel_kind": finding.kind,
        "bounded": finding.bounded,
        "capacity": finding.capacity,
        "enclosing_function": enclosing_function,
    });
    let fallback_display = if finding.bounded {
        "bounded channel"
    } else {
        "unbounded channel"
    };
    candidate_from_syntax_finding(
        finding.enclosing_function_name,
        target_node.as_ref().map(|(id, node)| (*id, node)),
        fallback_display,
        finding.file,
        finding.span,
        rank,
        Some(details),
    )
}

fn fn_body_finding_candidate(
    snap: &OpenedSnapshot,
    finding: FnBodyAuditFinding,
    rank: usize,
    summary: bool,
) -> DiscoverCandidate {
    let target_node =
        sound_syntax_target_node(snap, finding.target.as_deref(), &finding.file, finding.span);
    let details = if summary {
        serde_json::json!({
            "role": "function_body_pattern",
            "node_id": short_node_id(finding.target.as_deref()),
            "pattern": finding.pattern,
        })
    } else {
        // On-point output format: the matched source lines are a list, one line per string,
        // so the indented JSON shows them as lines (a JSON string would show `\n` escapes).
        let context: Vec<&str> = finding.context.lines().collect();
        serde_json::json!({
            "role": "function_body_pattern",
            "node_id": short_node_id(finding.target.as_deref()),
            "pattern": finding.pattern,
            "context": context,
        })
    };
    candidate_from_syntax_finding(
        finding.qualified_name,
        target_node.as_ref().map(|(id, node)| (*id, node)),
        "function body pattern",
        finding.file,
        finding.span,
        rank,
        Some(details),
    )
}

pub(crate) fn candidate_from_syntax_finding(
    qualified_name: Option<String>,
    target_node: Option<(NodeId, &Node)>,
    fallback_display: &'static str,
    file: String,
    span: (u32, u32),
    rank: usize,
    details: Option<serde_json::Value>,
) -> DiscoverCandidate {
    let resolved_qualified_name = qualified_name.as_ref().filter(|_| target_node.is_some());
    let target = if let Some(qualified_name) = resolved_qualified_name {
        DiscoverTarget {
            qualified_name: Some(qualified_name.clone()),
            file: None,
            byte_start: None,
            byte_end: None,
        }
    } else {
        DiscoverTarget {
            qualified_name: None,
            file: Some(file.clone()),
            byte_start: Some(span.0),
            byte_end: Some(span.1),
        }
    };
    DiscoverCandidate {
        declaration_node_id: target_node.map(|(id, _)| id),
        target,
        display_name: qualified_name
            .as_ref()
            .and_then(|qualified_name| qualified_name.rsplit("::").next().map(ToString::to_string))
            .or_else(|| Some(fallback_display.to_string())),
        kind: target_node.map(|(_, node)| node.kind),
        item_kind: target_node.and_then(|(_, node)| node.item_kind),
        target_kind: None,
        qualified_name: resolved_qualified_name.cloned(),
        file: Some(file),
        line_start: None,
        line_end: None,
        span: Some(span),
        visibility: None,
        signature: None,
        doc: None,
        module_file: None,
        semantic_facts: None,
        details,
        match_info: DiscoverMatch {
            source: MatchSource::Structural,
            score: Some(1.0),
            raw_score: None,
            strength: None,
            rank,
            fused_from: Vec::new(),
            score_kind: ScoreKind::Boolean,
            source_shown: false,
        },
        preview: None,
    }
}

pub(crate) fn sound_syntax_target_node(
    snap: &OpenedSnapshot,
    target_node_id: Option<&str>,
    file: &str,
    span: (u32, u32),
) -> Option<(NodeId, Node)> {
    let node_id = target_node_id.and_then(parse_node_id_hex)?;
    let rtxn = snap.read_txn().ok()?;
    let node = snap.node(&rtxn, node_id).ok()??;
    (node.file.as_deref() == Some(file)
        && matches!(node.span, Some((start, end)) if start <= span.0 && end >= span.1))
    .then_some((node_id, node))
}

#[cfg(test)]
pub(crate) fn syntax_resolved_target_is_sound(
    snap: &OpenedSnapshot,
    target_node_id: Option<&str>,
    file: &str,
    span: (u32, u32),
) -> bool {
    sound_syntax_target_node(snap, target_node_id, file, span).is_some()
}

pub(crate) fn parse_node_id_hex(hex: &str) -> Option<NodeId> {
    rmc_graph_model::NodeIdPrefix::parse(hex).ok()?.full()
}

/// The short form of an audit's 64-char node-id hex: the first [`SHORT_ID_HEX_LEN`] digits. A
/// `discover` or `observe` target accepts it as `target.node_id` when it is unique.
pub(crate) fn short_node_id(hex: Option<&str>) -> Option<String> {
    hex.filter(|hex| hex.len() >= SHORT_ID_HEX_LEN)
        .map(|hex| hex[..SHORT_ID_HEX_LEN].to_string())
}

fn fn_body_summary(patterns_used: Vec<String>) -> DiscoverSummary {
    DiscoverSummary {
        workspace_overview: None,
        clusters: None,
        structural_aggregate: None,
        // The patterns that the scan used (the defaults when the request gave none). The role
        // only echoed the request (on-point slice 1, proposal 7.1.5).
        mode_metadata: Some(serde_json::json!({
            "patterns_used": patterns_used,
        })),
        coverage: None,
    }
}

#[cfg(test)]
#[path = "../tests/discover_syntax_audits_tests.rs"]
mod tests;
