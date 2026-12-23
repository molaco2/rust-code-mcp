// rmc-boundary: test-tooling
//! `observe(follow_trail)`, `build_codemap`, and the 50-call sustained leak probe.

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::fixtures::WorkspaceFixtures;
use crate::proc_metrics::{
    CaseReport, LeakCheckpoint, LeakReport, SlaTier, TokenGuard, linear_rss_slope_mib,
};
use crate::stdio_client::{CaseSpec, ProfiledServer};

/// Execute all `observe(follow_trail)` hyperedge kinds, detail tiers, chaining, and cursor paging.
pub fn run_follow_trail_cases(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_iters: usize,
) -> Result<Vec<CaseReport>> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(90);
    let mut reports = Vec::new();

    let specs: Vec<(&str, Value, SlaTier, TokenGuard)> = vec![
        (
            "observe.follow_trail.re_export_chain",
            json!({
                "qualified_name": fx.sample_mod_qname,
                "steps": [{ "step": "follow_trail", "kind": "re_export_chain" }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "observe.follow_trail.callers",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "steps": [{ "step": "follow_trail", "kind": "callers" }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "observe.follow_trail.callees",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "steps": [{ "step": "follow_trail", "kind": "callees" }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "observe.follow_trail.references",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "steps": [{ "step": "follow_trail", "kind": "references" }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "observe.follow_trail.references_grouped",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "steps": [{
                    "step": "follow_trail",
                    "kind": "references",
                    "group_by_module": true
                }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "observe.follow_trail.importers",
            json!({
                "qualified_name": fx.sample_mod_qname,
                "steps": [{ "step": "follow_trail", "kind": "importers" }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "observe.follow_trail.dependencies_overview",
            json!({
                "qualified_name": fx.sample_mod_qname,
                "detail": "overview",
                "trail_limit": 8,
                "steps": [{ "step": "follow_trail", "kind": "dependencies" }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "observe.follow_trail.dependencies_inspect",
            json!({
                "qualified_name": fx.sample_mod_qname,
                "detail": "inspect",
                "include_exports": true,
                "include_siblings": true,
                "neighbor_limit": 12,
                "steps": [{ "step": "follow_trail", "kind": "dependencies" }]
            }),
            SlaTier::Tier1Point,
            TokenGuard::OptInLarge,
        ),
        (
            "observe.follow_trail.dependencies_debug",
            json!({
                "qualified_name": fx.sample_mod_qname,
                "detail": "debug",
                "budget": 100_000,
                "steps": [{ "step": "follow_trail", "kind": "dependencies" }]
            }),
            SlaTier::Tier2Scan,
            TokenGuard::OptInLarge,
        ),
        (
            "observe.follow_trail.multistep_chain",
            json!({
                "qualified_name": fx.sample_mod_qname,
                "steps": [
                    { "step": "goto", "qualified_name": fx.sample_fn_qname },
                    { "step": "follow_trail", "kind": "callers" }
                ]
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
    ];

    for (id, params, sla, guard) in specs {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "observe",
            arguments: json!({
                "workspace": ws,
                "request": { "lens": "follow_trail", "params": params }
            }),
            sla_tier: sla,
            token_guard: guard,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    let (paged_rep, paged_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "observe.follow_trail.paged_deps",
        tool: "observe",
        arguments: json!({
            "workspace": ws,
            "request": {
                "lens": "follow_trail",
                "params": {
                    "qualified_name": fx.sample_mod_qname,
                    "steps": [{ "step": "follow_trail", "kind": "dependencies" }],
                    "offset": 0,
                    "limit": 2
                }
            }
        }),
        sla_tier: SlaTier::Tier1Point,
        token_guard: TokenGuard::LeanDefault,
        warm_iters,
        timeout,
        note: None,
    })?;
    reports.push(paged_rep);

    if let Some(cursor) = paged_payload
        .as_ref()
        .and_then(|v| v.pointer("/page/next_cursor"))
        .and_then(Value::as_str)
    {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: "observe.follow_trail.cursor",
            tool: "observe",
            arguments: json!({
                "workspace": ws,
                "request": { "lens": "follow_trail", "params": { "cursor": cursor } }
            }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::LeanDefault,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    Ok(reports)
}

/// Execute all `build_codemap` (12 options, 4 formats) benchmark cases.
pub fn run_codemap_cases(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_iters: usize,
) -> Result<Vec<CaseReport>> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(120);

    let specs: Vec<(&str, Value, TokenGuard)> = vec![
        (
            "build_codemap.prompt_json_no_rerank",
            json!({
                "workspace": ws,
                "task_prompt": fx.seeded_query,
                "format": "json",
                "embedding_policy": "no_rerank",
                "depth": 1,
                "max_nodes": 25,
                "include_snippets": false,
                "include_tests": false
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "build_codemap.prompt_mermaid",
            json!({
                "workspace": ws,
                "task_prompt": fx.seeded_query,
                "format": "mermaid",
                "embedding_policy": "no_rerank",
                "depth": 1,
                "max_nodes": 25
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "build_codemap.prompt_outline_snippets",
            json!({
                "workspace": ws,
                "task_prompt": fx.seeded_query,
                "format": "outline",
                "embedding_policy": "no_rerank",
                "depth": 1,
                "max_nodes": 25,
                "include_snippets": true
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "build_codemap.prompt_all_deep_80",
            json!({
                "workspace": ws,
                "task_prompt": fx.seeded_query,
                "format": "all",
                "embedding_policy": "no_rerank",
                "depth": 3,
                "max_nodes": 80,
                "include_snippets": true,
                "include_tests": true,
                "max_incoming_per_node": 8
            }),
            TokenGuard::OptInLarge,
        ),
        (
            "build_codemap.seeds_depth0_10",
            json!({
                "workspace": ws,
                "seed_qualified_names": [fx.sample_fn_qname],
                "format": "json",
                "depth": 0,
                "max_nodes": 10
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "build_codemap.seeds_depth2_25",
            json!({
                "workspace": ws,
                "seed_qualified_names": [fx.sample_fn_qname],
                "format": "outline",
                "depth": 2,
                "max_nodes": 25,
                "max_incoming_per_node": 4
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "build_codemap.cached_only",
            json!({
                "workspace": ws,
                "task_prompt": fx.seeded_query,
                "format": "outline",
                "embedding_policy": "cached_only",
                "embedding_profile": fx.embedding_profile,
                "depth": 1,
                "max_nodes": 25
            }),
            TokenGuard::LeanDefault,
        ),
    ];

    let mut reports = Vec::with_capacity(specs.len());
    for (id, args, guard) in specs {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "build_codemap",
            arguments: args,
            sla_tier: SlaTier::Tier2Scan,
            token_guard: guard,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }
    Ok(reports)
}

/// Run the 50-call sustained mixed-tool memory leak probe across all 4 tools.
pub fn run_leak_probe(
    server: &mut ProfiledServer,
    fx: &WorkspaceFixtures,
    total_calls: usize,
) -> Result<LeakReport> {
    if total_calls < 20 {
        bail!("leak probe requires >= 20 calls (got {total_calls})");
    }
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(90);

    let rotation: Vec<(&str, &str, Value)> = vec![
        (
            "workspace.files",
            "workspace",
            json!({ "workspace": ws, "action": "files", "extensions": ["rs"], "limit": 50 }),
        ),
        (
            "workspace.read",
            "workspace",
            json!({ "workspace": ws, "action": "read", "path": fx.sample_file }),
        ),
        (
            "workspace.search",
            "workspace",
            json!({ "workspace": ws, "action": "search", "query": "pub fn ", "limit": 25 }),
        ),
        (
            "discover.lookup",
            "discover",
            json!({
                "workspace": ws,
                "request": { "mode": "lookup", "params": { "name": fx.sample_fn_qname } }
            }),
        ),
        (
            "discover.by_content",
            "discover",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_content",
                    "params": { "kind": "text", "query": fx.sample_search_query }
                }
            }),
        ),
        (
            "discover.crate_metrics",
            "discover",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural_summary",
                    "params": { "role": "crate_metrics" }
                }
            }),
        ),
        (
            "observe.goto",
            "observe",
            json!({
                "workspace": ws,
                "request": { "lens": "goto", "params": { "qualified_name": fx.sample_fn_qname } }
            }),
        ),
        (
            "observe.show_body",
            "observe",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "show_body",
                    "params": { "qualified_name": fx.sample_fn_qname }
                }
            }),
        ),
        (
            "observe.show_callers",
            "observe",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "show_callers",
                    "params": { "qualified_name": fx.sample_fn_qname, "depth": 1 }
                }
            }),
        ),
        (
            "build_codemap.outline",
            "build_codemap",
            json!({
                "workspace": ws,
                "task_prompt": fx.seeded_query,
                "format": "outline",
                "embedding_policy": "no_rerank",
                "depth": 1,
                "max_nodes": 20
            }),
        ),
    ];

    let mut checkpoints = Vec::new();
    let mut post_warmup_points = Vec::new();
    let mut rpc_failures = 0_usize;
    let mut stale_answer_count = 0_usize;
    let mut diagnostic_kinds = Vec::new();
    let mut rss_at_10_kib = 0_u64;
    let mut rss_at_end_kib = 0_u64;
    let mut peak_hwm_kib = 0_u64;

    for idx in 1..=total_calls {
        let (label, tool, args) = &rotation[(idx - 1) % rotation.len()];
        let outcome = server.call_tool(tool, args.clone(), timeout)?;
        if !outcome.rpc_ok {
            rpc_failures += 1;
        }
        if outcome
            .diagnostic_kinds
            .iter()
            .any(|kind| kind == "stale_answer")
        {
            stale_answer_count += 1;
        }
        for kind in &outcome.diagnostic_kinds {
            if !diagnostic_kinds.contains(kind) {
                diagnostic_kinds.push(kind.clone());
            }
        }
        let rss = outcome.post.vm_rss_kib;
        peak_hwm_kib = peak_hwm_kib.max(outcome.post.vm_hwm_kib);
        if idx >= 10 {
            post_warmup_points.push((idx, rss));
        }
        if idx == 10 {
            rss_at_10_kib = rss;
        }
        if idx == total_calls {
            rss_at_end_kib = rss;
        }
        if idx == 1 || idx % 10 == 0 || idx == total_calls {
            checkpoints.push(LeakCheckpoint {
                call_index: idx,
                case_label: (*label).to_owned(),
                vm_rss_kib: rss,
                vm_hwm_kib: outcome.post.vm_hwm_kib,
                pss_kib: outcome.post.pss_kib,
                rss_anon_kib: outcome.post.rss_anon_kib,
            });
        }
    }

    let slope = linear_rss_slope_mib(&post_warmup_points);
    let delta_10_to_50_mib = (rss_at_end_kib as f64 - rss_at_10_kib as f64) / 1024.0;
    let peak_hwm_mib = peak_hwm_kib as f64 / 1024.0;

    Ok(LeakReport {
        total_calls,
        rpc_failures,
        stale_answer_count,
        diagnostic_kinds,
        checkpoints,
        slope_mib_per_call: (slope * 1000.0).round() / 1000.0,
        delta_10_to_50_mib: (delta_10_to_50_mib * 100.0).round() / 100.0,
        peak_hwm_mib: (peak_hwm_mib * 100.0).round() / 100.0,
        passed: rpc_failures == 0 && stale_answer_count == 0 && slope <= 0.5,
    })
}
