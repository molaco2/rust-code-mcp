// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::workspace_roles::{
    RoleCommonFnName, RoleCrateMetric, RoleDeadPubCrate, RoleDeadPubFinding, RoleDuplicateLocation,
    RoleModuleShadow, RoleTypeCollision, RoleTypeLocation, RoleWithinCrateDuplicate,
};
use rmc_graph_query::model::{CrateDeadPub, OverlapsReport};
use std::collections::HashMap;

/// Four metrics with centralities 5, 2, 2, 0 (delta heaviest; alpha/zeta
/// tie broken by name). Every `crate_id` is a synthetic byte-array id so a
/// leak is greppable as `crate_id`.
fn synthetic_crate_metrics() -> Vec<CrateMetric> {
    vec![
        test_crate_metric(2, "zeta", 1, 1),
        test_crate_metric(3, "alpha", 1, 1),
        test_crate_metric(4, "delta", 3, 2),
        test_crate_metric(5, "omega", 0, 0),
    ]
}

/// `delta` is the package's test target; every other synthetic metric is a
/// lib target. TM-03: rows must be able to tell those apart.
fn synthetic_crate_target_kinds() -> HashMap<NodeId, CrateTargetKind> {
    [
        (synthetic_node_id(2), CrateTargetKind::Lib),
        (synthetic_node_id(3), CrateTargetKind::Lib),
        (synthetic_node_id(4), CrateTargetKind::Test),
        (synthetic_node_id(5), CrateTargetKind::Lib),
    ]
    .into_iter()
    .collect()
}

/// The synthetic metrics as role-aware rows: `delta`, the test target, has the test role.
fn synthetic_role_metrics() -> RoleMetrics {
    let kinds = synthetic_crate_target_kinds();
    let metrics = synthetic_crate_metrics()
        .into_iter()
        .map(|metric| {
            let target_kind = kinds[&metric.crate_id];
            RoleCrateMetric {
                krate: RoleCrate {
                    id: metric.crate_id,
                    name: metric.crate_name.clone(),
                    target_kind,
                    role: if target_kind == CrateTargetKind::Test {
                        CodeRole::Test
                    } else {
                        CodeRole::Production
                    },
                    package_dir: None,
                },
                module_count: 0,
                metric,
            }
        })
        .collect();
    RoleMetrics {
        metrics,
        items: 28,
        ..RoleMetrics::default()
    }
}

/// A graph overlaps report as role-aware rows: every location is production code of a lib.
fn role_overlaps(report: OverlapsReport) -> RoleOverlaps {
    RoleOverlaps {
        cross_crate_type_collisions: report
            .cross_crate_type_collisions
            .into_iter()
            .map(|collision| RoleTypeCollision {
                name: collision.name,
                locations: collision
                    .locations
                    .into_iter()
                    .map(|location| RoleTypeLocation {
                        crate_name: location.crate_name,
                        target_kind: CrateTargetKind::Lib,
                        qualified_name: location.qualified_name,
                        item_kind: location.item_kind,
                        role: CodeRole::Production,
                        file: None,
                        span: None,
                    })
                    .collect(),
            })
            .collect(),
        module_shadows: report
            .module_shadows
            .into_iter()
            .map(|shadow| RoleModuleShadow {
                crate_name: shadow.crate_name,
                target_kind: CrateTargetKind::Lib,
                module_qualified: shadow.module_qualified,
                shadowed_crate: shadow.shadowed_crate,
                role: CodeRole::Production,
            })
            .collect(),
        within_crate_type_duplicates: report
            .within_crate_type_duplicates
            .into_iter()
            .map(|duplicate| {
                let locations = duplicate
                    .qualified_names
                    .iter()
                    .enumerate()
                    .map(|(idx, qn)| RoleDuplicateLocation {
                        qualified_name: qn.clone(),
                        item_kind: if idx == 0 { "Struct" } else { "Enum" }.to_string(),
                        role: CodeRole::Production,
                        file: Some(format!("crates/{}/src/m{idx}.rs", duplicate.crate_name)),
                        span: Some(((idx as u32) * 20, (idx as u32) * 20 + 18)),
                    })
                    .collect();
                RoleWithinCrateDuplicate {
                    crate_name: duplicate.crate_name,
                    target_kind: CrateTargetKind::Lib,
                    name: duplicate.name,
                    qualified_names: duplicate.qualified_names,
                    locations,
                }
            })
            .collect(),
        common_fn_names: report
            .common_fn_names
            .into_iter()
            .map(|common| RoleCommonFnName {
                name: common.name,
                crates: common.crates,
            })
            .collect(),
        ..RoleOverlaps::default()
    }
}

/// A graph dead-pub report as role-aware rows: every crate is a production lib.
fn role_dead_pub(report: &[CrateDeadPub]) -> RoleDeadPub {
    RoleDeadPub {
        crates: report
            .iter()
            .map(|krate| RoleDeadPubCrate {
                krate: RoleCrate {
                    id: krate.crate_id,
                    name: krate.crate_qualified_name.clone(),
                    target_kind: CrateTargetKind::Lib,
                    role: CodeRole::Production,
                    package_dir: None,
                },
                findings: krate
                    .findings
                    .iter()
                    .map(|finding| RoleDeadPubFinding {
                        finding: finding.clone(),
                        role: CodeRole::Production,
                    })
                    .collect(),
            })
            .collect(),
        ..RoleDeadPub::default()
    }
}

#[test]
fn crate_metrics_rows_are_compact_paged_and_never_leak_crate_id() {
    let response = crate_metrics_response(
        "/tmp/ws",
        None,
        &synthetic_role_metrics(),
        ListPage {
            offset: 0,
            limit: 2,
            summary: false,
        },
    )
    .expect("crate_metrics response");

    // The metric rows are the only list: no candidate repeats a row, and the
    // response list_meta pages the rows.
    assert!(response.rows_only, "{response:#?}");
    assert!(response.candidates.is_empty(), "{response:#?}");
    assert_eq!(response.list_meta.total_match_count, 4);
    assert_eq!(response.list_meta.returned_match_count, 2);
    assert_eq!(response.list_meta.offset, 0);
    assert_eq!(response.list_meta.limit, 2);

    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    assert_eq!(aggregate.role, "crate_metrics");
    assert!(aggregate.rows_meta.is_none(), "{aggregate:#?}");
    assert_eq!(
        aggregate.rows["totals"]["crate_count"],
        serde_json::json!(4)
    );
    assert_eq!(
        aggregate.rows["totals"]["item_count"],
        serde_json::json!(28)
    );
    // Centrality-desc, then name: delta(5), alpha(2), zeta(2), omega(0).
    let rows = aggregate.rows["metrics"].as_array().expect("metric rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["qualified_name"], serde_json::json!("delta"));
    assert_eq!(rows[1]["qualified_name"], serde_json::json!("alpha"));
    assert_eq!(rows[0]["metrics"]["item_count"], serde_json::json!(7));
    // TM-03: `crate_name` alone is not an identity — every row is tagged.
    assert_eq!(rows[0]["target_kind"], serde_json::json!("test"));
    assert_eq!(rows[1]["target_kind"], serde_json::json!("lib"));
    // The role is shown when it is not production code.
    assert_eq!(rows[0]["role"], serde_json::json!("test"));
    assert!(rows[1].get("role").is_none(), "{rows:#?}");
    // Ratios are serialized with 2 decimals: delta instability 2/5, alpha 1/2.
    assert_eq!(rows[0]["metrics"]["instability"], serde_json::json!(0.4));
    assert_eq!(rows[1]["metrics"]["instability"], serde_json::json!(0.5));
    assert_eq!(rows[0]["metrics"]["abstractness"], serde_json::json!(0.25));

    // ID policy: the raw 32-byte `crate_id` never leaks into the response.
    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert!(!serialized.contains("crate_id"), "{serialized}");
    assert!(!serialized.contains("rows_meta"), "{serialized}");
}

#[test]
fn crate_metrics_summary_keeps_compact_rows() {
    let response = crate_metrics_response(
        "/tmp/ws",
        None,
        &synthetic_role_metrics(),
        ListPage {
            offset: 0,
            limit: 10,
            summary: true,
        },
    )
    .expect("crate_metrics summary response");

    assert!(response.candidates.is_empty(), "{response:#?}");
    assert!(response.list_meta.summary);
    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    assert_eq!(
        aggregate.rows["totals"]["crate_count"],
        serde_json::json!(4)
    );
    assert_eq!(
        aggregate.rows["metrics"]
            .as_array()
            .expect("metric rows")
            .len(),
        4
    );
}

/// Overlaps report with marker-bearing bulky member lists: 2 cross-crate
/// collisions (whose location qualified names carry
/// `bulky_location_marker`), 1 module shadow, 1 within-crate duplicate
/// (`bulky_duplicate_marker` names), and 1 common fn name spread across
/// `bulky_crates_marker` crates.
fn synthetic_overlaps_report() -> OverlapsReport {
    use rmc_graph_query::model::{
        CommonFnName, ModuleShadow, TypeCollision, TypeLocation, WithinCrateDuplicate,
    };
    OverlapsReport {
        cross_crate_type_collisions: vec![
            TypeCollision {
                name: "Widget".to_string(),
                locations: vec![
                    TypeLocation {
                        crate_name: "crate_a".to_string(),
                        qualified_name: "crate_a::bulky_location_marker_widget_a".to_string(),
                        item_kind: "Struct".to_string(),
                    },
                    TypeLocation {
                        crate_name: "crate_b".to_string(),
                        qualified_name: "crate_b::bulky_location_marker_widget_b".to_string(),
                        item_kind: "Struct".to_string(),
                    },
                ],
            },
            TypeCollision {
                name: "Gadget".to_string(),
                locations: vec![
                    TypeLocation {
                        crate_name: "crate_a".to_string(),
                        qualified_name: "crate_a::bulky_location_marker_gadget_a".to_string(),
                        item_kind: "Enum".to_string(),
                    },
                    TypeLocation {
                        crate_name: "crate_c".to_string(),
                        qualified_name: "crate_c::bulky_location_marker_gadget_c".to_string(),
                        item_kind: "Struct".to_string(),
                    },
                ],
            },
        ],
        module_shadows: vec![ModuleShadow {
            crate_name: "crate_a".to_string(),
            module_qualified: "crate_a::serde".to_string(),
            shadowed_crate: "serde".to_string(),
        }],
        within_crate_type_duplicates: vec![WithinCrateDuplicate {
            crate_name: "crate_a".to_string(),
            name: "Config".to_string(),
            qualified_names: vec![
                "crate_a::x::bulky_duplicate_marker_one".to_string(),
                "crate_a::y::bulky_duplicate_marker_two".to_string(),
            ],
        }],
        common_fn_names: vec![CommonFnName {
            name: "new".to_string(),
            crates: vec![
                "bulky_crates_marker_a".to_string(),
                "bulky_crates_marker_b".to_string(),
                "bulky_crates_marker_c".to_string(),
                "bulky_crates_marker_d".to_string(),
            ],
        }],
    }
}

#[test]
fn name_collisions_rows_are_compact_paged_with_per_family_totals() {
    let response = name_collisions_response(
        "/tmp/ws",
        None,
        role_overlaps(synthetic_overlaps_report()),
        ListPage {
            offset: 2,
            limit: 2,
            summary: false,
        },
        false,
    )
    .expect("name_collisions response");

    // output-9 step 8: one list. The finding rows are the results, paged by the response
    // `list_meta`; there is no candidate list (a candidate for each location only repeated the
    // collision rows) and no second list meta.
    assert!(response.candidates.is_empty(), "{response:#?}");
    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    assert_eq!(aggregate.role, "name_collisions");
    assert!(aggregate.rows_meta.is_none(), "{aggregate:#?}");
    let totals = &aggregate.rows["totals"];
    assert_eq!(totals["cross_crate_type_collisions"], serde_json::json!(2));
    assert_eq!(totals["module_shadows"], serde_json::json!(1));
    assert_eq!(totals["within_crate_type_duplicates"], serde_json::json!(1));
    assert_eq!(totals["common_fn_names"], serde_json::json!(1));

    // The unified finding list pages with the offset/limit knobs:
    // rows 2..4 of [Widget, Gadget, shadow, duplicate, common_fn].
    assert_eq!(response.list_meta.total_match_count, 5);
    assert_eq!(response.list_meta.offset, 2);
    assert_eq!(response.list_meta.returned_match_count, 2);
    let rows = aggregate.rows["findings"].as_array().expect("finding rows");
    assert_eq!(rows[0]["finding"], serde_json::json!("module_shadow"));
    assert_eq!(
        rows[1]["finding"],
        serde_json::json!("within_crate_type_duplicate")
    );
    assert_eq!(rows[1]["duplicate_count"], serde_json::json!(2));
    assert!(rows[1].get("qualified_names").is_none(), "{rows:#?}");
    // 07 I-7: within-crate duplicates emit file/span locations whenever summary is false.
    let dup_locations = rows[1]["locations"]
        .as_array()
        .expect("within-crate duplicate locations");
    assert_eq!(dup_locations.len(), 2, "{rows:#?}");
    assert_eq!(dup_locations[0]["item_kind"], "struct", "{rows:#?}");
    assert_eq!(dup_locations[0]["file"], "crates/crate_a/src/m0.rs");
    assert_eq!(dup_locations[0]["byte_start"], 0);
    assert_eq!(dup_locations[0]["byte_end"], 18);
    assert_eq!(dup_locations[1]["item_kind"], "enum", "{rows:#?}");
    assert_eq!(dup_locations[1]["file"], "crates/crate_a/src/m1.rs");
    assert_eq!(dup_locations[1]["byte_start"], 20);
    assert_eq!(dup_locations[1]["byte_end"], 38);

    // Leakage: without include_symbols no bulky common-fn crate list is emitted.
    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert_eq!(
        serialized.matches("bulky_crates_marker").count(),
        0,
        "{serialized}"
    );

    // A cross-crate collision row gives its locations also without include_symbols.
    let first = name_collisions_response(
        "/tmp/ws",
        None,
        role_overlaps(synthetic_overlaps_report()),
        ListPage {
            offset: 0,
            limit: 1,
            summary: false,
        },
        false,
    )
    .expect("name_collisions response");
    let rows = &first
        .summary
        .as_ref()
        .unwrap()
        .structural_aggregate
        .as_ref()
        .unwrap()
        .rows;
    let locations = rows["findings"][0]["locations"]
        .as_array()
        .expect("locations");
    assert_eq!(locations.len(), 2, "{rows:#}");
    assert!(locations[0]["qualified_name"].is_string(), "{rows:#}");
}

#[test]
fn name_collisions_include_symbols_attaches_member_lists() {
    let response = name_collisions_response(
        "/tmp/ws",
        None,
        role_overlaps(synthetic_overlaps_report()),
        ListPage {
            offset: 0,
            limit: 10,
            summary: false,
        },
        true,
    )
    .expect("name_collisions response");

    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    let rows = aggregate.rows["findings"].as_array().expect("finding rows");
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["locations"].as_array().expect("locations").len(), 2);
    assert_eq!(
        rows[3]["qualified_names"]
            .as_array()
            .expect("qualified_names")
            .len(),
        2
    );
    assert_eq!(rows[4]["crates"].as_array().expect("crates").len(), 4);
}

#[test]
fn name_collisions_summary_drops_details_and_wins_over_include_symbols() {
    let response = name_collisions_response(
        "/tmp/ws",
        None,
        role_overlaps(synthetic_overlaps_report()),
        ListPage {
            offset: 0,
            limit: 10,
            summary: true,
        },
        true,
    )
    .expect("name_collisions summary response");

    for candidate in &response.candidates {
        assert!(candidate.details.is_none(), "{candidate:#?}");
    }
    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert_eq!(
        serialized.matches("bulky_duplicate_marker").count(),
        0,
        "{serialized}"
    );
    assert_eq!(
        serialized.matches("bulky_crates_marker").count(),
        0,
        "{serialized}"
    );
    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    let rows_serialized = serde_json::to_string(&aggregate.rows).expect("serialize rows");
    assert_eq!(
        rows_serialized.matches("bulky_location_marker").count(),
        0,
        "{rows_serialized}"
    );
}

/// Two-crate dead-pub report: crate_a has two findings (one `pub`, one
/// `pub(crate)` whose `BindingVisibility::Crate` payload is a raw NodeId),
/// crate_b has none. All ids are `[byte; 32]` synthetics so a leaked raw
/// id is greppable as its `N,N,N` byte-array serialization.
fn synthetic_dead_pub_report() -> Vec<CrateDeadPub> {
    use rmc_graph_model::BindingVisibility;
    use rmc_graph_query::model::DeadPubFinding;
    vec![
        CrateDeadPub {
            crate_id: synthetic_node_id(40),
            crate_qualified_name: "crate_a".to_string(),
            findings: vec![
                DeadPubFinding {
                    target: synthetic_node_id(41),
                    qualified_name: "crate_a::dead_marker_alpha".to_string(),
                    item_kind: ItemKind::Function,
                    declared_visibility: BindingVisibility::Public,
                    dropped_consumer_uses: Default::default(),
                },
                DeadPubFinding {
                    target: synthetic_node_id(42),
                    qualified_name: "crate_a::dead_marker_beta".to_string(),
                    item_kind: ItemKind::Struct,
                    declared_visibility: BindingVisibility::Crate(synthetic_node_id(40)),
                    dropped_consumer_uses: Default::default(),
                },
            ],
        },
        CrateDeadPub {
            crate_id: synthetic_node_id(43),
            crate_qualified_name: "crate_b".to_string(),
            findings: Vec::new(),
        },
    ]
}

fn synthetic_dead_pub_candidates(report: &[CrateDeadPub]) -> Vec<DiscoverCandidate> {
    report
        .iter()
        .flat_map(|crate_report| &crate_report.findings)
        .enumerate()
        .map(|(idx, finding)| {
            candidate_from_finding(
                finding.qualified_name.clone(),
                None,
                None,
                MatchSource::Structural,
                idx + 1,
                None,
            )
        })
        .collect()
}

fn run_dead_pub(
    report: &[CrateDeadPub],
    limit: usize,
    summary: bool,
    include_symbols: bool,
) -> DiscoverResponse {
    dead_pub_report_response(
        "/tmp/ws",
        None,
        &role_dead_pub(report),
        synthetic_dead_pub_candidates(report),
        ListPage {
            offset: 0,
            limit,
            summary,
        },
        include_symbols,
    )
    .expect("dead_pub_report response")
}

#[test]
fn dead_pub_report_rows_are_compact_per_crate_without_raw_ids() {
    let report = synthetic_dead_pub_report();
    let response = run_dead_pub(&report, 1, false, false);

    assert_eq!(response.list_meta.total_match_count, 2);
    assert_eq!(response.candidates.len(), 1);

    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    assert_eq!(aggregate.role, "dead_pub_report");
    let totals = &aggregate.rows["totals"];
    assert_eq!(totals["crate_count"], serde_json::json!(2));
    assert_eq!(totals["crates_with_findings"], serde_json::json!(1));
    assert_eq!(totals["finding_count"], serde_json::json!(2));

    // output-9 step 8: the per-crate rows are a short summary of every crate, not paged, so the
    // response has one list meta (the findings).
    assert!(aggregate.rows_meta.is_none(), "{aggregate:#?}");
    let rows = aggregate.rows["crates"].as_array().expect("crate rows");
    assert_eq!(rows.len(), 2, "{rows:#?}");
    assert_eq!(rows[0]["qualified_name"], serde_json::json!("crate_a"));
    assert_eq!(rows[0]["finding_count"], serde_json::json!(2));
    assert!(rows[0].get("findings").is_none(), "{rows:#?}");

    // ID policy: neither `crate_id` nor any raw 32-byte id array leaks.
    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert!(!serialized.contains("crate_id"), "{serialized}");
    for byte in [40, 41, 42, 43] {
        let raw_pattern = format!("{byte},{byte},{byte}");
        assert!(!serialized.contains(&raw_pattern), "{serialized}");
    }
    // Findings live in candidates only; rows stay per-crate counts.
    let rows_serialized = serde_json::to_string(&aggregate.rows).expect("serialize rows");
    assert_eq!(
        rows_serialized.matches("dead_marker").count(),
        0,
        "{rows_serialized}"
    );
}

#[test]
fn dead_pub_report_include_symbols_lists_compact_findings() {
    let report = synthetic_dead_pub_report();
    let response = run_dead_pub(&report, 10, false, true);

    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    // On-point slice 6b (changed on purpose; proposal 12, the remaining cuts): the crate rows do
    // not repeat the findings, which are the candidates (2 here, one page).
    let rows = aggregate.rows["crates"].as_array().expect("crate rows");
    assert!(rows[0].get("findings").is_none(), "{rows:#?}");
    assert_eq!(rows[0]["finding_count"], 2, "{rows:#?}");
    assert_eq!(response.candidates.len(), 2);
    assert_eq!(
        response.candidates[0].qualified_name.as_deref(),
        Some("crate_a::dead_marker_alpha")
    );
    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert!(!serialized.contains("crate_id"), "{serialized}");
    for byte in [40, 41, 42, 43] {
        let raw_pattern = format!("{byte},{byte},{byte}");
        assert!(!serialized.contains(&raw_pattern), "{serialized}");
    }
}

#[test]
fn issue_11_dead_pub_report_summary_omits_candidates_and_default_limit_is_compact() {
    use StructuralAggregateRole::{
        CrateEdges, CrateMetrics, DeadPubReport, ForbiddenDependencies, NameCollisions,
    };
    let limit_for = |role, limit| {
        let p = crate::params::ListPaginationParams {
            limit,
            ..Default::default()
        };
        structural_summary_page(role, &p).limit
    };
    assert_eq!(
        limit_for(DeadPubReport, None),
        DEAD_PUB_REPORT_DEFAULT_LIMIT
    );
    assert_eq!(
        limit_for(NameCollisions, None),
        NAME_COLLISIONS_DEFAULT_LIMIT
    );
    assert_eq!(limit_for(CrateEdges, None), CRATE_EDGES_DEFAULT_LIMIT);
    assert_eq!(limit_for(DeadPubReport, Some(50)), 50);
    assert_eq!(limit_for(NameCollisions, Some(150)), 150);
    assert_eq!(limit_for(CrateEdges, Some(100)), 100);
    assert_eq!(
        limit_for(CrateMetrics, None),
        crate::response::DEFAULT_LIST_LIMIT
    );
    assert_eq!(
        limit_for(ForbiddenDependencies, None),
        crate::response::DEFAULT_LIST_LIMIT
    );

    let report = synthetic_dead_pub_report();
    let mut summary = run_dead_pub(&report, DEAD_PUB_REPORT_DEFAULT_LIMIT, true, false);
    finalize_response(&mut summary, Instant::now());
    assert!(summary.candidates.is_empty() && summary.list_meta.summary);
    assert_eq!(summary.list_meta.returned_match_count, 0);
    assert_eq!(summary.list_meta.total_match_count, 2);
    assert_eq!(summary.status, StatusFacts::of_word("ok"));
    let rows = &summary.summary.unwrap().structural_aggregate.unwrap().rows;
    assert_eq!(rows["totals"]["finding_count"], 2);
    assert_eq!(rows["crates"].as_array().unwrap().len(), 2);

    let mut clean = run_dead_pub(&report[1..], DEAD_PUB_REPORT_DEFAULT_LIMIT, false, false);
    finalize_response(&mut clean, Instant::now());
    assert_eq!(clean.status, StatusFacts::of_word("ok"));
}
