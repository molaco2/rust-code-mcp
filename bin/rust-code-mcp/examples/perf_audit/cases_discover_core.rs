// rmc-boundary: test-tooling
//! `discover` core search modes: `workspace_overview`, `lookup`, pagination, and `by_content`.

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::fixtures::WorkspaceFixtures;
use crate::proc_metrics::{CaseReport, SlaTier, TokenGuard};
use crate::stdio_client::{CaseSpec, ProfiledServer};

/// Run `workspace_overview`, `lookup`, pagination, and `by_content` cases.
pub fn run_discover_search_cases(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_t12: usize,
) -> Result<Vec<CaseReport>> {
    let mut reports = Vec::new();
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(90);

    let core_specs: Vec<(&str, Value, SlaTier, TokenGuard)> = vec![
        (
            "discover.workspace_overview.landing_compact",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "workspace_overview",
                    "params": { "profile": "landing", "detail": "compact" }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.workspace_overview.all_full_metrics_readiness",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "workspace_overview",
                    "params": {
                        "profile": "all",
                        "detail": "full",
                        "include_metrics": true,
                        "include_readiness": true,
                        "include_tests": true,
                        "include_examples": true,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::OptInLarge,
        ),
        (
            "discover.workspace_overview.target_kinds",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "workspace_overview",
                    "params": { "include_target_kinds": ["lib", "bin"] }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.lookup.exact",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "lookup",
                    "params": { "name": fx.sample_fn_qname, "fuzzy": false }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.lookup.fuzzy_scoped",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "lookup",
                    "params": {
                        "name": fx.sample_fn_short,
                        "fuzzy": true,
                        "kind": "function",
                        "scope": { "crate_name": fx.primary_crate },
                        "min_score": 0.5,
                        "include_tests": true,
                        "include_examples": true
                    }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.lookup.scoped_module",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "lookup",
                    "params": {
                        "name": fx.sample_fn_short,
                        "fuzzy": true,
                        "scope": {
                            "crate_name": fx.primary_crate,
                            "module": fx.sample_mod_qname
                        }
                    }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.lookup.summary_coverage_stale_flag",
            json!({
                "workspace": ws,
                "summary": true,
                "include_coverage": true,
                "allow_stale_snapshot": true,
                "limit": 10,
                "offset": 0,
                "request": {
                    "mode": "lookup",
                    "params": { "name": fx.sample_fn_short, "fuzzy": true }
                }
            }),
            SlaTier::Tier1Point,
            TokenGuard::OptInLarge,
        ),
        (
            "discover.by_content.text",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_content",
                    "params": { "kind": "text", "query": fx.sample_search_query }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.by_content.text_filtered",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_content",
                    "params": {
                        "kind": "text",
                        "query": fx.sample_search_query,
                        "scope": { "crate_name": fx.primary_crate },
                        "filters": {
                            "path_contains": "src",
                            "item_kinds": ["function", "method"],
                            "target_kinds": ["lib", "bin"]
                        },
                        "include_tests": false,
                        "include_examples": false
                    }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "discover.by_content.exact_literal",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "by_content",
                    "params": {
                        "kind": "exact_literal",
                        "query": fx.sample_literal,
                        "scope": { "crate_name": fx.primary_crate }
                    }
                }
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
    ];

    for (id, args, sla, guard) in core_specs {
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

    run_pagination_and_semantic(server, tier, fx, warm_t12, &mut reports)?;
    Ok(reports)
}

fn run_pagination_and_semantic(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_t12: usize,
    reports: &mut Vec<CaseReport>,
) -> Result<()> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(90);

    let (p1_rep, p1_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "discover.pagination.page1_limit5",
        tool: "discover",
        arguments: json!({
            "workspace": ws,
            "limit": 5,
            "offset": 0,
            "request": {
                "mode": "list_contents",
                "params": {
                    "target": { "qualified_name": fx.primary_crate },
                    "recursive": true,
                    "include_modules": true
                }
            }
        }),
        sla_tier: SlaTier::Tier2Scan,
        token_guard: TokenGuard::LeanDefault,
        warm_iters: warm_t12,
        timeout,
        note: None,
    })?;
    reports.push(p1_rep);

    if let Some(cursor) = p1_payload
        .as_ref()
        .and_then(|v| v.pointer("/page/next_cursor"))
        .and_then(Value::as_str)
    {
        let (p2_rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id: "discover.pagination.cursor_page2",
            tool: "discover",
            arguments: json!({
                "workspace": ws,
                "cursor": cursor,
                "request": {
                    "mode": "list_contents",
                    "params": {
                        "target": { "qualified_name": fx.primary_crate },
                        "recursive": true,
                        "include_modules": true
                    }
                }
            }),
            sla_tier: SlaTier::Tier2Scan,
            token_guard: TokenGuard::LeanDefault,
            warm_iters: warm_t12,
            timeout,
            note: None,
        })?;
        reports.push(p2_rep);
    }

    let sem_note = if fx.has_cached_embeddings {
        format!(
            "live cached-vector scan with profile `{}` ($0 spend)",
            fx.embedding_profile
        )
    } else {
        "no pre-cached vectors for this tier; measures readiness fast-path".to_owned()
    };

    for (id, kind, filters) in [
        (
            "discover.by_content.semantic",
            "semantic",
            json!({ "item_kinds": ["function", "method"] }),
        ),
        (
            "discover.by_content.hybrid",
            "hybrid",
            json!({ "path_contains": "src" }),
        ),
    ] {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "discover",
            arguments: json!({
                "workspace": ws,
                "request": {
                    "mode": "by_content",
                    "params": {
                        "kind": kind,
                        "query": fx.seeded_query,
                        "embedding_profile": fx.embedding_profile,
                        "filters": filters
                    }
                }
            }),
            sla_tier: SlaTier::Tier2Scan,
            token_guard: TokenGuard::LeanDefault,
            warm_iters: warm_t12,
            timeout,
            note: Some(sem_note.clone()),
        })?;
        reports.push(rep);
    }

    Ok(())
}
