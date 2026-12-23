// rmc-boundary: test-tooling
//! `discover` embedding-backed similarity modes: `similar_to` and `cluster` (`$0` spend).

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::fixtures::WorkspaceFixtures;
use crate::proc_metrics::{CaseReport, SlaTier, TokenGuard};
use crate::stdio_client::{CaseSpec, ProfiledServer};

/// Run `similar_to` and `cluster` embedding-backed cases (read-only cached vectors, `$0` spend).
pub fn run_discover_similarity_cases(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_t12: usize,
    warm_t3: usize,
) -> Result<Vec<CaseReport>> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(120);
    let live_note = if fx.has_cached_embeddings {
        format!(
            "live scan over cached `{}` vectors ($0 spend)",
            fx.embedding_profile
        )
    } else {
        "readiness fast-path (0 cached vectors on this tier)".to_owned()
    };

    let specs: Vec<(&str, Value, SlaTier, usize, Option<String>)> = vec![
        (
            "discover.similar_to.estimate_only",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "similar_to",
                    "params": {
                        "anchor": { "qualified_name": fx.sample_fn_qname },
                        "estimate_only": true,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier1Point,
            warm_t12,
            None,
        ),
        (
            "discover.similar_to.live_qname",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "similar_to",
                    "params": {
                        "anchor": { "qualified_name": fx.sample_fn_qname },
                        "threshold": 0.5,
                        "max_results": 20,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier3Heavy,
            warm_t3,
            Some(live_note.clone()),
        ),
        (
            "discover.similar_to.live_file_line_any",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "similar_to",
                    "params": {
                        "anchor": {
                            "file": fx.sample_fn_file,
                            "line_start": fx.sample_fn_line_start
                        },
                        "item_kind": "any",
                        "max_results": 10,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier3Heavy,
            warm_t3,
            Some(live_note.clone()),
        ),
        (
            "discover.similar_to.live_node_id_capped",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "similar_to",
                    "params": {
                        "anchor": { "node_id": fx.sample_fn_node_id },
                        "max_scan_items": 100_000,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier3Heavy,
            warm_t3,
            Some(live_note.clone()),
        ),
        (
            "discover.cluster.estimate_only",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "cluster",
                    "params": {
                        "substrate": "items",
                        "estimate_only": true,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier1Point,
            warm_t12,
            None,
        ),
        (
            "discover.cluster.duplicate_pairs_scoped",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "cluster",
                    "params": {
                        "substrate": "functions",
                        "purpose": "duplicate_pairs",
                        "output_mode": "pairs",
                        "scope": { "crate_name": fx.primary_crate },
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier3Heavy,
            warm_t3,
            Some(live_note.clone()),
        ),
        (
            "discover.cluster.item_kind_struct",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "cluster",
                    "params": {
                        "substrate": "items",
                        "item_kind": "struct",
                        "scope": { "crate_name": fx.primary_crate },
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier3Heavy,
            warm_t3,
            Some(live_note.clone()),
        ),
        (
            "discover.cluster.families_clusters_scoped",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "cluster",
                    "params": {
                        "substrate": "items",
                        "purpose": "families",
                        "output_mode": "clusters",
                        "scope": { "crate_name": fx.primary_crate },
                        "max_cluster_size": 12,
                        "top_k_per_node": 15,
                        "include_trivial_kinds": true,
                        "include_derived": true,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier3Heavy,
            warm_t3,
            Some(live_note.clone()),
        ),
        (
            "discover.cluster.cross_crate_pairs",
            json!({
                "workspace": ws,
                "request": {
                    "mode": "cluster",
                    "params": {
                        "substrate": "functions",
                        "purpose": "duplicate_pairs",
                        "output_mode": "pairs",
                        "cross_crate_only": true,
                        "max_scan_items": 25_000,
                        "embedding_profile": fx.embedding_profile
                    }
                }
            }),
            SlaTier::Tier3Heavy,
            warm_t3,
            Some(live_note),
        ),
    ];

    let mut reports = Vec::with_capacity(specs.len());
    for (id, args, sla, iters, note) in specs {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "discover",
            arguments: args,
            sla_tier: sla,
            token_guard: TokenGuard::LeanDefault,
            warm_iters: iters,
            timeout,
            note,
        })?;
        reports.push(rep);
    }
    Ok(reports)
}
