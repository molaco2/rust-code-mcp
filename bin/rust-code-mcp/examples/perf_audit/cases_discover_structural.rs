// rmc-boundary: test-tooling
//! `discover` structural audit modes: `by_signature`, `by_attribute`, and all 9 `structural` roles.

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::fixtures::WorkspaceFixtures;
use crate::proc_metrics::{CaseReport, SlaTier, TokenGuard};
use crate::stdio_client::{CaseSpec, ProfiledServer};

const FN_BODY_PATTERNS: &[&str] = &[
    "unwrap",
    "expect",
    "panic_macros",
    "unwrap_unchecked",
    "transmute",
    "await_in_guard_scope",
    "self_recursion",
    "unbounded_loop",
];

/// Run `by_signature`, `by_attribute`, and all 9 `structural` roles + 8 `function_body_pattern`s.
pub fn run_discover_structural_cases(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_t12: usize,
) -> Result<Vec<CaseReport>> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(120);

    let specs: Vec<(&str, Value, SlaTier)> = vec![
        (
            "discover.by_signature.all_5_filters",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_signature",
                    "params": {
                        "scope": { "crate_name": fx.primary_crate },
                        "min_param_count": 1,
                        "has_param_type": "self",
                        "returns_type_pattern": "Result",
                        "is_async": false,
                        "self_kind": "ref"
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.by_signature.broad",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_signature",
                    "params": {
                        "scope": { "crate_name": fx.primary_crate },
                        "min_param_count": 1
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.by_attribute.attr_only",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_attribute",
                    "params": {
                        "scope": { "crate_name": fx.primary_crate },
                        "pattern": "Debug",
                        "include_doc_matches": false
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.by_attribute.with_docs",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_attribute",
                    "params": {
                        "scope": { "crate_name": fx.primary_crate },
                        "pattern": "error",
                        "include_doc_matches": true
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.dead_pub",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "dead_pub",
                        "scope": { "crate_name": fx.primary_crate },
                        "consumer_target_kinds": ["lib", "bin"],
                        "target_kinds": ["lib"],
                        "source_scope": "local"
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.mut_static",
            json!({
                "workspace": ws,
                "request": { "mode": "structural", "params": { "role": "mut_static" } }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.missing_docs",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "missing_docs",
                        "scope": { "crate_name": fx.primary_crate },
                        "item_kinds": ["function", "struct"]
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.missing_required_derive",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "missing_required_derive",
                        "scope": { "crate_name": fx.primary_crate },
                        "required_derives": ["Debug"],
                        "pub_only": true
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.recursion",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "recursion",
                        "scope": { "crate_name": fx.primary_crate },
                        "max_cycle_length": 5
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.pub_use_pub_type",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "pub_use_pub_type",
                        "scope": { "crate_name": fx.primary_crate }
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.unsafe",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "unsafe",
                        "target_kinds": ["lib", "bin"],
                        "source_scope": "workspace"
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.unsafe_estimate_only",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": { "role": "unsafe", "estimate_only": true }
                }
            }),
            SlaTier::Tier1Point,
        ),
        (
            "discover.structural.unsafe_max_scan_items",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": { "role": "unsafe", "max_scan_items": 1 }
                }
            }),
            SlaTier::Tier1Point,
        ),
        (
            "discover.structural.unbounded_channel",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": { "role": "unbounded_channel", "include_bounded": true }
                }
            }),
            SlaTier::Tier2Scan,
        ),
        (
            "discover.structural.fn_body_all_8",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "function_body_pattern",
                        "scope": { "crate_name": fx.primary_crate }
                    }
                }
            }),
            SlaTier::Tier2Scan,
        ),
    ];

    let mut reports = Vec::with_capacity(specs.len() + FN_BODY_PATTERNS.len());
    for (id, args, sla) in specs {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "discover",
            arguments: args,
            sla_tier: sla,
            token_guard: TokenGuard::LeanDefault,
            warm_iters: warm_t12,
            timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    for pattern in FN_BODY_PATTERNS {
        let id = format!("discover.structural.fn_body.{pattern}");
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: &id,
            tool: "discover",
            arguments: json!({
                "workspace": ws,
                "request": {
                    "mode": "structural",
                    "params": {
                        "role": "function_body_pattern",
                        "scope": { "crate_name": fx.primary_crate },
                        "patterns": [pattern]
                    }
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

    Ok(reports)
}
