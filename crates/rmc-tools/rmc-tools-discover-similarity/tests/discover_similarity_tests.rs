// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::discover::*;
use crate::params::{ClusterParams, ClusterSubstrate, DiscoverScope};
use rmc_graph_query::model::{SemanticOverlapScanStats, SemanticOverlapScope, SemanticOverlapsOutput};

fn base_cluster_scan_stats() -> SemanticOverlapScanStats {
    SemanticOverlapScanStats {
        candidate_pair_count: 6,
        scored_pair_count: 6,
        unscored_pair_count: 0,
        threshold_match_count: 6,
        capped_edge_count: 6,
        emitted_edge_count: 6,
        dropped_edge_count: 0,
        max_scored_pairs: DEFAULT_MAX_SCORED_PAIRS,
        max_emitted_edges: 50_000,
        top_k_per_node: Some(20),
        truncated_by_scored_pair_cap: false,
        truncated_by_emitted_edge_cap: false,
        truncated_by_top_k: false,
        truncated_by_cap: false,
        excluded_trivial_kind_count: 0,
        include_trivial_kinds: false,
    }
}

fn cluster_output_with_stats(scan_stats: SemanticOverlapScanStats) -> SemanticOverlapsOutput {
    SemanticOverlapsOutput {
        scope: SemanticOverlapScope {
            directory: "/tmp/ws".to_string(),
            crate_name: None,
            item_kind: None,
            seed_count: 4,
        },
        threshold: 0.8,
        pair_count: 0,
        total_pair_count: 0,
        total_cluster_count: 0,
        offset: 0,
        limit: 50,
        summary: false,
        output_mode: "pairs".to_string(),
        scan_stats,
        pairs: Some(Vec::new()),
        clusters: None,
        best_below_threshold: None,
    }
}

#[test]
fn cluster_response_emits_distinct_cap_reasons() {
    let mut scan_stats = base_cluster_scan_stats();
    scan_stats.scored_pair_count = 2;
    scan_stats.unscored_pair_count = 4;
    scan_stats.threshold_match_count = 4;
    scan_stats.capped_edge_count = 2;
    scan_stats.emitted_edge_count = 1;
    scan_stats.dropped_edge_count = 3;
    scan_stats.max_scored_pairs = 2;
    scan_stats.max_emitted_edges = 2;
    scan_stats.top_k_per_node = Some(1);
    scan_stats.truncated_by_scored_pair_cap = true;
    scan_stats.truncated_by_emitted_edge_cap = true;
    scan_stats.truncated_by_top_k = true;
    scan_stats.truncated_by_cap = true;

    let response = cluster_response(
        "/tmp/ws",
        None,
        ClusterSubstrate::Items,
        cluster_output_with_stats(scan_stats).into(),
        cluster_page(),
    )
    .expect("cluster response");

    let diagnostics = serde_json::to_value(&response.diagnostics).unwrap();
    let reasons = diagnostics
        .as_array()
        .expect("diagnostics array")
        .iter()
        .map(|diagnostic| diagnostic["reason"].as_str().expect("reason"))
        .collect::<Vec<_>>();
    assert_eq!(
        reasons,
        vec![
            "scored_pair_cap_reached",
            "emitted_edge_cap_reached",
            "top_k_cap_reached",
        ]
    );
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .contains("scored")
    );
    assert!(
        diagnostics[1]["message"]
            .as_str()
            .unwrap()
            .contains("emitted-edge")
    );
    assert!(
        diagnostics[2]["message"]
            .as_str()
            .unwrap()
            .contains("top-k")
    );
    // Each cap gives its value and counts as fields, and names only request fields.
    assert_eq!(diagnostics[0]["cap"]["request_field"], "max_scored_pairs");
    assert_eq!(diagnostics[0]["cap"]["kept"], 2);
    assert_eq!(diagnostics[1]["cap"]["request_field"], "max_emitted_edges");
    assert_eq!(diagnostics[2]["cap"]["name"], "top_k_per_node");
    assert_eq!(diagnostics[2]["cap"]["value"], 1);
    assert_eq!(diagnostics[2]["cap"]["request_field"], "top_k_per_node");
    assert_eq!(
        diagnostics[2]["actions"],
        serde_json::json!([
            "raise top_k_per_node (or set 0)",
            "raise threshold above 0.80",
            "set scope.crate_name",
            "set substrate: functions"
        ])
    );
    // On-point slice 6b (changed on purpose; report section 11, cut 16): the message names the
    // cap; `cap` gives its numbers and `actions` the fixes, so the message repeats neither.
    for diagnostic in diagnostics.as_array().unwrap() {
        let message = diagnostic["message"].as_str().unwrap();
        assert!(!message.contains("graph-similarity layer"), "{message}");
        assert!(!message.chars().any(|c| c.is_ascii_digit()), "{message}");
        assert!(!message.contains("raise "), "{message}");
    }
}

#[test]
fn a_cap_warning_does_not_advise_a_scope_that_the_request_already_sets() {
    let mut scan_stats = base_cluster_scan_stats();
    scan_stats.threshold_match_count = 1162;
    scan_stats.capped_edge_count = 1162;
    scan_stats.emitted_edge_count = 546;
    scan_stats.truncated_by_top_k = true;
    scan_stats.truncated_by_cap = true;
    let response = cluster_response(
        "/tmp/ws",
        Some(DiscoverScope {
            crate_name: Some("agent".to_string()),
            ..Default::default()
        }),
        ClusterSubstrate::Functions,
        cluster_output_with_stats(scan_stats).into(),
        cluster_page(),
    )
    .expect("cluster response");
    let diagnostics = serde_json::to_value(&response.diagnostics).unwrap();
    let warning = &diagnostics[0];
    assert_eq!(warning["reason"], "top_k_cap_reached");
    assert_eq!(
        warning["actions"],
        serde_json::json!([
            "raise top_k_per_node (or set 0)",
            "raise threshold above 0.80"
        ])
    );
    // On-point slice 6b (changed on purpose): the counts are in `cap` (kept 546 of 1162).
    assert_eq!(warning["cap"]["kept"], 546, "{warning:#}");
    assert_eq!(warning["cap"]["matched"], 1162, "{warning:#}");
    let message = warning["message"].as_str().unwrap();
    assert!(!message.contains("scope.crate_name"), "{message}");
    assert!(!message.contains("substrate"), "{message}");
}

#[tokio::test]
async fn cluster_estimate_only_returns_cost_estimate_without_item_embeddings() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_cluster_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    assert!(readiness.is_fresh());
    assert_eq!(readiness.embedded_items_for_profile, 0);
    assert_eq!(readiness.total_eligible_items, 2);

    let response = cluster(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        ClusterParams {
            substrate: ClusterSubstrate::Items,
            item_kind: None,
            include_trivial_kinds: None,
            scope: None,
            threshold: None,
            max_cluster_size: None,
            output_mode: None,
            purpose: None,
            top_k_per_node: None,
            cross_crate_only: None,
            embedding_profile: None,
            estimate_only: Some(true),
            max_scan_items: None,
            max_scored_pairs: None,
            max_emitted_edges: None,
            include_tests: None,
            include_examples: None,
            include_derived: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect("estimate-only cluster response");

    let diagnostics = serde_json::to_value(&response.diagnostics).unwrap();
    let kinds = diagnostics
        .as_array()
        .expect("diagnostics array")
        .iter()
        .map(|diagnostic| diagnostic["kind"].as_str().expect("kind"))
        .collect::<Vec<_>>();
    assert_eq!(kinds, vec!["cost_estimate"]);
    assert_eq!(diagnostics[0]["seed_count"], 2);
    assert_eq!(diagnostics[0]["candidate_pair_count"], 1);
    let work = response.work.expect("estimate-only work report");
    assert_eq!(work.status, ReadWorkStatus::Skipped);
    assert!(work.estimate_only);
    assert_eq!(work.scan_unit, "similarity_seed_items");
    assert_eq!(work.estimated_scan_items, Some(2));
    assert_eq!(work.estimated_candidate_pairs, Some(1));
    assert_eq!(work.scored_pairs, None);
}

#[tokio::test]
async fn cluster_max_scan_items_skips_before_item_embedding_readiness() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_cluster_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    assert!(readiness.is_fresh());
    assert_eq!(readiness.embedded_items_for_profile, 0);
    assert_eq!(readiness.total_eligible_items, 2);

    let response = cluster(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        ClusterParams {
            substrate: ClusterSubstrate::Items,
            item_kind: None,
            include_trivial_kinds: None,
            scope: None,
            threshold: None,
            max_cluster_size: None,
            output_mode: None,
            purpose: None,
            top_k_per_node: None,
            cross_crate_only: None,
            embedding_profile: None,
            estimate_only: None,
            max_scan_items: Some(1),
            max_scored_pairs: None,
            max_emitted_edges: None,
            include_tests: None,
            include_examples: None,
            include_derived: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect("max-scan cluster response");

    let diagnostics = serde_json::to_value(&response.diagnostics).unwrap();
    assert_eq!(
        rmc_tools_discover_model::discover::response::compute_response_facts(&response),
        rmc_tools_common::wire_shape::StatusFacts {
            answered: false,
            complete: true,
            exhaustive: false,
        }
    );
    assert_eq!(diagnostics[0]["kind"], "cost_warning");
    assert_eq!(diagnostics[0]["reason"], "scan_skipped_max_scan_items");
    assert_eq!(diagnostics[0]["seed_count"], 2);
    assert_eq!(diagnostics[0]["candidate_pair_count"], 1);
    let work = response.work.expect("max-scan work report");
    assert_eq!(work.status, ReadWorkStatus::Skipped);
    assert!(!work.estimate_only);
    assert_eq!(work.max_scan_items, Some(1));
    assert_eq!(work.reason, Some("max_scan_items"));
}

#[tokio::test]
async fn similar_to_estimate_only_skips_embedding_readiness_and_scan() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_cluster_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    assert_eq!(readiness.embedded_items_for_profile, 0);

    let response = similar_to(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        SimilarToParams {
            // On-point slice 1 (proposal 7.4.4, defect `04 I-2`): the anchor is resolved before
            // the estimate, so the preflight takes a real item (this test pinned the defect with
            // an anchor that did not resolve).
            anchor: NavigationTargetParams {
                qualified_name: Some("cluster_fixture::alpha".to_string()),
                file: None,
                byte_start: None,
                byte_end: None,
                line_start: None,
                line_end: None,
                node_id: None,
            },
            item_kind: None,
            threshold: None,
            max_results: Some(1),
            embedding_profile: None,
            estimate_only: Some(true),
            max_scan_items: Some(10),
            include_tests: None,
            include_examples: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect("similar_to estimate-only response");

    assert_eq!(
        rmc_tools_discover_model::discover::response::compute_response_facts(&response),
        rmc_tools_common::wire_shape::StatusFacts {
            answered: false,
            complete: true,
            exhaustive: false,
        }
    );
    let work = response.work.expect("similar_to work report");
    assert_eq!(work.status, ReadWorkStatus::Skipped);
    assert!(work.estimate_only);
    assert_eq!(work.scan_unit, "cached_embedding_items");
    // output-9 step 2: the estimate counts the items of the scope that the role filter admits
    // (the 2 synthetic items), not the cached embeddings (0 here): the scan reads those items.
    assert_eq!(work.estimated_scan_items, Some(2));
    assert_eq!(work.scanned_items, None);
}

#[tokio::test]
async fn similar_to_and_cluster_respect_item_kind_and_include_trivial_kinds_in_preflight() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_cluster_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    assert!(readiness.is_fresh());

    // The anchor resolves before the preflight (on-point slice 1, proposal 7.4.4).
    let anchor = || NavigationTargetParams {
        qualified_name: Some("cluster_fixture::alpha".to_string()),
        file: None,
        byte_start: None,
        byte_end: None,
        line_start: None,
        line_end: None,
        node_id: None,
    };

    // 1. similar_to: `item_kind: "struct"` narrows the 2 synthetic functions to 0 candidates.
    let similar_structs = similar_to(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        SimilarToParams {
            anchor: anchor(),
            item_kind: Some("struct".to_string()),
            threshold: None,
            max_results: Some(1),
            embedding_profile: None,
            estimate_only: Some(true),
            max_scan_items: Some(10),
            include_tests: None,
            include_examples: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect("similar_to struct preflight");
    assert_eq!(
        similar_structs.work.expect("work").estimated_scan_items,
        Some(0)
    );

    // 2. similar_to: unknown `item_kind` fails closed before preflight.
    let err = similar_to(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        SimilarToParams {
            anchor: anchor(),
            item_kind: Some("not_a_rust_kind".to_string()),
            threshold: None,
            max_results: Some(1),
            embedding_profile: None,
            estimate_only: Some(true),
            max_scan_items: Some(10),
            include_tests: None,
            include_examples: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect_err("unknown similar_to item_kind must fail closed");
    assert!(err.message.contains("not_a_rust_kind"), "{err:?}");

    // 3. cluster: `item_kind: "struct"` narrows the 2 synthetic functions to 0 seeds;
    //    `item_kind: "function"` + `include_trivial_kinds: Some(true)` keeps both seeds.
    let cluster_structs = cluster(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        ClusterParams {
            substrate: ClusterSubstrate::Items,
            item_kind: Some("struct".to_string()),
            include_trivial_kinds: Some(false),
            scope: None,
            threshold: None,
            max_cluster_size: None,
            output_mode: None,
            purpose: None,
            top_k_per_node: None,
            cross_crate_only: None,
            embedding_profile: None,
            estimate_only: Some(true),
            max_scan_items: None,
            max_scored_pairs: None,
            max_emitted_edges: None,
            include_tests: None,
            include_examples: None,
            include_derived: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect("cluster struct preflight");
    assert_eq!(
        cluster_structs.work.expect("work").estimated_scan_items,
        Some(0)
    );

    let cluster_fns = cluster(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        ClusterParams {
            substrate: ClusterSubstrate::Items,
            item_kind: Some("function".to_string()),
            include_trivial_kinds: Some(true),
            scope: None,
            threshold: None,
            max_cluster_size: None,
            output_mode: None,
            purpose: None,
            top_k_per_node: None,
            cross_crate_only: None,
            embedding_profile: None,
            estimate_only: Some(true),
            max_scan_items: None,
            max_scored_pairs: None,
            max_emitted_edges: None,
            include_tests: None,
            include_examples: None,
            include_derived: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect("cluster function + include_trivial_kinds preflight");
    assert_eq!(
        cluster_fns.work.expect("work").estimated_scan_items,
        Some(2)
    );

    // 4. cluster: unknown `item_kind` fails closed before preflight.
    let err = cluster(
        &workspace.display().to_string(),
        guard.workspace_root(),
        &workspace,
        &backend,
        &readiness,
        ClusterParams {
            substrate: ClusterSubstrate::Items,
            item_kind: Some("not_a_rust_kind".to_string()),
            include_trivial_kinds: None,
            scope: None,
            threshold: None,
            max_cluster_size: None,
            output_mode: None,
            purpose: None,
            top_k_per_node: None,
            cross_crate_only: None,
            embedding_profile: None,
            estimate_only: Some(true),
            max_scan_items: None,
            max_scored_pairs: None,
            max_emitted_edges: None,
            include_tests: None,
            include_examples: None,
            include_derived: None,
        },
        cluster_page(),
        None,
    )
    .await
    .expect_err("unknown cluster item_kind must fail closed");
    assert!(err.message.contains("not_a_rust_kind"), "{err:?}");
}

/// Step 2b (output-7): `similar_to` and `cluster` read the nodes and embeddings of their scope,
/// and a dropped declaration has neither. A miss over a scope with a dropped declaration is
/// `incomplete`; a miss over a complete scope stays `empty`.
#[test]
fn a_similarity_miss_over_dropped_declarations_is_incomplete() {
    use rmc_tools_common::wire_shape::StatusFacts;
    use rmc_tools_discover_model::discover::response::compute_response_facts;
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    let fixture = DeclarationsFixture::new("f1-similarity-modes");
    let snap = &fixture.snapshot;
    let status_of = |crate_name: Option<&str>| {
        let mut response = cluster_response(
            "/tmp/ws",
            None,
            ClusterSubstrate::Items,
            cluster_output_with_stats(base_cluster_scan_stats()).into(),
            cluster_page(),
        )
        .expect("cluster response");
        assert!(response.candidates.is_empty(), "{response:#?}");
        push_scope_declarations(
            &mut response,
            snap,
            crate_name,
            None,
            RoleFilter::PRODUCTION,
            "cluster",
            "rows",
        );
        compute_response_facts(&response)
    };
    let incomplete_miss = StatusFacts {
        answered: false,
        complete: false,
        exhaustive: true,
    };
    assert_eq!(status_of(Some("app")), incomplete_miss);
    assert_eq!(status_of(Some("tidy")), StatusFacts::of_word("empty"));
    // `similar_to` has no request scope: its neighbors come from every compilation.
    let mut similar = empty_response("similar_to", "/tmp/ws".to_string(), cluster_page());
    push_scope_declarations(
        &mut similar,
        snap,
        None,
        None,
        RoleFilter::PRODUCTION,
        "similar_to",
        "rows",
    );
    assert_eq!(compute_response_facts(&similar), incomplete_miss);
}

fn similarity_item(name: &str, start: u32) -> rmc_graph_query::model::SimilarityItem {
    rmc_graph_query::model::SimilarityItem {
        qualified_name: format!("app::{name}"),
        item_kind: Some("Fn".to_string()),
        file: Some("src/lib.rs".to_string()),
        span: Some((start, start + 10)),
        node_id: None,
    }
}

/// Step 11 (output-7): a cluster response gives each member one time (a candidate with its
/// `cluster_id`) and each cluster one time (`summary.clusters`, with no `label` that repeats the
/// representative). The aggregate rows keep only the scan facts, not a second member list, the
/// role counts, or the page.
#[test]
fn a_cluster_response_gives_each_member_and_cluster_once() {
    use rmc_graph_query::model::SimilarityCluster;
    let mut output = cluster_output_with_stats(base_cluster_scan_stats());
    output.output_mode = "clusters".to_string();
    output.pairs = None;
    output.total_cluster_count = 2;
    output.clusters = Some(vec![
        SimilarityCluster {
            members: vec![
                similarity_item("a", 0),
                similarity_item("b", 20),
                similarity_item("c", 40),
            ],
            avg_similarity: 0.95,
            min_similarity: 0.91,
            size: 3,
            truncated: false,
        },
        SimilarityCluster {
            members: vec![similarity_item("d", 60), similarity_item("e", 80)],
            avg_similarity: 0.97,
            min_similarity: 0.97,
            size: 2,
            truncated: false,
        },
    ]);
    let response = cluster_response(
        "/tmp/ws",
        None,
        ClusterSubstrate::Functions,
        output.into(),
        cluster_page(),
    )
    .expect("cluster response");
    let json = serde_json::to_value(&response).unwrap();
    let candidates = json["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 5, "{json:#}");
    for candidate in candidates {
        assert_eq!(candidate["item_kind"], "function", "{candidate:#}");
        assert!(candidate.get("node_kind").is_none(), "{candidate:#}");
        let details = candidate["details"].as_object().expect("details");
        let mut keys: Vec<_> = details.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["cluster_id", "role"], "{candidate:#}");
    }
    assert_eq!(candidates[3]["details"]["cluster_id"], 2);
    let clusters = json["summary"]["clusters"].as_array().expect("clusters");
    assert_eq!(clusters.len(), 2, "{json:#}");
    assert_eq!(
        clusters[0]["representative"],
        serde_json::json!({ "qualified_name": "app::a" })
    );
    assert_eq!(clusters[0]["member_count"], 3);
    assert!(
        clusters
            .iter()
            .all(|cluster| cluster.get("label").is_none()),
        "{json:#}"
    );
    let rows = &json["summary"]["structural_aggregate"]["rows"];
    for copied in [
        "clusters",
        "pairs",
        "excluded_by_role",
        "role_filter",
        "limit",
        "offset",
        "pair_count",
    ] {
        assert!(rows.get(copied).is_none(), "{copied}: {rows:#}");
    }
    assert_eq!(rows["total_cluster_count"], 2);
    assert_eq!(rows["output_mode"], "clusters");
    // output-9 step 8: each count one time. `work` gives the seeds, the pairs, the emitted edges,
    // and the caps, so the rows do not repeat them, and a scan that nothing cut has no
    // `scan_stats`.
    assert!(rows.get("seed_count").is_none(), "{rows:#}");
    assert!(rows.get("scan_stats").is_none(), "{rows:#}");
    // output-9 step 2: a member has no score of its own (the similarity is a value of its
    // cluster), so its match has no score and no score kind that promises one: an uninformative
    // match is not sent.
    for candidate in candidates {
        assert!(candidate.get("match").is_none(), "{candidate:#}");
    }
    assert!(json["summary"].get("mode_metadata").is_none(), "{json:#}");
}

/// output-9 step 2: a cluster scan in which no scored pair reaches the threshold gives the best
/// pair below it in `summary.mode_metadata.best_below_threshold`, as `similar_to` does, so that
/// the caller can choose a threshold that keeps pairs.
#[test]
fn a_cluster_scan_with_no_pair_gives_the_best_pair_below_the_threshold() {
    use rmc_graph_query::model::SimilarityPair;
    let mut stats = base_cluster_scan_stats();
    stats.scored_pair_count = 6;
    let mut output = cluster_output_with_stats(stats);
    output.threshold = 0.94;
    output.best_below_threshold = Some(SimilarityPair {
        a: similarity_item("a", 0),
        b: similarity_item("b", 20),
        similarity: 0.912_345,
    });
    let response = cluster_response(
        "/tmp/ws",
        None,
        ClusterSubstrate::Functions,
        output.into(),
        cluster_page(),
    )
    .expect("cluster response");
    let json = serde_json::to_value(&response).unwrap();
    let best = &json["summary"]["mode_metadata"]["best_below_threshold"];
    assert_eq!(best["score"], 0.9123, "{json:#}");
    assert_eq!(best["a"]["qualified_name"], "app::a");
    assert_eq!(best["b"]["qualified_name"], "app::b");
    assert_eq!(best["b"]["file"], "src/lib.rs");
    assert!(best["a"].get("item_kind").is_none(), "{best:#}");
    assert_eq!(best["below_threshold"], 6);
}

/// Step 11 (output-7): a pairs response gives one candidate for each pair: the row is side `a`,
/// `match.score` is the similarity, and `details.other` is side `b` with its site and role.
#[test]
fn a_pairs_response_gives_one_row_for_each_pair() {
    use rmc_graph_query::model::SimilarityPair;
    let mut output = cluster_output_with_stats(base_cluster_scan_stats());
    output.total_pair_count = 2;
    output.pairs = Some(vec![
        SimilarityPair {
            a: similarity_item("a", 0),
            b: similarity_item("b", 20),
            similarity: 0.981,
        },
        SimilarityPair {
            a: similarity_item("c", 40),
            b: similarity_item("d", 60),
            similarity: 0.93,
        },
    ]);
    let response = cluster_response(
        "/tmp/ws",
        None,
        ClusterSubstrate::Functions,
        output.into(),
        cluster_page(),
    )
    .expect("pairs response");
    assert_eq!(response.list_meta.total_match_count, 2);
    let json = serde_json::to_value(&response).unwrap();
    let candidates = json["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 2, "{json:#}");
    assert_eq!(candidates[0]["qualified_name"], "app::a");
    assert_eq!(candidates[0]["match"]["score"], 0.981);
    assert!(
        candidates[0]["details"].get("pair_side").is_none(),
        "{json:#}"
    );
    assert!(
        candidates[0]["details"].get("similarity").is_none(),
        "{json:#}"
    );
    let other = &candidates[0]["details"]["other"];
    assert_eq!(other["qualified_name"], "app::b");
    assert_eq!(other["file"], "src/lib.rs");
    assert_eq!(other["role"], "unknown");
    assert!(other.get("item_kind").is_none(), "{other:#}");
    assert!(
        json["summary"]["structural_aggregate"]["rows"]
            .get("pairs")
            .is_none()
    );
}

/// Step 11 (output-7): the `similar_to` anchor and threshold are the same for every row, so
/// they are in `summary.mode_metadata` one time.
#[test]
fn similar_to_metadata_gives_the_anchor_and_the_threshold_once() {
    let metadata = similar_to_metadata("app::anchor", 0.9);
    assert_eq!(
        metadata,
        serde_json::json!({"anchor": {"qualified_name": "app::anchor"}, "threshold": 0.9})
    );
}

fn node_hit(name: &str, score: f32) -> NodeHit {
    NodeHit {
        node_id: synthetic_node_id(9),
        qualified_name: name.to_string(),
        item_kind: None,
        file: "src/lib.rs".to_string(),
        span: (10, 20),
        score,
        role: CodeRole::Production,
    }
}

#[test]
fn a_threshold_that_removes_every_neighbor_gives_the_best_one() {
    let hits = vec![
        node_hit("a::low", 0.5),
        node_hit("a::best", 0.894),
        node_hit("a::mid", 0.7),
    ];
    let (kept, best) = split_by_threshold(hits.clone(), 0.9);
    assert!(kept.is_empty());
    assert_eq!(
        best,
        Some(BestBelowThreshold {
            score: round_score(0.894),
            qualified_name: "a::best".to_string(),
            file: "src/lib.rs".to_string(),
            byte_start: 10,
            byte_end: 20,
            below_threshold: 3,
        })
    );
    // A threshold that keeps a neighbor gives no best-below value.
    let (kept, best) = split_by_threshold(hits, 0.6);
    assert_eq!(kept.len(), 2);
    assert_eq!(best, None);
    // No neighbor at all: nothing to report.
    let (kept, best) = split_by_threshold(Vec::new(), 0.9);
    assert!(kept.is_empty() && best.is_none());
}

/// kNN fix 5.1: a `similar_to` read ranks the nearest 50 neighbors, whatever the page, or
/// `offset + limit` for a deeper page, up to 500. `max_results` sets the read, and it never grows.
#[test]
fn a_similar_to_read_ranks_one_list_and_grows_only_for_deep_pages() {
    let page = |offset, limit| ListPage {
        offset,
        limit,
        summary: false,
    };
    let read = |size, grows| SimilarToRead { size, grows };
    assert_eq!(SimilarToRead::for_page(None, page(0, 3)), read(50, true));
    assert_eq!(SimilarToRead::for_page(None, page(3, 3)), read(50, true));
    assert_eq!(SimilarToRead::for_page(None, page(40, 20)), read(60, true));
    assert_eq!(
        SimilarToRead::for_page(None, page(490, 20)),
        read(500, false)
    );
    assert_eq!(SimilarToRead::for_page(Some(7), page(0, 3)), read(7, false));
}

/// kNN fix 5.1: the read asks for one row more than it keeps. It was cut when that row passes the
/// threshold; a row past it under the threshold proves the list complete.
#[test]
fn a_similar_to_read_is_cut_only_when_a_neighbor_past_it_passes_the_threshold() {
    let read = SimilarToRead {
        size: 2,
        grows: true,
    };
    let hits = vec![
        node_hit("a::first", 0.9),
        node_hit("a::second", 0.8),
        node_hit("a::third", 0.7),
    ];
    let (kept, capped) = read.keep(hits.clone(), 0.5);
    let names: Vec<&str> = kept.iter().map(|hit| hit.qualified_name.as_str()).collect();
    assert_eq!(names, ["a::first", "a::second"]);
    assert!(capped);
    let (kept, capped) = read.keep(hits.clone(), 0.75);
    assert_eq!(kept.len(), 2);
    assert!(!capped, "the third row is under the threshold");
    let (kept, capped) = read.keep(hits[..2].to_vec(), 0.0);
    assert_eq!(kept.len(), 2);
    assert!(!capped, "no row past the read");
}

/// kNN fix 5.1: the page meta. A cut read gives a lower-bound total; its last page has a next page
/// only when a deeper read can add rows.
#[test]
fn a_cut_similar_to_list_has_a_next_page_only_when_its_read_can_grow() {
    let meta = |offset, returned| ListMeta {
        total_match_count: 6,
        offset,
        limit: 3,
        summary: false,
        returned_match_count: returned,
        ..ListMeta::default()
    };
    let grows = SimilarToRead {
        size: 6,
        grows: true,
    };
    let fixed = SimilarToRead {
        size: 6,
        grows: false,
    };
    let first = fixed.list_meta(meta(0, 3), true);
    assert_eq!(first.has_more, Some(true), "rows 4 to 6 follow");
    assert_eq!(first.total_is_lower_bound, Some(true));
    let last = grows.list_meta(meta(3, 3), true);
    assert_eq!(
        (last.has_more, last.total_is_lower_bound),
        (Some(true), Some(true))
    );
    let last = fixed.list_meta(meta(3, 3), true);
    assert_eq!(
        (last.has_more, last.total_is_lower_bound),
        (Some(false), Some(true))
    );
    let done = grows.list_meta(meta(3, 3), false);
    assert_eq!(
        (done.has_more, done.total_is_lower_bound),
        (Some(false), None)
    );
}

/// kNN fix 5.2: `similar_to` accepts `"any"` (trimmed, case-insensitive) to disable default
/// kind-family filtering, accepts explicit item kinds, and refuses unknown values with `"any"`
/// listed in `accepted`.
#[test]
fn similar_to_item_kind_parsing_accepts_any_explicit_kinds_and_refuses_unknown() {
    assert_eq!(
        parse_similar_to_item_kind(None).unwrap(),
        RequestedItemKind::Default
    );
    for raw in ["any", "ANY", " Any "] {
        assert_eq!(
            parse_similar_to_item_kind(Some(raw)).unwrap(),
            RequestedItemKind::Any,
            "{raw}"
        );
    }
    assert_eq!(
        parse_similar_to_item_kind(Some("function")).unwrap(),
        RequestedItemKind::Only(ItemKind::Function)
    );
    assert_eq!(
        parse_similar_to_item_kind(Some("enum_variant")).unwrap(),
        RequestedItemKind::Only(ItemKind::EnumVariant)
    );
    let err = parse_similar_to_item_kind(Some("bogus")).unwrap_err();
    let data = err.data.expect("error data");
    assert_eq!(data["kind"], "unknown_value");
    assert_eq!(data["field"], "request.params.item_kind");
    let accepted: Vec<&str> = data["accepted"]
        .as_array()
        .expect("accepted")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert_eq!(accepted.first(), Some(&"any"), "{accepted:?}");
    assert!(accepted.contains(&"function"), "{accepted:?}");
    // Other callers using `parse_item_kind_filter` still refuse `"any"`.
    assert!(crate::response::parse_item_kind_filter(Some("any")).is_err());
}

/// kNN fix 5.2: when `item_kind` is omitted, `similar_to` defaults to the anchor's kind family
/// (callable for functions/methods/assoc functions, type for structs/enums/unions/traits/type
/// aliases, and unfiltered for everything else). Explicit `item_kind` or `"any"` disables the
/// default family and emits no default-filter notice.
#[test]
fn similar_to_resolves_anchor_kind_family_and_respects_any_and_explicit_overrides() {
    let callables = vec![
        ItemKind::Function,
        ItemKind::Method,
        ItemKind::AssocFunction,
    ];
    let types = vec![
        ItemKind::Struct,
        ItemKind::Enum,
        ItemKind::Union,
        ItemKind::Trait,
        ItemKind::TypeAlias,
    ];
    for kind in &callables {
        assert_eq!(
            resolve_similar_to_kind_filter(RequestedItemKind::Default, Some(*kind)),
            (Some(callables.clone()), Some(AnchorKindFamily::Callable)),
            "{kind:?}"
        );
    }
    for kind in &types {
        assert_eq!(
            resolve_similar_to_kind_filter(RequestedItemKind::Default, Some(*kind)),
            (Some(types.clone()), Some(AnchorKindFamily::Type)),
            "{kind:?}"
        );
    }
    for kind in [
        None,
        Some(ItemKind::Const),
        Some(ItemKind::Static),
        Some(ItemKind::EnumVariant),
        Some(ItemKind::MacroDef),
        Some(ItemKind::AssocConst),
        Some(ItemKind::AssocType),
        Some(ItemKind::ForeignType),
    ] {
        assert_eq!(
            resolve_similar_to_kind_filter(RequestedItemKind::Default, kind),
            (None, None),
            "{kind:?}"
        );
    }
    assert_eq!(
        resolve_similar_to_kind_filter(RequestedItemKind::Any, Some(ItemKind::Function)),
        (None, None)
    );
    assert_eq!(
        resolve_similar_to_kind_filter(
            RequestedItemKind::Only(ItemKind::Struct),
            Some(ItemKind::Function),
        ),
        (Some(vec![ItemKind::Struct]), None)
    );
    let notice = default_kind_family_notice(Some(AnchorKindFamily::Callable)).expect("notice");
    let json = serde_json::to_value(&notice).expect("serialize");
    assert_eq!(json["kind"], "request_notice");
    assert_eq!(json["notice"], "default_applied");
    assert_eq!(json["field"], "request.params.item_kind");
    assert_eq!(json["applied"]["family"], "callable");
    assert_eq!(
        json["applied"]["item_kinds"],
        serde_json::json!(["function", "method", "assoc_function"])
    );
    assert!(
        json["message"]
            .as_str()
            .is_some_and(|text| text.contains("callable") && text.contains("any")),
        "{json:#}"
    );
    assert!(default_kind_family_notice(None).is_none());
}

/// output-9 step 8: the scan counters give each count one time. A cap that cut the scan keeps
/// the counters that show the cut; the counts that `work` gives stay out.
#[test]
fn cluster_scan_stats_keep_only_the_counts_that_work_does_not_give() {
    let mut stats = base_cluster_scan_stats();
    stats.threshold_match_count = 6;
    stats.capped_edge_count = 4;
    stats.emitted_edge_count = 4;
    stats.truncated_by_top_k = true;
    stats.truncated_by_cap = true;
    let map = cluster_scan_stats(&stats).expect("stats");
    assert_eq!(map["threshold_match_count"], 6, "{map:#?}");
    assert_eq!(map["top_k_per_node"], 20, "{map:#?}");
    assert_eq!(map["truncated_by_top_k"], true, "{map:#?}");
    for copied in [
        "candidate_pair_count",
        "scored_pair_count",
        "emitted_edge_count",
        "max_scored_pairs",
        "max_emitted_edges",
        "capped_edge_count",
        "unscored_pair_count",
        "truncated_by_scored_pair_cap",
        "include_trivial_kinds",
    ] {
        assert!(!map.contains_key(copied), "{copied}: {map:#?}");
    }
    assert!(
        cluster_scan_stats(&base_cluster_scan_stats())
            .expect("stats")
            .is_empty()
    );
}

/// On-point slice 5 (defects `01 I-8`, `04 I-5`): the member rows of every cluster are one list,
/// which `offset` and `limit` page (the limit counted members and the offset whole clusters, and
/// the page after the first kept every row of the run: this test pinned that and was changed
/// with the fix). A cluster keeps its place in the whole list as its `cluster_id`, and
/// `summary.clusters` gives each cluster with a row on the page.
#[test]
fn cluster_pages_count_member_rows_and_keep_cluster_ids() {
    use rmc_graph_query::model::SimilarityCluster;
    let cluster = |names: &[(&str, u32)], similarity: f32| SimilarityCluster {
        members: names
            .iter()
            .map(|(name, start)| similarity_item(name, *start))
            .collect(),
        avg_similarity: similarity,
        min_similarity: similarity,
        size: names.len(),
        truncated: false,
    };
    let all = vec![
        cluster(&[("a", 10), ("b", 20), ("c", 30)], 0.99),
        cluster(&[("d", 40), ("e", 50)], 0.95),
        cluster(&[("f", 60), ("g", 70)], 0.93),
    ];
    let page_of = |offset: usize, limit: usize| {
        let mut output = cluster_output_with_stats(base_cluster_scan_stats());
        output.pairs = None;
        output.clusters = Some(all.clone());
        let page = ListPage {
            offset,
            limit,
            summary: false,
        };
        cluster_response(
            "/tmp/ws",
            None,
            ClusterSubstrate::Functions,
            output.into(),
            page,
        )
        .expect("cluster response")
    };
    // Rows 3..5: c (cluster 1) and d, e (cluster 2).
    let response = page_of(2, 3);
    let json = serde_json::to_value(&response).unwrap();
    let rows = json["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|row| {
            (
                row["qualified_name"].as_str().unwrap().to_string(),
                row["details"]["cluster_id"].as_u64().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            ("app::c".to_string(), 1),
            ("app::d".to_string(), 2),
            ("app::e".to_string(), 2)
        ],
        "{json:#}"
    );
    let clusters = json["summary"]["clusters"].as_array().expect("clusters");
    assert_eq!(clusters.len(), 2, "{json:#}");
    assert_eq!(clusters[1]["cluster_id"], 2, "{json:#}");
    assert_eq!(clusters[0]["member_count"], 3, "{json:#}");
    assert_eq!(response.list_meta.total_match_count, 7);
    assert_eq!(response.list_meta.returned_match_count, 3);
    assert_eq!(response.list_meta.offset, 2);
    assert_eq!(response.list_meta.has_more, Some(true));
    // The last page says no more rows exist; a page past the end is empty.
    assert_eq!(page_of(5, 10).list_meta.has_more, Some(false));
    assert!(page_of(7, 10).candidates.is_empty());
}

/// On-point slice 5 (defect `01 I-9`): a pair's rank continues from the page offset.
#[test]
fn a_pair_rank_continues_from_the_page_offset() {
    use rmc_graph_query::model::SimilarityPair;
    let mut output = cluster_output_with_stats(base_cluster_scan_stats());
    output.total_pair_count = 5;
    output.pairs = Some(vec![SimilarityPair {
        a: similarity_item("c", 40),
        b: similarity_item("d", 60),
        similarity: 0.93,
    }]);
    let page = ListPage {
        offset: 3,
        limit: 1,
        summary: false,
    };
    let response = cluster_response(
        "/tmp/ws",
        None,
        ClusterSubstrate::Functions,
        output.into(),
        page,
    )
    .expect("pairs response");
    assert_eq!(response.candidates[0].match_info.rank, 4);
    assert_eq!(response.list_meta.has_more, Some(true));
}

#[test]
fn cluster_response_explains_oversized_cluster_drops_and_suppresses_misleading_best_below() {
    use rmc_graph_query::model::SimilarityPair;
    use rmc_graph_similarity::OversizedClusterDropStats;
    use rmc_tools_common::wire_shape::StatusFacts;
    use rmc_tools_discover_model::discover::response::compute_response_facts;

    let mut stats = base_cluster_scan_stats();
    stats.candidate_pair_count = 2556;
    stats.scored_pair_count = 2556;
    stats.threshold_match_count = 776;
    stats.capped_edge_count = 776;
    stats.emitted_edge_count = 460;
    let mut output = cluster_output_with_stats(stats);
    output.output_mode = "clusters".to_string();
    output.threshold = 0.75;
    output.total_pair_count = 460;
    output.total_cluster_count = 0;
    output.pairs = None;
    output.clusters = Some(Vec::new());
    output.best_below_threshold = Some(SimilarityPair {
        a: similarity_item("outlier", 0),
        b: similarity_item("other", 20),
        similarity: 0.72,
    });
    let mut run = SemanticOverlapsRun::from(output);
    run.baseline_threshold = Some(0.94);
    run.oversized_cluster_drops = OversizedClusterDropStats {
        max_cluster_size: 15,
        dropped_oversized_cluster_count: 1,
        dropped_oversized_member_count: 65,
        largest_dropped_cluster_size: 65,
    };

    let response = cluster_response(
        "/tmp/ws",
        Some(DiscoverScope {
            crate_name: Some("locomotion".to_string()),
            ..Default::default()
        }),
        ClusterSubstrate::Functions,
        run,
        cluster_page(),
    )
    .expect("cluster response");

    assert_eq!(
        compute_response_facts(&response),
        StatusFacts {
            answered: false,
            complete: true,
            exhaustive: false,
        }
    );
    let json = serde_json::to_value(&response).unwrap();
    let scan_stats = &json["summary"]["structural_aggregate"]["rows"]["scan_stats"];
    assert_eq!(scan_stats["max_cluster_size"], 15, "{json:#}");
    assert_eq!(scan_stats["dropped_oversized_cluster_count"], 1, "{json:#}");
    assert_eq!(scan_stats["dropped_oversized_member_count"], 65, "{json:#}");
    assert_eq!(scan_stats["largest_dropped_cluster_size"], 65, "{json:#}");
    assert!(
        json["summary"].get("mode_metadata").is_none(),
        "best_below_threshold must be suppressed when all clusters were dropped: {json:#}"
    );
    let warning = json["diagnostics"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["reason"] == "cluster_size_cap_reached")
        })
        .unwrap_or_else(|| panic!("expected cluster_size_cap_reached warning: {json:#}"));
    assert_eq!(warning["kind"], "cost_warning");
    assert_eq!(warning["cap"]["name"], "max_cluster_size");
    assert_eq!(warning["cap"]["value"], 15);
    assert_eq!(warning["cap"]["request_field"], "max_cluster_size");
    assert_eq!(warning["cap"]["kept"], 0);
    assert_eq!(warning["cap"]["matched"], 1);
    assert!(
        warning["message"]
            .as_str()
            .is_some_and(|text| text.contains("max_cluster_size") && text.contains("no clusters")),
        "{warning:#}"
    );
    assert_eq!(
        warning["actions"],
        serde_json::json!([
            "raise threshold above 0.75 (profile baseline is 0.94)",
            "raise max_cluster_size to at least 65 (or set 0 to disable)",
            "set output_mode: pairs"
        ])
    );
}

/// End-to-end tests on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`), with Voyage-profile vectors from the
/// deterministic mock embedder of `rmc_tools_test_support::on_point_fixture` (no network call,
/// no paid call).
mod on_point {
    use crate::params::{DiscoverParams, DiscoverRequest};
    use rmc_graph_model::{NodeId, NodeKind};
    use rmc_runtime::project_paths::ProjectPaths;
    use rmc_tools_test_support::on_point_fixture::{
        MockOpenRouter, OnPoint, VOYAGE_PROFILE, off_runtime, on_point, v2_flat_json,
    };
    use serde_json::{Value, json};
    use std::sync::OnceLock;

    /// The shared fixture, with a vector for every item under the Voyage profile.
    fn embedded() -> &'static OnPoint {
        static EMBEDDED: OnceLock<usize> = OnceLock::new();
        let fixture = on_point();
        EMBEDDED.get_or_init(|| off_runtime(|| embed(fixture)));
        fixture
    }

    /// Embed every item of the fixture through the mock server, as `workspace prepare` with
    /// `embed_items` does (`rmc-tools-lifecycle/src/graph_core_build.rs`).
    fn embed(fixture: &OnPoint) -> usize {
        let _openrouter = MockOpenRouter::start();
        let backend = fixture
            .resolve_backend(Some(VOYAGE_PROFILE))
            .expect("voyage");
        let generator =
            rmc_engine_embeddings::EmbeddingGenerator::with_backend(backend).expect("generator");
        let snapshot = fixture.snapshot();
        let rtxn = snapshot.read_txn().expect("read txn");
        let items: Vec<NodeId> = rtxn
            .nodes()
            .expect("nodes")
            .map(|entry| entry.expect("node"))
            .filter(|(_, node)| {
                node.kind == NodeKind::Item && node.file.is_some() && node.span.is_some()
            })
            .map(|(id, _)| id)
            .collect();
        drop(rtxn);
        let prepared =
            rmc_graph_similarity::prepare_embeddings_for(&snapshot, &items, generator.backend())
                .expect("prepare embeddings");
        let resolved = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(rmc_graph_similarity::embed_prepared_embeddings(
                prepared, &generator,
            ))
            .expect("embed through the mock server");
        rmc_graph_similarity::write_embedding_cache(
            &snapshot,
            &resolved.embedder_version,
            &resolved.writes,
        )
        .expect("write the embedding cache");
        resolved.embeddings.len()
    }

    /// One `discover` call on the embedded fixture: the wire `request` object, run through the
    /// mode handlers of this crate as `rmc-tools-discover/src/discover.rs` runs them. The mock
    /// OpenRouter server stands in for the provider during the call.
    fn discover(request: Value) -> Value {
        discover_args(json!({ "request": request }))
    }

    /// [`discover`] with top-level keys next to `request` (`offset`, `limit`, ...).
    fn discover_args(mut arguments: Value) -> Value {
        let fixture = embedded();
        let _openrouter = MockOpenRouter::start();
        arguments["workspace"] = Value::from(fixture.directory());
        let params: DiscoverParams = match serde_json::from_value(arguments) {
            Ok(params) => params,
            Err(error) => {
                return json!({ "error": { "code": -32602, "message": error.to_string() } });
            }
        };
        let profile = match &params.request {
            DiscoverRequest::SimilarTo(params) => params.embedding_profile.clone(),
            DiscoverRequest::Cluster(params) => params.embedding_profile.clone(),
            other => panic!("not a similarity mode: {other:?}"),
        };
        let directory = fixture.directory();
        let backend = match fixture.resolve_backend(profile.as_deref()) {
            Ok(backend) => backend,
            Err(message) => return json!({ "error": { "code": -32602, "message": message } }),
        };
        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let guard = fixture.guard();
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        let page = crate::response::list_page(&params.pagination);
        let root = guard.workspace_root();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let response = runtime.block_on(async {
            match params.request {
                DiscoverRequest::SimilarTo(params) => {
                    super::similar_to(
                        &directory,
                        root,
                        fixture.root(),
                        &backend,
                        &readiness,
                        params,
                        page,
                        None,
                    )
                    .await
                }
                DiscoverRequest::Cluster(params) => {
                    super::cluster(
                        &directory,
                        root,
                        fixture.root(),
                        &backend,
                        &readiness,
                        params,
                        page,
                        None,
                    )
                    .await
                }
                _ => unreachable!(),
            }
        });
        v2_flat_json(response.and_then(|mut response| {
            crate::discover::response::finalize_response(&mut response, std::time::Instant::now());
            crate::response::json_result_with_lines(&response, readiness.snapshot)
        }))
    }

    fn similar_to(mut params: Value) -> Value {
        params["embedding_profile"] = Value::from(VOYAGE_PROFILE);
        discover(json!({ "mode": "similar_to", "params": params }))
    }

    /// One `cluster` page: `offset` and `limit` are the top-level paging keys.
    fn cluster(mut params: Value, offset: u64, limit: u64) -> Value {
        params["embedding_profile"] = Value::from(VOYAGE_PROFILE);
        discover_args(json!({
            "offset": offset,
            "limit": limit,
            "request": { "mode": "cluster", "params": params },
        }))
    }

    fn names(response: &Value) -> Vec<String> {
        response["candidates"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The `(qualified name, cluster_id)` of each row of a cluster page.
    fn cluster_rows(response: &Value) -> Vec<(String, Value)> {
        response["candidates"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        (
                            row["qualified_name"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            row["details"]["cluster_id"].clone(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn clusters_of(rows: &[(String, Value)]) -> Vec<Vec<String>> {
        let mut clusters: Vec<(Value, Vec<String>)> = Vec::new();
        for (name, id) in rows {
            match clusters.last_mut() {
                Some((last, members)) if last == id => members.push(name.clone()),
                _ => clusters.push((id.clone(), vec![name.clone()])),
            }
        }
        clusters.into_iter().map(|(_, members)| members).collect()
    }

    fn workspace_clusters() -> Value {
        json!({ "substrate": "items", "output_mode": "clusters" })
    }

    #[test]
    fn positive_the_mock_family_is_the_nearest_neighbourhood() {
        let response = similar_to(json!({
            "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" }
        }));
        let mut first: Vec<String> = names(&response).into_iter().take(3).collect();
        first.sort();
        assert_eq!(
            first,
            [
                "coord_tools::requests::CoordPauseAgent::new",
                "coord_tools::requests::CoordSendMessage::new",
                "coord_tools::requests::CoordWakeAgent::new",
            ],
            "{response:#}"
        );
    }

    #[test]
    fn positive_a_workspace_cluster_keeps_the_test_seeds() {
        let response = cluster(
            json!({ "substrate": "functions", "include_tests": true }),
            0,
            50,
        );
        let rows = names(&response);
        assert!(
            rows.iter()
                .any(|row| row == "coord_tools::tests::raw_parts_round_trip"),
            "{response:#}"
        );
    }

    #[test]
    fn defect_04_i_2_estimate_only_refuses_an_unknown_anchor() {
        let response = similar_to(json!({
            "anchor": { "qualified_name": "coord_tools::missing" }, "estimate_only": true
        }));
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
    }

    #[test]
    fn defect_08_i_14_estimate_only_gives_no_scan_size_for_a_missing_anchor() {
        let response = similar_to(json!({
            "anchor": { "qualified_name": "store::transcript::missing_record" },
            "estimate_only": true,
            "max_results": 5,
        }));
        assert!(
            response["work"].is_null(),
            "no estimate for a missing anchor: {response:#}"
        );
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
    }

    #[test]
    fn defect_0a_04_11_the_anchor_is_checked_before_the_scan_cap() {
        let response = similar_to(json!({
            "anchor": { "qualified_name": "coord_tools::missing" }, "max_scan_items": 1
        }));
        assert_ne!(response["status"], "partial", "{response:#}");
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
    }

    /// On-point slice 1 (proposals 3 and 7.7.7): `cluster` scopes by crate only, so a module scope
    /// is refused, not dropped; a crate written with `-` gets its `_` name.
    #[test]
    fn positive_cluster_refuses_a_module_scope_and_names_a_hyphenated_crate() {
        let module = cluster(
            json!({
                "substrate": "items",
                "scope": { "crate_name": "coord_tools", "module": "coord_tools::requests" },
            }),
            0,
            50,
        );
        assert_eq!(module["error"]["code"], -32602, "{module:#}");
        assert!(
            module["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("scope.module")),
            "{module:#}"
        );
        let hyphen = cluster(
            json!({ "substrate": "items", "scope": { "crate_name": "coord-tools" } }),
            0,
            50,
        );
        assert_eq!(hyphen["error"]["code"], -32602, "{hyphen:#}");
        assert!(
            hyphen["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("coord_tools")),
            "{hyphen:#}"
        );
    }

    /// On-point slice 1 (defect `04 I-12`, proposal 7.8): a refused `similar_to` scan carries a
    /// `cost_warning` that names the cap and the actions that let it scan.
    #[test]
    fn defect_04_i_12_a_refused_scan_says_how_to_scan() {
        let response = similar_to(json!({
            "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
            "max_scan_items": 1,
        }));
        assert_eq!(
            response["status"],
            json!({ "answered": false, "complete": true, "exhaustive": false }),
            "{response:#}"
        );
        let warning = response["diagnostics"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == "cost_warning"))
            .unwrap_or_else(|| panic!("a cost_warning: {response:#}"))
            .clone();
        assert_eq!(warning["cap"]["name"], "max_scan_items", "{warning:#}");
        assert_eq!(warning["cap"]["value"], 1, "{warning:#}");
        assert!(
            warning["actions"]
                .as_array()
                .is_some_and(|actions| actions.iter().any(|action| action
                    .as_str()
                    .is_some_and(|text| text.contains("max_scan_items")))),
            "{warning:#}"
        );
    }

    #[test]
    fn defect_0a_08_8_estimate_only_refuses_an_empty_anchor() {
        let response = similar_to(json!({
            "anchor": { "qualified_name": "" }, "estimate_only": true
        }));
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
    }

    #[test]
    fn defect_04_i_3_a_crate_scope_keeps_the_test_seeds() {
        let response = cluster(
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "coord_tools" },
                "include_tests": true,
            }),
            0,
            50,
        );
        let rows = names(&response);
        for test in ["raw_parts_round_trip", "send_message_has_a_description"] {
            let name = format!("coord_tools::tests::{test}");
            assert!(rows.contains(&name), "{name}: {response:#}");
        }
    }

    #[test]
    fn defect_01_i_8_cluster_pages_count_one_unit_and_keep_their_ids() {
        let full = cluster_rows(&cluster(workspace_clusters(), 0, 50));
        let clusters = clusters_of(&full);
        assert!(clusters.len() >= 3, "{full:#?}");
        let second = cluster_rows(&cluster(workspace_clusters(), 1, 1));
        let first_three = cluster_rows(&cluster(workspace_clusters(), 0, 3));
        let second_names: Vec<String> = second.iter().map(|(name, _)| name.clone()).collect();
        // offset and limit count clusters, or both count members.
        let by_clusters = second_names == clusters[1] && clusters_of(&first_three).len() == 3;
        let by_members = second_names == [full[1].0.clone()] && first_three.len() == 3;
        assert!(
            by_clusters || by_members,
            "page (1, 1): {second:#?}; page (0, 3): {first_three:#?}"
        );
        // A row keeps the cluster_id that it has in the whole list.
        for (name, id) in &second {
            let whole = full.iter().find(|(row, _)| row == name).map(|(_, id)| id);
            assert_eq!(Some(id), whole, "{name}");
        }
    }

    #[test]
    fn defect_01_i_9_pair_ranks_continue_on_page_two() {
        // On-point slice 6b (changed on purpose; proposal 12, no row echo): a row's rank is not
        // sent; it is `page.offset` + its index + 1, so page two continues at 4, 5, 6.
        let pairs = json!({ "substrate": "items", "output_mode": "pairs" });
        let page = cluster(pairs.clone(), 3, 3);
        let rows = page["candidates"].as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), 3, "{page:#}");
        assert_eq!(page["page"]["offset"], 3, "{page:#}");
        assert!(
            rows.iter().all(|row| row["match"].get("rank").is_none()),
            "{page:#}"
        );
        // The rows are the 4th to the 6th rows of the whole list.
        let whole = cluster(pairs, 0, 6);
        let names = |rows: &[Value]| {
            rows.iter()
                .map(|row| row["qualified_name"].clone())
                .collect::<Vec<_>>()
        };
        let whole_rows = whole["candidates"].as_array().cloned().unwrap_or_default();
        assert_eq!(names(&rows), names(&whole_rows[3..]), "{whole:#}");
    }

    #[test]
    fn defect_04_i_4_unclustered_request_structs_are_explained() {
        // Mock vectors: the request structs score 0.91 to each other (below the 0.94 baseline);
        // ShutdownAgentTool and SendMessageTool form a struct cluster; Task is like nothing.
        let response = cluster(
            json!({
                "substrate": "items",
                "item_kind": "struct",
                "scope": { "crate_name": "coord_tools" },
            }),
            0,
            50,
        );
        let rows = names(&response);
        assert!(
            !rows.iter().any(|row| row == "coord_tools::requests::Task"),
            "{response:#}"
        );
        let requests = [
            "CoordShutdownAgent",
            "CoordSendMessage",
            "CoordWakeAgent",
            "CoordPauseAgent",
        ];
        let clustered = requests
            .iter()
            .all(|name| rows.contains(&format!("coord_tools::requests::{name}")));
        let best = response["summary"]["mode_metadata"]["best_below_threshold"].clone();
        let mut said = response["diagnostics"].to_string();
        if let Some(metadata) = response["summary"]["mode_metadata"].as_object() {
            for (key, value) in metadata {
                if key != "best_below_threshold" {
                    said.push_str(&value.to_string());
                }
            }
        }
        let explained =
            best["score"].as_f64().is_some_and(|score| score >= 0.9) && said.contains("item_kind");
        assert!(
            clustered || explained,
            "the request structs are clustered, or the best pair below the threshold is given and \
             the response says that item_kind limits the edges: {response:#}"
        );
    }

    #[test]
    fn defect_08_i_5_name_errors_give_the_field_path_and_candidates() {
        // The private `concat!` function is an anchor (slice 4 fixes its node).
        let anchor = similar_to(json!({
            "anchor": { "qualified_name": "coord_tools::shutdown_agent::build_def" }
        }));
        assert!(anchor["error"].is_null(), "{anchor:#}");
        // A name that does not resolve: the field path and candidates.
        let miss = similar_to(json!({
            "anchor": { "qualified_name": "coord_tools::shutdown_agent::build_deff" }
        }));
        let error = miss["error"].to_string();
        assert!(error.contains("anchor"), "the field path: {miss:#}");
        assert!(
            miss["error"]["data"]["candidates"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "candidates: {miss:#}"
        );
        // A crate written with a hyphen: an invalid-params error with the underscore name.
        let hyphen = cluster(
            json!({ "substrate": "items", "scope": { "crate_name": "coord-tools" } }),
            0,
            50,
        );
        assert_eq!(hyphen["error"]["code"], -32602, "{hyphen:#}");
        assert!(
            hyphen["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("coord_tools")),
            "{hyphen:#}"
        );
    }

    /// One `similar_to` page of the `CoordShutdownAgent::new` anchor: `offset` and `limit` are the
    /// top-level paging keys.
    fn similar_page(mut params: Value, offset: u64, limit: u64) -> Value {
        params["anchor"] =
            json!({ "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" });
        params["embedding_profile"] = Value::from(VOYAGE_PROFILE);
        discover_args(json!({
            "offset": offset,
            "limit": limit,
            "request": { "mode": "similar_to", "params": params },
        }))
    }

    /// kNN fix 5.1 (output-11 review issue I-2): `similar_to` pages one ranked list. Page 2 with
    /// `limit: 3` gives ranks 4 to 6 of one call with `limit: 10`; `total` counts the whole list,
    /// not the page; `has_more` is true until the last page. The read used to be `offset + limit`
    /// rows, so `total` equalled `limit` with `has_more: false`.
    #[test]
    fn knn_5_1_similar_to_page_two_continues_page_one() {
        let whole = similar_page(json!({}), 0, 10);
        let whole_names = names(&whole);
        assert_eq!(whole_names.len(), 10, "{whole:#}");
        let second = similar_page(json!({}), 3, 3);
        assert_eq!(names(&second), whole_names[3..6], "{second:#}");
        // The true list: every neighbor of the anchor in the fixture, read in one call.
        let every = similar_page(json!({ "max_results": 500 }), 0, 500);
        let list = names(&every).len();
        assert!(
            list > 10,
            "the fixture has more than 10 neighbors: {every:#}"
        );
        let expected_total = list.min(super::SIMILAR_TO_FETCH);
        for page in [&whole, &second] {
            assert_eq!(page["page"]["total"], expected_total, "{page:#}");
            assert_eq!(page["page"]["has_more"], true, "{page:#}");
        }
        let lower_bound = list > super::SIMILAR_TO_FETCH;
        assert_eq!(
            second["page"]["total_is_lower_bound"].as_bool() == Some(true),
            lower_bound,
            "{second:#}"
        );
        // The last page of the list says so.
        let last_offset = (expected_total - 3) as u64;
        let last = similar_page(json!({}), last_offset, 3);
        assert_eq!(names(&last).len(), 3, "{last:#}");
        assert_eq!(last["page"]["has_more"], lower_bound, "{last:#}");
    }

    /// kNN fix 5.1: `max_results` cuts the list. Its total is then a lower bound, and its last
    /// page has no next page, because a deeper page reads the same list.
    #[test]
    fn knn_5_1_a_max_results_list_is_a_lower_bound_with_no_page_past_it() {
        let first = similar_page(json!({ "max_results": 4 }), 0, 2);
        assert_eq!(names(&first).len(), 2, "{first:#}");
        assert_eq!(first["page"]["total"], 4, "{first:#}");
        assert_eq!(first["page"]["total_is_lower_bound"], true, "{first:#}");
        assert_eq!(first["page"]["has_more"], true, "{first:#}");
        assert!(
            first["summary"]["mode_metadata"]["total_bound"]
                .as_str()
                .is_some_and(|text| text.contains('4')),
            "{first:#}"
        );
        let last = similar_page(json!({ "max_results": 4 }), 2, 2);
        assert_eq!(names(&last).len(), 2, "{last:#}");
        assert_eq!(last["page"]["has_more"], false, "{last:#}");
        assert_eq!(last["page"]["total_is_lower_bound"], true, "{last:#}");
    }

    /// On-point slice 6c (proposal 7.8: a signature in every row): a `similar_to` row is a lookup
    /// row. It gives its `signature` (the declaration header that names the item) and its first
    /// doc line, `doc`, and no `preview`; `summary: true` keeps the signature and drops the doc.
    #[test]
    fn a_similar_item_gives_its_signature_and_doc_line_like_a_lookup_row() {
        let anchor = json!({ "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" });
        let response = similar_to(json!({ "anchor": anchor.clone() }));
        let rows = response["candidates"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(rows.len() >= 3, "{response:#}");
        for row in &rows {
            let name = row["qualified_name"].as_str().unwrap_or_default();
            let last = name.rsplit("::").next().unwrap_or_default();
            let signature = row["signature"].as_str().unwrap_or_default();
            assert!(
                !signature.is_empty() && signature.contains(last),
                "the signature names {name}: {row:#}"
            );
            assert!(row.get("preview").is_none(), "no preview: {row:#}");
            if let Some(doc) = row.get("doc") {
                let doc = doc.as_str().unwrap_or_default();
                assert!(!doc.is_empty() && !doc.starts_with("///"), "{row:#}");
            }
        }
        let summary = discover_args(json!({
            "summary": true,
            "request": { "mode": "similar_to", "params": {
                "anchor": anchor, "embedding_profile": VOYAGE_PROFILE,
            } },
        }));
        let summary_rows = summary["candidates"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(summary_rows.len(), rows.len(), "{summary:#}");
        for row in &summary_rows {
            assert!(
                row["signature"].is_string(),
                "summary keeps the signature: {row:#}"
            );
            assert!(row.get("doc").is_none(), "summary drops the doc: {row:#}");
        }
    }

    fn default_kind_notice(response: &Value) -> Option<Value> {
        response["diagnostics"]
            .as_array()?
            .iter()
            .find(|row| {
                row["kind"] == "request_notice"
                    && row["notice"] == "default_applied"
                    && row["field"] == "request.params.item_kind"
            })
            .cloned()
    }

    fn item_kinds(response: &Value) -> Vec<String> {
        response["candidates"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["item_kind"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// kNN fix 5.2: a callable anchor defaults to callable-family neighbors only (no structs,
    /// enums, enum variants, or consts) and emits the `default_applied` notice. Passing
    /// `item_kind: "any"` turns off the default filter, brings back mixed kinds, and omits the
    /// notice. `estimate_only` uses the same default scope and emits the same notice.
    #[test]
    fn knn_5_2_callable_anchor_defaults_to_callable_family_and_any_disables_it() {
        let anchor = json!({ "qualified_name": "config::paths::data_dir" });
        let default = similar_to(json!({ "anchor": anchor.clone() }));
        let default_kinds = item_kinds(&default);
        assert!(!default_kinds.is_empty(), "{default:#}");
        for kind in &default_kinds {
            assert!(
                matches!(kind.as_str(), "function" | "method" | "assoc_function"),
                "expected callable kind, got `{kind}`: {default:#}"
            );
        }
        let notice = default_kind_notice(&default)
            .unwrap_or_else(|| panic!("expected default_applied notice: {default:#}"));
        assert_eq!(notice["applied"]["family"], "callable", "{notice:#}");
        assert!(
            notice["message"]
                .as_str()
                .is_some_and(|text| text.contains("any")),
            "{notice:#}"
        );

        let any = similar_to(json!({ "anchor": anchor.clone(), "item_kind": "ANY" }));
        assert!(
            default_kind_notice(&any).is_none(),
            "item_kind=any emits no default_applied notice: {any:#}"
        );
        let any_kinds = item_kinds(&any);
        assert!(
            any_kinds
                .iter()
                .any(|kind| !matches!(kind.as_str(), "function" | "method" | "assoc_function")),
            "item_kind=any returns non-callable neighbors too: {any_kinds:?}"
        );

        // `estimate_only` reflects the narrowed default family scope vs `item_kind: "any"`.
        let est_default = similar_to(json!({ "anchor": anchor.clone(), "estimate_only": true }));
        let est_any = similar_to(json!({
            "anchor": anchor,
            "item_kind": "any",
            "estimate_only": true,
        }));
        let default_count = est_default["work"]["estimated_scan_items"]
            .as_u64()
            .expect("default estimate");
        let any_count = est_any["work"]["estimated_scan_items"]
            .as_u64()
            .expect("any estimate");
        assert!(
            default_count < any_count,
            "callable family ({default_count}) should be smaller than any ({any_count})"
        );
        assert_eq!(
            default_kind_notice(&est_default).expect("estimate notice")["applied"]["family"],
            "callable"
        );
        assert!(default_kind_notice(&est_any).is_none());
    }

    /// kNN fix 5.2: a type anchor defaults to type-family neighbors only (struct, enum, union,
    /// trait, type_alias) and emits the `default_applied` notice; an anchor outside the callable
    /// and type families (such as a `const`) applies no default filter and emits no notice.
    #[test]
    fn knn_5_2_type_anchor_defaults_to_type_family_and_const_anchor_is_unfiltered() {
        let type_resp = similar_to(json!({
            "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent" },
        }));
        let type_kinds = item_kinds(&type_resp);
        assert!(!type_kinds.is_empty(), "{type_resp:#}");
        for kind in &type_kinds {
            assert!(
                matches!(
                    kind.as_str(),
                    "struct" | "enum" | "union" | "trait" | "type_alias"
                ),
                "expected type-family kind, got `{kind}`: {type_resp:#}"
            );
        }
        let notice = default_kind_notice(&type_resp)
            .unwrap_or_else(|| panic!("expected default_applied notice: {type_resp:#}"));
        assert_eq!(notice["applied"]["family"], "type", "{notice:#}");

        let const_resp = similar_to(json!({
            "anchor": { "qualified_name": "config::paths::STORE_DIR_ENV" },
        }));
        assert!(
            default_kind_notice(&const_resp).is_none(),
            "const anchor applies no default filter: {const_resp:#}"
        );
        let const_kinds = item_kinds(&const_resp);
        assert!(
            const_kinds.iter().any(|kind| kind != "const"),
            "const anchor searches all kinds by default: {const_kinds:?}"
        );
    }

    /// kNN fix 5.4: every `similar_to` row carries `match.strength` (`strong | related | weak`)
    /// alongside `match.score`, and page 2 (`offset: 3, limit: 3`) assigns the exact same
    /// `match.strength` to ranks 4–6 as `limit: 10`.
    #[test]
    fn knn_5_4_similar_to_rows_carry_page_invariant_match_strength() {
        let whole = similar_page(json!({}), 0, 10);
        let rows = whole["candidates"].as_array().expect("candidates");
        assert_eq!(rows.len(), 10, "{whole:#}");
        let mut whole_strengths = Vec::with_capacity(rows.len());
        for row in rows {
            assert!(
                row["match"]["score"].is_f64(),
                "raw score must stay intact: {row:#}"
            );
            let strength = row["match"]["strength"]
                .as_str()
                .unwrap_or_else(|| panic!("every similar_to row has match.strength: {row:#}"));
            assert!(
                matches!(strength, "strong" | "related" | "weak"),
                "unexpected match.strength `{strength}`: {row:#}"
            );
            whole_strengths.push((
                row["qualified_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                strength.to_owned(),
            ));
        }

        let page2 = similar_page(json!({}), 3, 3);
        let page2_rows = page2["candidates"].as_array().expect("page 2 candidates");
        assert_eq!(page2_rows.len(), 3, "{page2:#}");
        let page2_strengths: Vec<(String, String)> = page2_rows
            .iter()
            .map(|row| {
                (
                    row["qualified_name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    row["match"]["strength"]
                        .as_str()
                        .expect("page 2 match.strength")
                        .to_owned(),
                )
            })
            .collect();
        assert_eq!(
            page2_strengths,
            whole_strengths[3..6],
            "page 2 strengths must match ranks 4..6 of limit=10"
        );
        let expected_bands = json!({
            "scale": "code_to_code_cosine",
            "strong_min": 0.93,
            "related_min": 0.88,
        });
        assert_eq!(
            whole["summary"]["mode_metadata"]["strength_bands"], expected_bands,
            "{whole:#}"
        );
        assert_eq!(
            page2["summary"]["mode_metadata"]["strength_bands"], expected_bands,
            "{page2:#}"
        );
    }

    #[test]
    fn issue_01_oversized_cluster_drop_explains_empty_result_and_recovers_via_cap_or_pairs() {
        let query = |max_cluster_size: u64, output_mode: &str| {
            cluster(
                json!({
                    "substrate": "items",
                    "scope": { "crate_name": "coord_tools" },
                    "threshold": 0.5,
                    "max_cluster_size": max_cluster_size,
                    "output_mode": output_mode,
                }),
                0,
                50,
            )
        };
        let cap_warning = |resp: &Value| {
            resp["diagnostics"]
                .as_array()?
                .iter()
                .find(|row| row["reason"] == "cluster_size_cap_reached")
                .cloned()
        };

        let dropped = query(1, "clusters");
        let scan_stats = &dropped["summary"]["structural_aggregate"]["rows"]["scan_stats"];
        let largest = scan_stats["largest_dropped_cluster_size"]
            .as_u64()
            .unwrap_or_else(|| panic!("largest_dropped_cluster_size: {dropped:#}"));
        assert!(largest > 1, "{dropped:#}");
        assert_eq!(scan_stats["max_cluster_size"], 1, "{dropped:#}");
        assert!(scan_stats["dropped_oversized_cluster_count"].as_u64() >= Some(1));
        assert!(scan_stats["dropped_oversized_member_count"].as_u64() >= Some(largest));
        assert_eq!(
            dropped["status"],
            json!({ "answered": false, "complete": true, "exhaustive": false }),
            "{dropped:#}"
        );
        assert!(dropped["candidates"].as_array().is_some_and(Vec::is_empty));
        assert!(
            dropped["summary"]["mode_metadata"]
                .get("best_below_threshold")
                .is_none(),
            "best_below_threshold suppressed when all clusters dropped: {dropped:#}"
        );
        assert_eq!(dropped["work"]["scan"], "capped", "{dropped:#}");
        assert!(dropped["work"]["emitted_edges"].as_u64() > Some(0));
        let warning = cap_warning(&dropped).expect("cluster_size_cap_reached warning");
        let actions = warning["actions"].to_string();
        assert!(
            actions.contains("raise threshold above 0.50 (profile baseline is 0.94)")
                && actions.contains(&format!("raise max_cluster_size to at least {largest}"))
                && actions.contains("set output_mode: pairs"),
            "{warning:#}"
        );

        let ok = json!({ "answered": true, "complete": true, "exhaustive": true });
        for recovered in [query(largest, "clusters"), query(1, "pairs")] {
            assert_eq!(recovered["status"], ok, "{recovered:#}");
            assert!(cap_warning(&recovered).is_none(), "{recovered:#}");
        }
    }

    /// Issue 35: `cluster` under a metered `cached_only` profile skips `OpenRouterEmbedder`
    /// construction completely when item vectors are cached and succeeds offline with
    /// `OPENROUTER_API_KEY` unset and an unreachable base URL.
    #[test]
    fn issue_35_cluster_cached_only_succeeds_offline_without_api_key() {
        use rmc_tools_test_support::OfflineOpenRouterGuard;

        let fixture = embedded();
        let _offline = OfflineOpenRouterGuard::new();

        let backend = fixture
            .resolve_backend(Some(VOYAGE_PROFILE))
            .expect("voyage");
        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let guard = fixture.guard();
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        assert_eq!(
            readiness.embedded_items_for_profile, readiness.total_eligible_items,
            "fixture must have 100% cached item embeddings (missing == 0)"
        );
        let search_cache = rmc_runtime::SearchRuntimeCache::new();
        let params: crate::params::ClusterParams = serde_json::from_value(json!({
            "substrate": "functions",
            "embedding_profile": VOYAGE_PROFILE,
        }))
        .expect("cluster params");
        let page = crate::response::ListPage {
            offset: 0,
            limit: 50,
            summary: false,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let response = rt
            .block_on(super::cluster(
                &fixture.directory(),
                guard.workspace_root(),
                fixture.root(),
                &backend,
                &readiness,
                params,
                page,
                Some(&search_cache),
            ))
            .expect("cached_only cluster must succeed offline without OPENROUTER_API_KEY");
        assert!(
            !response.candidates.is_empty(),
            "offline cluster must return cached clusters"
        );
        assert!(
            search_cache.is_empty(),
            "cached_only cluster must not construct or cache an embedding generator: {:?}",
            search_cache.status()
        );
        let metadata = response
            .summary
            .as_ref()
            .and_then(|summary| summary.mode_metadata.as_ref())
            .expect("cluster mode_metadata");
        assert_eq!(metadata["vectors"], "cached_only", "{metadata:#}");
    }
}

/// kNN fix 5.4: `SimilarToStrengthBands` calibrates code-to-code boundaries per embedding profile
/// (`openrouter-voyage-code-4`: 0.93 / 0.88; `local-cpu-small`: 0.80 / 0.75; Qwen3 / default API:
/// 0.85 / 0.80) and classifies exact boundary and non-finite scores deterministically.
#[test]
fn knn_5_4_similar_to_strength_bands_cover_voyage_bge_and_default_profiles() {
    use rmc_tools_test_support::on_point_fixture::{VOYAGE_PROFILE, test_profile_backend};

    let voyage = test_profile_backend(VOYAGE_PROFILE);
    assert!((voyage.family_threshold().unwrap() - 0.955).abs() < 1e-6);
    let voyage_bands = SimilarToStrengthBands::for_backend(&voyage);
    assert_eq!(voyage_bands.strong_milli, 930);
    assert_eq!(voyage_bands.related_milli, 880);
    assert_eq!(voyage_bands.classify(0.985), MatchStrength::Strong);
    assert_eq!(voyage_bands.classify(0.93), MatchStrength::Strong);
    assert_eq!(voyage_bands.classify(0.9299), MatchStrength::Related);
    assert_eq!(voyage_bands.classify(0.88), MatchStrength::Related);
    assert_eq!(voyage_bands.classify(0.8799), MatchStrength::Weak);
    assert_eq!(voyage_bands.classify(f32::NAN), MatchStrength::Weak);
    assert_eq!(
        voyage_bands.classify(f32::NEG_INFINITY),
        MatchStrength::Weak
    );

    let bge = EmbeddingBackend::from_profile_name("local-cpu-small").expect("bge");
    let bge_bands = SimilarToStrengthBands::for_backend(&bge);
    assert_eq!(bge_bands.strong_milli, 800);
    assert_eq!(bge_bands.related_milli, 750);
    assert_eq!(bge_bands.classify(0.80), MatchStrength::Strong);
    assert_eq!(bge_bands.classify(0.7999), MatchStrength::Related);
    assert_eq!(bge_bands.classify(0.75), MatchStrength::Related);
    assert_eq!(bge_bands.classify(0.7499), MatchStrength::Weak);

    for (profile, backend) in [
        (
            "local-gpu-small",
            EmbeddingBackend::from_profile_name("local-gpu-small").expect("gpu"),
        ),
        (
            "openrouter-qwen3-8b",
            test_profile_backend("openrouter-qwen3-8b"),
        ),
    ] {
        let bands = SimilarToStrengthBands::for_backend(&backend);
        assert_eq!(bands.strong_milli, 850, "{profile}");
        assert_eq!(bands.related_milli, 800, "{profile}");
        assert_eq!(bands.classify(0.85), MatchStrength::Strong, "{profile}");
        assert_eq!(bands.classify(0.8499), MatchStrength::Related, "{profile}");
        assert_eq!(bands.classify(0.80), MatchStrength::Related, "{profile}");
        assert_eq!(bands.classify(0.7999), MatchStrength::Weak, "{profile}");
    }
}

/// Issue 02: `SimilarToStrengthBands::to_metadata_value` exposes the active profile's exact
/// code-to-code cosine cutoffs so callers see why `0.8248` is `weak` under Voyage (`0.88`/`0.93`)
/// while `strong` under `local-cpu-small` (`0.75`/`0.80`).
#[test]
fn issue_02_similar_to_strength_bands_metadata_matches_active_profile() {
    let voyage = rmc_tools_test_support::on_point_fixture::test_profile_backend(
        rmc_tools_test_support::on_point_fixture::VOYAGE_PROFILE,
    );
    let voyage_bands = SimilarToStrengthBands::for_backend(&voyage);
    assert_eq!(
        voyage_bands.to_metadata_value(),
        serde_json::json!({
            "scale": "code_to_code_cosine",
            "strong_min": 0.93,
            "related_min": 0.88,
        })
    );
    assert_eq!(voyage_bands.classify(0.8248), MatchStrength::Weak);
    assert_eq!(voyage_bands.classify(0.8171), MatchStrength::Weak);

    let bge = EmbeddingBackend::from_profile_name("local-cpu-small").expect("bge");
    let bge_bands = SimilarToStrengthBands::for_backend(&bge);
    assert_eq!(
        bge_bands.to_metadata_value(),
        serde_json::json!({
            "scale": "code_to_code_cosine",
            "strong_min": 0.8,
            "related_min": 0.75,
        })
    );
    assert_eq!(bge_bands.classify(0.8248), MatchStrength::Strong);

    let qwen = EmbeddingBackend::from_profile_name("local-gpu-small").expect("qwen");
    assert_eq!(
        SimilarToStrengthBands::for_backend(&qwen).to_metadata_value(),
        serde_json::json!({
            "scale": "code_to_code_cosine",
            "strong_min": 0.85,
            "related_min": 0.8,
        })
    );
}

#[test]
fn issue_07_cluster_crate_scope_does_not_leak_prefix_sibling_declarations() {
    use rmc_tools_test_support::declarations_fixture::{APP_DROPPED, DeclarationsFixture};
    let manifest =
        |name: &str| format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2021'\n");
    let (loco_toml, avian_toml) = (manifest("locomotion"), manifest("locomotion_avian"));
    let files = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['locomotion', 'locomotion_avian']\nresolver = '2'\n",
        ),
        ("locomotion/Cargo.toml", loco_toml.as_str()),
        ("locomotion/src/lib.rs", "pub fn step() {}\n"),
        ("locomotion_avian/Cargo.toml", avian_toml.as_str()),
        ("locomotion_avian/src/lib.rs", APP_DROPPED),
    ];
    let fixture = DeclarationsFixture::with_files("issue-07-cluster-prefix-scope", &files);
    let scope_for = |crate_name: &str| {
        let mut resp = empty_response("cluster", "/ws".to_string(), cluster_page());
        push_scope_declarations(
            &mut resp,
            &fixture.snapshot,
            Some(crate_name),
            None,
            RoleFilter::PRODUCTION,
            "cluster",
            "rows",
        );
        resp.diagnostics.into_iter().find_map(|d| match d {
            DiscoverDiagnostic::DeclarationsIncomplete {
                scope,
                incomplete_crates,
                ..
            } => Some((scope, incomplete_crates)),
            _ => None,
        })
    };

    assert!(scope_for("locomotion").is_none());
    let (scope, crates) = scope_for("locomotion_avian").expect("locomotion_avian gap");
    assert_eq!(scope, "crate locomotion_avian");
    assert_eq!(crates, ["locomotion_avian"]);
}

#[tokio::test]
async fn issue_21_similar_to_rejects_non_item_anchors_with_wrong_node_kind() {
    use rmc_runtime::readiness::{Bm25State, Readiness, SnapshotState};
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['app']\nresolver = '2'\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "app/src/lib.rs",
            "// crate root header\npub mod sub;\npub fn anchor_fn() {}\n",
        ),
        ("app/src/sub.rs", "pub fn sub_fn() {}\n"),
    ];
    let fixture = DeclarationsFixture::with_files("issue-21-similar-to-mod", FILES);
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    let readiness = Readiness {
        snapshot: Some(&fixture.snapshot),
        snapshot_state: SnapshotState::Fresh,
        embedded_items_for_profile: 0,
        total_eligible_items: 2,
        bm25_available: false,
        bm25_state: Bm25State::Missing,
        diagnostics: Vec::new(),
    };
    let dir = fixture.root().display().to_string();
    let anchors = [
        NavigationTargetParams {
            file: Some("app/src/lib.rs".to_owned()),
            line_start: Some(2),
            line_end: Some(2),
            ..Default::default()
        },
        NavigationTargetParams {
            file: Some("app/src/lib.rs".to_owned()),
            line_start: Some(1),
            line_end: Some(1),
            ..Default::default()
        },
        NavigationTargetParams {
            qualified_name: Some("app::sub".to_owned()),
            ..Default::default()
        },
    ];
    for anchor in anchors {
        for estimate_only in [true, false] {
            let err = similar_to(
                &dir,
                fixture.snapshot.workspace(),
                fixture.root(),
                &backend,
                &readiness,
                SimilarToParams {
                    anchor: anchor.clone(),
                    item_kind: None,
                    threshold: None,
                    max_results: Some(5),
                    embedding_profile: None,
                    estimate_only: Some(estimate_only),
                    max_scan_items: Some(10),
                    include_tests: None,
                    include_examples: None,
                },
                cluster_page(),
                None,
            )
            .await
            .expect_err("non-item anchor must be rejected");
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            let data = err.data.as_ref().expect("structured error data");
            assert_eq!(data["kind"], "wrong_node_kind", "{err:?}");
            assert_eq!(data["field"], "request.params.anchor", "{err:?}");
            assert!(
                err.message.contains("similar_to requires an item anchor"),
                "{}",
                err.message
            );
        }
    }
}
