// rmc-boundary: test-tooling
//! `observe` core lenses: `goto`, `zoom`, `show_body`, and `show_callers`.

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::fixtures::WorkspaceFixtures;
use crate::proc_metrics::{CaseReport, SlaTier, TokenGuard};
use crate::stdio_client::{CaseSpec, ProfiledServer};

/// Run `goto`, `zoom`, `show_body`, and `show_callers` benchmarks.
pub fn run_observe_core_cases(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_iters: usize,
) -> Result<Vec<CaseReport>> {
    let mut reports = Vec::new();
    run_goto_and_zoom(server, tier, fx, warm_iters, &mut reports)?;
    run_show_body_and_callers(server, tier, fx, warm_iters, &mut reports)?;
    Ok(reports)
}

fn run_goto_and_zoom(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_iters: usize,
    reports: &mut Vec<CaseReport>,
) -> Result<()> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(90);

    let goto_specs: Vec<(&str, Value, TokenGuard)> = vec![
        (
            "observe.goto.default_item",
            json!({
                "workspace": ws,
                "request": { "lens": "goto", "params": { "qualified_name": fx.sample_fn_qname } }
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "observe.goto.exports_all",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "qualified_name": fx.sample_mod_qname,
                        "exports_kind": "all",
                        "include_exports": true,
                        "exports_limit": 15
                    }
                }
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "observe.goto.exports_pub_use",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "qualified_name": fx.sample_mod_qname,
                        "exports_kind": "pub_use"
                    }
                }
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "observe.goto.exports_reexports_consumer",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "qualified_name": fx.sample_mod_qname,
                        "exports_kind": "reexports",
                        "exports_consumer": fx.primary_crate
                    }
                }
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "observe.goto.no_exports_overview",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "qualified_name": fx.sample_mod_qname,
                        "include_exports": false,
                        "detail": "overview",
                        "ids": "short"
                    }
                }
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "observe.goto.debug_budget",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "qualified_name": fx.sample_fn_qname,
                        "detail": "debug",
                        "debug": true,
                        "budget": 50_000
                    }
                }
            }),
            TokenGuard::OptInLarge,
        ),
        (
            "observe.goto.by_file_span",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "file": fx.sample_fn_file,
                        "line_start": fx.sample_fn_line_start,
                        "line_end": fx.sample_fn_line_end,
                        "byte_start": fx.sample_fn_byte_start,
                        "byte_end": fx.sample_fn_byte_end
                    }
                }
            }),
            TokenGuard::LeanDefault,
        ),
        (
            "observe.goto.by_node_id",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "node_id": fx.sample_fn_node_id,
                        "allow_stale_snapshot": true
                    }
                }
            }),
            TokenGuard::LeanDefault,
        ),
    ];

    for (id, args, guard) in goto_specs {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "observe",
            arguments: args,
            sla_tier: SlaTier::Tier1Point,
            token_guard: guard,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    let (mp_rep, mp_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "observe.goto.inspect_map_pane",
        tool: "observe",
        arguments: json!({
            "workspace": ws,
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": fx.sample_fn_qname,
                    "detail": "inspect",
                    "include_map_pane": true,
                    "include_target_kinds": ["lib", "bin"],
                    "include_coverage": true,
                    "ids": "full"
                }
            }
        }),
        sla_tier: SlaTier::Tier1Point,
        token_guard: TokenGuard::OptInLarge,
        warm_iters,
        timeout,
        note: None,
    })?;
    reports.push(mp_rep);

    if let Some(key) = mp_payload
        .as_ref()
        .and_then(|v| v.pointer("/data/map_pane/key"))
        .and_then(Value::as_str)
    {
        let (reuse_rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: "observe.goto.known_map_pane_key",
            tool: "observe",
            arguments: json!({
                "workspace": ws,
                "request": {
                    "lens": "goto",
                    "params": {
                        "qualified_name": fx.sample_fn_qname,
                        "detail": "inspect",
                        "include_map_pane": true,
                        "known_map_pane_key": key
                    }
                }
            }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::OptInLarge,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(reuse_rep);
    }

    for (id, qname, direction, body_limit) in [
        ("observe.zoom.in", &fx.sample_fn_qname, "in", Some(40_u32)),
        ("observe.zoom.in_module", &fx.sample_mod_qname, "in", None),
        ("observe.zoom.out", &fx.sample_fn_qname, "out", None),
    ] {
        let mut params = json!({
            "qualified_name": qname,
            "direction": direction
        });
        if let Some(limit) = body_limit {
            params["body_line_limit"] = json!(limit);
        }
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "observe",
            arguments: json!({ "workspace": ws, "request": { "lens": "zoom", "params": params } }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::LeanDefault,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    Ok(())
}

fn run_show_body_and_callers(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_iters: usize,
    reports: &mut Vec<CaseReport>,
) -> Result<()> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(90);

    for (id, params) in [
        (
            "observe.show_body.unpaged",
            json!({ "qualified_name": fx.sample_fn_qname }),
        ),
        (
            "observe.show_body.body_line_limit",
            json!({ "qualified_name": fx.sample_fn_qname, "body_line_limit": 20 }),
        ),
    ] {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "observe",
            arguments: json!({
                "workspace": ws,
                "request": { "lens": "show_body", "params": params }
            }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::LeanDefault,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    let (paged_body_rep, paged_body_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "observe.show_body.paged_offset_limit",
        tool: "observe",
        arguments: json!({
            "workspace": ws,
            "request": {
                "lens": "show_body",
                "params": {
                    "qualified_name": fx.sample_long_fn_qname,
                    "line_offset": 0,
                    "line_limit": 5
                }
            }
        }),
        sla_tier: SlaTier::Tier1Point,
        token_guard: TokenGuard::LeanDefault,
        warm_iters,
        timeout,
        note: None,
    })?;
    reports.push(paged_body_rep);

    if let Some(cursor) = paged_body_payload
        .as_ref()
        .and_then(|v| v.pointer("/page/next_cursor"))
        .and_then(Value::as_str)
    {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: "observe.show_body.cursor",
            tool: "observe",
            arguments: json!({
                "workspace": ws,
                "request": { "lens": "show_body", "params": { "cursor": cursor } }
            }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::LeanDefault,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    let callers_specs: Vec<(&str, Value, SlaTier)> = vec![
        (
            "observe.show_callers.depth1",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "depth": 1,
                "callsite_limit": 8
            }),
            SlaTier::Tier1Point,
        ),
        (
            "observe.show_callers.depth2_trees",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "depth": 2,
                "include_call_trees": true
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "observe.show_callers.depth3_trees_refs",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "depth": 3,
                "include_call_trees": true,
                "include_references": true
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "observe.show_callers.depth4_trees",
            json!({
                "qualified_name": fx.sample_called_fn_qname,
                "depth": 4,
                "include_call_trees": true
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "observe.show_callers.filtered",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "caller_crate": fx.primary_crate,
                "caller_target_kinds": ["lib", "bin"],
                "callee_target_kinds": ["lib", "bin"],
                "include_tests": true,
                "include_examples": true
            }),
            SlaTier::Tier1Point,
        ),
        (
            "observe.show_callers.paged_callees",
            json!({
                "qualified_name": fx.sample_fn_qname,
                "list": "callees",
                "offset": 0,
                "limit": 5
            }),
            SlaTier::Tier1Point,
        ),
    ];

    for (id, params, sla) in callers_specs {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "observe",
            arguments: json!({
                "workspace": ws,
                "request": { "lens": "show_callers", "params": params }
            }),
            sla_tier: sla,
            token_guard: TokenGuard::LeanDefault,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    let (paged_callers_rep, paged_callers_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "observe.show_callers.paged_callers",
        tool: "observe",
        arguments: json!({
            "workspace": ws,
            "request": {
                "lens": "show_callers",
                "params": {
                    "qualified_name": fx.sample_called_fn_qname,
                    "list": "callers",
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
    reports.push(paged_callers_rep);

    if let Some(cursor) = paged_callers_payload
        .as_ref()
        .and_then(|v| v.pointer("/page/next_cursor"))
        .and_then(Value::as_str)
    {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: "observe.show_callers.cursor",
            tool: "observe",
            arguments: json!({
                "workspace": ws,
                "request": { "lens": "show_callers", "params": { "cursor": cursor } }
            }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::LeanDefault,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    Ok(())
}
