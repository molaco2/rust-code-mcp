// rmc-boundary: test-tooling
//! `discover` aggregate summary (`structural_summary`) and `list_contents` cases.

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::fixtures::WorkspaceFixtures;
use crate::proc_metrics::{CaseReport, SlaTier, TokenGuard};
use crate::stdio_client::{CaseSpec, ProfiledServer};

const METRICS_SORT_BY: &[&str] = &[
    "centrality",
    "afferent",
    "efferent",
    "instability",
    "item_count",
    "name",
];

/// Run all 5 `structural_summary` roles and all `list_contents` target variants.
pub fn run_discover_summary_and_contents(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_t12: usize,
) -> Result<Vec<CaseReport>> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(120);
    let mut reports = Vec::new();

    for sort in METRICS_SORT_BY {
        let id = format!("discover.structural_summary.crate_metrics.{sort}");
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: &id,
            tool: "discover",
            arguments: json!({
                "workspace": ws,
                "request": {
                    "mode": "structural_summary",
                    "params": { "role": "crate_metrics", "sort_by": sort }
                }
            }),
            sla_tier: SlaTier::Tier2Scan,
            token_guard: TokenGuard::LeanDefault,
            warm_iters: warm_t12,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    let summary_specs: Vec<(&str, Value, SlaTier, TokenGuard)> = vec![
        (
            "discover.structural_summary.crate_edges_default",
            json!({
                "workspace": ws,
                "request": { "mode": "structural_summary", "params": { "role": "crate_edges" } }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.structural_summary.crate_edges_symbols",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural_summary",
                    "params": {
                        "role": "crate_edges",
                        "crate_names": [fx.primary_crate, fx.secondary_crate],
                        "include_symbols": true,
                        "symbol_limit": 20,
                        "symbol_offset": 0,
                        "include_variants": true
                    }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::OptInLarge,
        ),
        (
            "discover.structural_summary.name_collisions_all",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural_summary",
                    "params": { "role": "name_collisions", "source_scope": "all" }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.structural_summary.name_collisions_local",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural_summary",
                    "params": { "role": "name_collisions", "source_scope": "local" }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.structural_summary.name_collisions_no_vendor",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural_summary",
                    "params": { "role": "name_collisions", "source_scope": "local_no_vendor" }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.structural_summary.dead_pub_report",
            json!({
                "workspace": ws,
                "request": { "mode": "structural_summary", "params": { "role": "dead_pub_report" } }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.structural_summary.dead_pub_report_summary",
            json!({
                "workspace": ws,
                "summary": true,
                "request": { "mode": "structural_summary", "params": { "role": "dead_pub_report" } }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.structural_summary.forbidden_dependencies",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural_summary",
                    "params": {
                        "role": "forbidden_dependencies",
                        "rules": [{
                            "consumer": "*",
                            "producer": fx.secondary_crate,
                            "consumer_kinds": ["lib", "bin"],
                            "except": fx.primary_crate,
                            "severity": "warn",
                            "message": "perf audit architecture check"
                        }]
                    }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.list_contents.qname",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "list_contents",
                    "params": {
                        "target": { "qualified_name": fx.primary_crate },
                        "pub_only": true,
                        "include_modules": true
                    }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.list_contents.bare_file",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "list_contents",
                    "params": { "target": { "file": fx.sample_file } }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.list_contents.node_id_recursive",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "list_contents",
                    "params": {
                        "target": { "node_id": fx.primary_crate_node_id },
                        "recursive": true,
                        "max_depth": 3,
                        "item_kinds": ["function", "struct", "module"],
                        "include_tests": true,
                        "include_examples": true
                    }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
    ];

    for (id, args, sla, guard) in summary_specs {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "discover",
            arguments: args,
            sla_tier: sla,
            token_guard: guard,
            warm_iters: warm_t12,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    if let (Some(mod_file), Some(mod_line)) = (&fx.sample_mod_file, fx.sample_mod_line) {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: "discover.list_contents.mod_line",
            tool: "discover",
            arguments: json!({
                "workspace": ws,
                "request": {
                    "mode": "list_contents",
                    "params": { "target": { "file": mod_file, "line_start": mod_line } }
                }
            }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::LeanDefault,
            warm_iters: warm_t12,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    Ok(reports)
}
