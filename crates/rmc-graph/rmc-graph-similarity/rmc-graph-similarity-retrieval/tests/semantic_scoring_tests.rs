use super::super::tests::{
    for_each_seed_pair, nid, scoring_request, scoring_request_for_purpose, seed_ctx, split_seed_ctx,
};
use super::super::{DEFAULT_MAX_SCORED_PAIRS, ItemKind, NodeKind, Purpose};
use super::*;

#[test]
fn purpose_duplicate_pairs_uses_high_threshold_and_surfaces_exact_first() {
    // Seeds a..d. a/b are an exact content-hash match (==1.0). a/c is a
    // high-but-not-exact cosine pair that clears 0.95. c/d is only ~0.94,
    // below the duplicate_pairs floor, so it must be excluded.
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [7; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [7; 16], vec![0.2, 0.98]),
        seed_ctx(3, "crate::c", 10, [3; 16], vec![0.98, 0.20]),
        seed_ctx(4, "crate::d", 10, [4; 16], vec![0.80, 0.60]),
    ];
    // Baseline 0.80 => duplicate_pairs floor resolves to 0.95.
    let request = scoring_request_for_purpose(seeds, Purpose::DuplicatePairs, 0.80);
    assert_eq!(request.threshold, 0.95);
    assert_eq!(request.output_mode, "pairs");

    let output = score_semantic_overlaps(request);
    assert_eq!(output.threshold, 0.95);
    assert_eq!(output.output_mode, "pairs");
    let pairs = output
        .pairs
        .as_ref()
        .expect("duplicate_pairs => pairs output");
    assert!(output.clusters.is_none());

    // Only pairs >= 0.95 survive: (a,b)==1.0 exact and (a,c)~0.96.
    assert_eq!(pairs.len(), 2, "pairs = {pairs:?}");
    // Exact content-hash match is surfaced first.
    assert_eq!(pairs[0].similarity, 1.0);
    let first: std::collections::HashSet<&str> = [
        pairs[0].a.qualified_name.as_str(),
        pairs[0].b.qualified_name.as_str(),
    ]
    .into_iter()
    .collect();
    assert!(first.contains("crate::a") && first.contains("crate::b"));
    // The sub-0.95 (c,d) pair was dropped by the high threshold.
    for pair in pairs {
        assert!(pair.similarity >= 0.95);
        let names = (
            pair.a.qualified_name.as_str(),
            pair.b.qualified_name.as_str(),
        );
        assert_ne!(names, ("crate::c", "crate::d"));
    }
}

#[test]
fn purpose_families_enforces_min_size_three_and_cohesion_floor() {
    // Two connected components, both internally tight (every edge well above
    // the 0.80 cohesion floor):
    //  - a/b/c are mutually ~0.998 -> a size-3 family that must survive.
    //  - f/g are ~0.9998 but only TWO members -> dropped by min size >= 3.
    // All cross edges (a-f, etc.) are ~0.1-0.18, below the 0.75 family edge
    // threshold, so the two components never connect.
    let seeds = vec![
        // tight trio a,b,c
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.00, 0.00]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![0.999, 0.045]),
        seed_ctx(3, "crate::c", 10, [3; 16], vec![0.998, 0.063]),
        // pair f,g — high enough to be edges but only two members
        seed_ctx(6, "crate::f", 10, [6; 16], vec![0.10, 0.995]),
        seed_ctx(7, "crate::g", 10, [7; 16], vec![0.12, 0.992]),
    ];
    // Baseline 0.80 => families threshold resolves to 0.80, cohesion floor 0.80.
    let request = scoring_request_for_purpose(seeds, Purpose::Families, 0.80);
    assert!((request.threshold - 0.80).abs() < 1e-6);
    assert_eq!(request.min_cluster_size, 3);
    assert_eq!(request.cohesion_floor, Some(0.80));
    assert_eq!(request.output_mode, "clusters");

    let output = score_semantic_overlaps(request);
    assert_eq!(output.output_mode, "clusters");
    assert!(output.pairs.is_none());
    let clusters = output
        .clusters
        .as_ref()
        .expect("families => clusters output");

    // The f/g 2-node component is dropped by min size >= 3; only the
    // a/b/c trio remains.
    assert_eq!(clusters.len(), 1, "clusters = {clusters:?}");
    assert_eq!(clusters[0].size, 3);
    let members: std::collections::HashSet<&str> = clusters[0]
        .members
        .iter()
        .map(|m| m.qualified_name.as_str())
        .collect();
    assert!(members.contains("crate::a"));
    assert!(members.contains("crate::b"));
    assert!(members.contains("crate::c"));
    // Every retained cluster respects the cohesion floor.
    assert!(clusters[0].min_similarity >= 0.80);
}

#[test]
fn purpose_families_cohesion_floor_prunes_chained_cluster() {
    // a-b is a tight ~0.985 pair. c chains onto b through a single weak edge
    // cos(b,c) ~0.821 that clears the lowered 0.80 family edge threshold (so
    // the union-find merges a/b/c into one size-3 component) while cos(a,c)
    // ~0.712 is below it (c attaches only via b — true single-linkage chain).
    // The cohesion floor sits at the model BASELINE 0.85, above the 0.821
    // chaining edge, so the cluster's min_similarity (0.821) < floor and the
    // whole family is pruned. This is exactly the case the floor exists for:
    // the 0.05 relaxation must not glue a family together through one weak link.
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.000, 0.000]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![0.985, 0.170]),
        seed_ctx(3, "crate::c", 10, [3; 16], vec![0.710, 0.700]),
    ];
    // Baseline 0.85 => family edge threshold 0.85, cohesion floor 0.85; even when
    // explicitly lowered to 0.80 so (b,c) enters the graph, complete-linkage refuses
    // to merge {a,b} with c because (a,c) is absent.
    let request = scoring_request_for_purpose(seeds.clone(), Purpose::Families, 0.85);
    assert!((request.threshold - 0.85).abs() < 1e-6);
    assert_eq!(request.cohesion_floor, Some(0.85));
    let default_out = score_semantic_overlaps(request);
    assert!(default_out.clusters.unwrap().is_empty());

    let mut lowered = scoring_request_for_purpose(seeds, Purpose::Families, 0.85);
    lowered.threshold = 0.80;
    lowered.cohesion_floor = Some(0.80);
    let clusters = score_semantic_overlaps(lowered).clusters.unwrap();
    assert!(
        clusters.is_empty(),
        "complete-linkage must refuse single-linkage chain; got {clusters:?}"
    );
}

#[test]
fn purpose_none_preserves_legacy_clusters_default() {
    // No purpose => exactly the historical default: clusters output, the
    // passed (baseline) threshold, min size 2, no cohesion floor. A 2-node
    // component must survive.
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![0.999, 0.045]),
    ];
    let request = scoring_request(seeds, "clusters");
    assert_eq!(request.min_cluster_size, MIN_CLUSTER_SIZE_DEFAULT);
    assert_eq!(request.cohesion_floor, None);
    assert!(!request.surface_exact_first);

    let output = score_semantic_overlaps(request);
    let clusters = output.clusters.as_ref().unwrap();
    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0].size, 2, "legacy min size is 2");
}

#[test]
fn build_clusters_min_size_three_drops_pairs() {
    // Same edge set the legacy test uses, but min_cluster_size = 3 must drop
    // the 2-node {d,e} group and keep only the 3-node {a,b,c} group.
    let a = nid(1);
    let b = nid(2);
    let c = nid(3);
    let d = nid(4);
    let e = nid(5);
    let edges = vec![(a, b, 0.90), (b, c, 0.85), (d, e, 0.95)];
    let lookup = |id: NodeId| {
        Some(SimilarityItem {
            qualified_name: format!("n_{}", id.as_bytes()[0]),
            item_kind: Some("Fn".to_string()),
            file: Some("x.rs".to_string()),
            span: Some((0, 0)),
            node_id: Some(id),
        })
    };

    let clusters = build_clusters(&edges, 50, 3, lookup);

    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0].size, 3);
    // min_cluster_size below the floor of 2 is clamped up (never < 2).
    let edges2 = vec![(a, b, 0.90), (d, e, 0.95)];
    let lookup2 = |id: NodeId| {
        Some(SimilarityItem {
            qualified_name: format!("n_{}", id.as_bytes()[0]),
            item_kind: None,
            file: None,
            span: None,
            node_id: Some(id),
        })
    };
    let clamped = build_clusters(&edges2, 50, 0, lookup2);
    assert_eq!(clamped.len(), 2, "min size 0 clamps to 2, both pairs kept");
}

#[test]
fn cross_crate_pair_iteration_skips_same_crate_pairs() {
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![0.9, 0.1]),
        seed_ctx(3, "other::c", 11, [3; 16], vec![0.0, 1.0]),
    ];
    let mut pairs = Vec::new();

    for_each_seed_pair(&seeds, true, |a, b| {
        let left = seeds[a].id;
        let right = seeds[b].id;
        if left.as_bytes() < right.as_bytes() {
            pairs.push((left, right));
        } else {
            pairs.push((right, left));
        }
    });

    assert_eq!(pairs.len(), 2);
    assert!(pairs.contains(&(nid(1), nid(3))));
    assert!(pairs.contains(&(nid(2), nid(3))));
    assert!(!pairs.contains(&(nid(1), nid(2))));
}

#[test]
fn semantic_overlap_cost_estimate_uses_cross_crate_pair_buckets() {
    let seeds: Vec<(NodeId, Node)> = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![0.9, 0.1]),
        seed_ctx(3, "other::c", 11, [3; 16], vec![0.0, 1.0]),
    ]
    .into_iter()
    .map(|seed| (seed.id, seed.node))
    .collect();

    let all_pairs = estimate_seed_cost(&seeds, false);
    assert_eq!(all_pairs.seed_count, 3);
    assert_eq!(all_pairs.candidate_pair_count, 3);

    let cross_crate_pairs = estimate_seed_cost(&seeds, true);
    assert_eq!(cross_crate_pairs.seed_count, 3);
    assert_eq!(
        cross_crate_pairs.candidate_pair_count, 2,
        "two same-crate seeds in crate A and one seed in crate B should yield only the two cross-crate pairs"
    );
}

#[test]
fn cross_crate_cost_estimate_can_change_would_truncate() {
    let mut seeds = Vec::new();
    for index in 0..1001 {
        let id = NodeId::from_components(&["cost", "crate_a", &index.to_string()]);
        let crate_id = NodeId::from_raw_bytes([10; 32]);
        let node = Node {
            id,
            kind: NodeKind::Item,
            display_name: format!("item_{index}"),
            qualified_name: format!("crate_a::item_{index}"),
            crate_id: Some(crate_id),
            parent_id: Some(crate_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((0, 1)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        };
        seeds.push((id, node));
    }
    for index in 0..999 {
        let id = NodeId::from_components(&["cost", "crate_b", &index.to_string()]);
        let crate_id = NodeId::from_raw_bytes([20; 32]);
        let node = Node {
            id,
            kind: NodeKind::Item,
            display_name: format!("item_{index}"),
            qualified_name: format!("crate_b::item_{index}"),
            crate_id: Some(crate_id),
            parent_id: Some(crate_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((0, 1)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        };
        seeds.push((id, node));
    }

    let all_pairs = estimate_seed_cost(&seeds, false);
    let cross_crate_pairs = estimate_seed_cost(&seeds, true);

    assert_eq!(all_pairs.seed_count, 2000);
    assert_eq!(all_pairs.candidate_pair_count, 1_999_000);
    assert_eq!(cross_crate_pairs.candidate_pair_count, 999_999);
    // With a caller cap of one million pairs, only the cross-crate scan fits.
    let caller_cap = 1_000_000;
    assert!(all_pairs.candidate_pair_count > caller_cap);
    assert!(cross_crate_pairs.candidate_pair_count <= caller_cap);
    // The default cap covers a full scan of a workspace of this size.
    assert!(all_pairs.candidate_pair_count <= DEFAULT_MAX_SCORED_PAIRS);
}

#[test]
fn semantic_overlap_scoring_helper_matches_expected_output() {
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![0.9, 0.1]),
        seed_ctx(3, "other::c", 11, [1; 16], vec![0.0, 1.0]),
    ];

    let pairs_output = score_semantic_overlaps(scoring_request(seeds.clone(), "pairs"));
    let pairs = pairs_output.pairs.as_ref().unwrap();
    assert_eq!(pairs_output.scope.seed_count, 3);
    assert_eq!(pairs_output.total_pair_count, 2);
    assert_eq!(pairs_output.scan_stats.candidate_pair_count, 3);
    assert_eq!(pairs_output.scan_stats.scored_pair_count, 3);
    assert_eq!(pairs_output.scan_stats.threshold_match_count, 2);
    assert!(!pairs_output.scan_stats.truncated_by_cap);
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].a.qualified_name, "crate::a");
    assert_eq!(pairs[0].b.qualified_name, "other::c");
    assert_eq!(pairs[0].similarity, 1.0);
    assert_eq!(pairs[1].a.qualified_name, "crate::a");
    assert_eq!(pairs[1].b.qualified_name, "crate::b");
    assert!((pairs[1].similarity - 0.9938837).abs() < 1e-5);

    let clusters_output = score_semantic_overlaps(scoring_request(seeds, "clusters"));
    let clusters = clusters_output.clusters.as_ref().unwrap();
    assert_eq!(
        clusters_output.total_pair_count,
        pairs_output.total_pair_count
    );
    assert_eq!(clusters_output.total_cluster_count, 1);
    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0].size, 3);
    assert_eq!(clusters[0].members.len(), 3);
    assert!((clusters[0].avg_similarity - ((1.0 + pairs[1].similarity) / 2.0)).abs() < 1e-5);
    assert!((clusters[0].min_similarity - pairs[1].similarity).abs() < 1e-5);
}

#[test]
fn semantic_overlap_scoring_aggregates_split_units_to_node_pairs_with_maxp() {
    let seeds = vec![
        split_seed_ctx(1, "crate::a", 0, 2, [1; 16], vec![1.0, 0.0]),
        split_seed_ctx(1, "crate::a", 1, 2, [2; 16], vec![0.0, 1.0]),
        seed_ctx(2, "crate::b", 10, [3; 16], vec![0.0, 1.0]),
    ];
    let mut request = scoring_request(seeds, "pairs");
    request.threshold = 0.9;

    let output = score_semantic_overlaps(request);
    let pairs = output.pairs.as_ref().unwrap();

    assert_eq!(output.scope.seed_count, 2);
    assert_eq!(output.scan_stats.candidate_pair_count, 1);
    assert_eq!(output.scan_stats.scored_pair_count, 1);
    assert_eq!(output.scan_stats.threshold_match_count, 1);
    assert_eq!(output.total_pair_count, 1);
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].a.qualified_name, "crate::a");
    assert_eq!(pairs[0].b.qualified_name, "crate::b");
    assert_eq!(pairs[0].similarity, 1.0);
}

#[test]
fn semantic_overlap_scoring_reports_pair_cap_diagnostics() {
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![1.0, 0.0]),
        seed_ctx(3, "crate::c", 10, [3; 16], vec![1.0, 0.0]),
        seed_ctx(4, "crate::d", 10, [4; 16], vec![1.0, 0.0]),
    ];
    let mut request = scoring_request(seeds, "pairs");
    request.max_scored_pairs = 2;
    request.top_k_per_node = 0;

    let output = score_semantic_overlaps(request);

    assert_eq!(output.scan_stats.candidate_pair_count, 6);
    assert_eq!(output.scan_stats.scored_pair_count, 2);
    assert_eq!(output.scan_stats.unscored_pair_count, 4);
    assert_eq!(output.scan_stats.threshold_match_count, 2);
    assert_eq!(output.scan_stats.emitted_edge_count, 2);
    assert!(output.scan_stats.truncated_by_scored_pair_cap);
    assert!(output.scan_stats.truncated_by_cap);
    assert_eq!(output.total_pair_count, 2);
}

/// T17 / PR-49: seed set large enough that C(n,2) exceeds the pair-work
/// cap; scoring must stop at `max_scored_pairs`, leave the residual
/// unscored, and mark truncated status deterministically (no O(n²) run).
#[test]
fn semantic_overlap_large_seed_set_respects_scored_pair_cap() {
    use std::time::Instant;

    const N: u8 = 64;
    const CAP: usize = 200;
    let candidate_pairs = (N as usize) * (N as usize - 1) / 2;
    assert!(
        candidate_pairs > CAP,
        "fixture must exceed pair-work cap (got {candidate_pairs} vs cap {CAP})"
    );

    let seeds: Vec<SeedCtx> = (0..N)
        .map(|i| {
            seed_ctx(
                i,
                &format!("crate::item_{i:02}"),
                10,
                [i; 16],
                vec![1.0, 0.0],
            )
        })
        .collect();
    let mut request = scoring_request(seeds, "pairs");
    request.max_scored_pairs = CAP;
    request.top_k_per_node = 0;
    request.threshold = 0.5;

    let started = Instant::now();
    let output = score_semantic_overlaps(request);
    let wall = started.elapsed();

    assert_eq!(output.scan_stats.candidate_pair_count, candidate_pairs);
    assert_eq!(output.scan_stats.scored_pair_count, CAP);
    assert_eq!(output.scan_stats.unscored_pair_count, candidate_pairs - CAP);
    assert!(output.scan_stats.truncated_by_scored_pair_cap);
    assert!(output.scan_stats.truncated_by_cap);
    // Every scored pair is a threshold match (identical unit vectors).
    assert_eq!(output.scan_stats.threshold_match_count, CAP);
    assert_eq!(output.total_pair_count, CAP);
    // Deterministic re-run: same counts and same first pair identity.
    let seeds2: Vec<SeedCtx> = (0..N)
        .map(|i| {
            seed_ctx(
                i,
                &format!("crate::item_{i:02}"),
                10,
                [i; 16],
                vec![1.0, 0.0],
            )
        })
        .collect();
    let mut request2 = scoring_request(seeds2, "pairs");
    request2.max_scored_pairs = CAP;
    request2.top_k_per_node = 0;
    request2.threshold = 0.5;
    let again = score_semantic_overlaps(request2);
    assert_eq!(again.scan_stats, output.scan_stats);
    assert_eq!(again.total_pair_count, output.total_pair_count);
    let first = &output.pairs.as_ref().unwrap()[0];
    let first_again = &again.pairs.as_ref().unwrap()[0];
    assert_eq!(first.a.qualified_name, first_again.a.qualified_name);
    assert_eq!(first.b.qualified_name, first_again.b.qualified_name);
    assert!(
        wall.as_secs() < 5,
        "pair-cap stress must stay bounded (wall={wall:?})"
    );
}

#[test]
fn semantic_overlap_emitted_edge_cap_reports_dropped_edges() {
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![1.0, 0.0]),
        seed_ctx(3, "crate::c", 10, [3; 16], vec![1.0, 0.0]),
    ];
    let mut request = scoring_request(seeds, "pairs");
    request.max_emitted_edges = 1;
    request.top_k_per_node = 0;

    let output = score_semantic_overlaps(request);
    let pairs = output.pairs.as_ref().unwrap();

    assert_eq!(output.scan_stats.candidate_pair_count, 3);
    assert_eq!(output.scan_stats.scored_pair_count, 3);
    assert_eq!(output.scan_stats.threshold_match_count, 3);
    assert_eq!(output.scan_stats.capped_edge_count, 1);
    assert_eq!(output.scan_stats.emitted_edge_count, 1);
    assert_eq!(output.scan_stats.dropped_edge_count, 2);
    assert!(output.scan_stats.truncated_by_emitted_edge_cap);
    assert!(output.scan_stats.truncated_by_cap);
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].a.qualified_name, "crate::a");
    assert_eq!(pairs[0].b.qualified_name, "crate::b");
}

#[test]
fn semantic_overlap_top_k_is_deterministic_for_ties() {
    let seeds = vec![
        seed_ctx(4, "crate::d", 10, [4; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![1.0, 0.0]),
        seed_ctx(3, "crate::c", 10, [3; 16], vec![1.0, 0.0]),
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
    ];
    let mut forward = scoring_request(seeds.clone(), "pairs");
    forward.top_k_per_node = 1;
    let mut reverse = scoring_request(seeds.into_iter().rev().collect(), "pairs");
    reverse.top_k_per_node = 1;

    let forward_output = score_semantic_overlaps(forward);
    let reverse_output = score_semantic_overlaps(reverse);
    let names = |output: &SemanticOverlapsOutput| {
        output
            .pairs
            .as_ref()
            .unwrap()
            .iter()
            .map(|pair| (pair.a.qualified_name.clone(), pair.b.qualified_name.clone()))
            .collect::<Vec<_>>()
    };

    assert_eq!(names(&forward_output), names(&reverse_output));
    assert_eq!(
        names(&forward_output),
        vec![
            ("crate::a".to_string(), "crate::b".to_string()),
            ("crate::c".to_string(), "crate::d".to_string()),
        ]
    );
    assert_eq!(forward_output.scan_stats.threshold_match_count, 6);
    assert_eq!(forward_output.scan_stats.emitted_edge_count, 2);
    assert_eq!(forward_output.scan_stats.dropped_edge_count, 4);
    assert!(forward_output.scan_stats.truncated_by_top_k);
}

#[test]
fn similarity_clusters_two_groups_drop_singletons() {
    let a = nid(1);
    let b = nid(2);
    let c = nid(3);
    let d = nid(4);
    let e = nid(5);
    let edges = vec![(a, b, 0.90), (b, c, 0.85), (d, e, 0.95)];
    let lookup = |id: NodeId| {
        Some(SimilarityItem {
            qualified_name: format!("n_{}", id.as_bytes()[0]),
            item_kind: Some("Fn".to_string()),
            file: Some("x.rs".to_string()),
            span: Some((0, 0)),
            node_id: Some(id),
        })
    };

    let clusters = build_clusters(&edges, 50, MIN_CLUSTER_SIZE_DEFAULT, lookup);

    assert_eq!(clusters.len(), 2);
    assert_eq!(clusters[0].size, 2);
    assert_eq!(clusters[1].size, 3);
    assert!(!clusters[0].truncated);
    assert!(!clusters[1].truncated);
    assert!((clusters[0].avg_similarity - 0.95).abs() < 1e-5);
    assert!((clusters[0].min_similarity - 0.95).abs() < 1e-5);
    let abc_avg = clusters[1].avg_similarity;
    assert!((abc_avg - 0.875).abs() < 1e-5, "avg = {abc_avg}");
    assert!((clusters[1].min_similarity - 0.85).abs() < 1e-5);
}

#[test]
fn similarity_clusters_cap_members_and_mark_truncated() {
    let a = nid(1);
    let b = nid(2);
    let c = nid(3);
    let d = nid(4);
    let edges = vec![(a, b, 0.90), (b, c, 0.90), (c, d, 0.90)];
    let lookup = |id: NodeId| {
        Some(SimilarityItem {
            qualified_name: format!("n_{}", id.as_bytes()[0]),
            item_kind: None,
            file: Some("x.rs".to_string()),
            span: Some((0, 0)),
            node_id: Some(id),
        })
    };

    let clusters = build_clusters(&edges, 2, MIN_CLUSTER_SIZE_DEFAULT, lookup);

    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0].size, 4);
    assert_eq!(clusters[0].members.len(), 2);
    assert!(clusters[0].truncated);
}

#[test]
fn similarity_item_summary_omits_file_and_span() {
    let node = Node {
        id: nid(1),
        kind: NodeKind::Item,
        display_name: "thing".to_string(),
        qualified_name: "crate::thing".to_string(),
        crate_id: None,
        parent_id: None,
        item_kind: Some(ItemKind::Function),
        file: Some("src/lib.rs".to_string()),
        span: Some((10, 20)),
        module_source_file: None,
        module_child_dir: None,
        visibility: Some("pub".to_string()),
        attributes: Vec::new(),
        crate_target_kind: None,
    };

    let full_item = node_to_similarity_item(node.id, &node, false);
    assert_eq!(full_item.node_id, Some(node.id));
    let full = serde_json::to_value(&full_item).unwrap();
    assert_eq!(full["file"], "src/lib.rs");
    assert_eq!(full["span"][0], 10);
    assert_eq!(full["span"][1], 20);
    assert!(full.get("node_id").is_none());

    let summary_item = node_to_similarity_item(node.id, &node, true);
    assert_eq!(summary_item.node_id, Some(node.id));
    let summary = serde_json::to_value(&summary_item).unwrap();
    assert_eq!(summary["qualified_name"], "crate::thing");
    assert!(summary.get("file").is_none());
    assert!(summary.get("span").is_none());
    assert!(summary.get("node_id").is_none());
}

#[test]
fn similarity_cluster_paging_caps_total_emitted_members() {
    let mk_ref = |name: &str| SimilarityItem {
        qualified_name: name.to_string(),
        item_kind: Some("Fn".to_string()),
        file: Some("x.rs".to_string()),
        span: Some((0, 0)),
        node_id: None,
    };
    let clusters = vec![
        SimilarityCluster {
            members: vec![mk_ref("a"), mk_ref("b"), mk_ref("c")],
            avg_similarity: 0.95,
            min_similarity: 0.90,
            size: 3,
            truncated: false,
        },
        SimilarityCluster {
            members: vec![mk_ref("d"), mk_ref("e")],
            avg_similarity: 0.90,
            min_similarity: 0.85,
            size: 2,
            truncated: false,
        },
    ];

    let paged = page_clusters_by_member_limit(clusters.clone(), 0, 4);

    // A page holds whole clusters: the second cluster (2 members) does not fit in the 1 member
    // that is left, so it is the first cluster of the next page, not cut in two.
    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].members.len(), 3);
    assert!(!paged[0].truncated);
    let next = page_clusters_by_member_limit(clusters.clone(), 1, 4);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].members.len(), 2);
    assert!(!next[0].truncated);

    // The first cluster of a page comes whole also when it alone exceeds the limit.
    let big = page_clusters_by_member_limit(clusters, 0, 2);
    assert_eq!(big.len(), 1);
    assert_eq!(big[0].members.len(), 3);
    assert!(!big[0].truncated);
}

#[test]
fn similarity_cluster_paging_offset_skips_whole_clusters() {
    let mk_cluster = |name: &str| SimilarityCluster {
        members: vec![SimilarityItem {
            qualified_name: name.to_string(),
            item_kind: None,
            file: Some("x.rs".to_string()),
            span: Some((0, 0)),
            node_id: None,
        }],
        avg_similarity: 0.9,
        min_similarity: 0.9,
        size: 1,
        truncated: false,
    };

    let paged = page_clusters_by_member_limit(vec![mk_cluster("skip"), mk_cluster("keep")], 1, 50);

    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].members[0].qualified_name, "keep");
}

#[test]
fn similarity_clusters_empty_input() {
    let edges: Vec<(NodeId, NodeId, f32)> = Vec::new();
    let lookup = |_id: NodeId| -> Option<SimilarityItem> { None };
    let clusters = build_clusters(&edges, 50, MIN_CLUSTER_SIZE_DEFAULT, lookup);
    assert!(clusters.is_empty());
}

/// Deterministic pseudo-random vectors in `[-1, 1)`, so that tests and probes need no crate.
fn lcg_vectors(count: usize, dim: usize, mut state: u64) -> Vec<Vec<f32>> {
    (0..count)
        .map(|_| {
            (0..dim)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    ((state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
                })
                .collect()
        })
        .collect()
}

fn seed_from_vector(index: usize, vector: Vec<f32>) -> SeedCtx {
    let mut seed = seed_ctx(0, &format!("crate::item_{index:05}"), 10, [0; 16], vector);
    let id = NodeId::from_components(&["scan", &index.to_string()]);
    seed.id = id;
    seed.node.id = id;
    seed.input_hash = *NodeId::from_components(&["hash", &index.to_string()])
        .as_bytes()
        .first_chunk::<16>()
        .unwrap();
    seed
}

/// The serial reference: pairs `(i, j)`, `i < j`, in row-major order, up to `cap` pairs.
fn serial_reference(
    vectors: &[Vec<f32>],
    ids: &[NodeId],
    threshold: f32,
    cap: usize,
    max_edges: usize,
) -> (usize, usize, Vec<(NodeId, NodeId, f32)>) {
    let mut scored = 0usize;
    let mut matches = 0usize;
    let mut edges = Vec::new();
    'rows: for i in 0..vectors.len() {
        for j in (i + 1)..vectors.len() {
            if scored == cap {
                break 'rows;
            }
            scored += 1;
            let score = crate::math::cosine(&vectors[i], &vectors[j]);
            if score >= threshold {
                matches += 1;
                edges.push(canonical_scored_edge(ids[i], ids[j], score));
            }
        }
    }
    sort_scored_edges(&mut edges);
    edges.truncate(max_edges);
    (scored, matches, edges)
}

#[test]
fn parallel_all_item_scan_equals_a_serial_scan_of_the_same_pair_prefix() {
    const N: usize = 200;
    let vectors = lcg_vectors(N, 8, 7);
    let mut seeds: Vec<SeedCtx> = vectors
        .iter()
        .enumerate()
        .map(|(index, vector)| seed_from_vector(index, vector.clone()))
        .collect();
    seeds.sort_by(compare_seed_ctx);
    // Rows run in seed-id order, so the reference uses the same order.
    let ids: Vec<NodeId> = seeds.iter().map(|seed| seed.id).collect();
    let ordered: Vec<Vec<f32>> = seeds.iter().map(|seed| seed.cached_vec.clone()).collect();
    let total = N * (N - 1) / 2;

    // A cap inside a row, and a cap above the total.
    for cap in [7_000, total + 10] {
        let mut request = scoring_request(seeds.clone(), "pairs");
        request.threshold = 0.2;
        request.max_scored_pairs = cap;
        request.max_emitted_edges = 300;
        request.top_k_per_node = 0;
        request.limit = 1_000;
        let output = score_semantic_overlaps(request);
        let (scored, matches, edges) = serial_reference(&ordered, &ids, 0.2, cap, 300);

        assert_eq!(output.scan_stats.scored_pair_count, scored, "cap {cap}");
        assert_eq!(
            output.scan_stats.threshold_match_count, matches,
            "cap {cap}"
        );
        assert_eq!(output.scan_stats.truncated_by_scored_pair_cap, cap < total);
        assert_eq!(output.total_pair_count, edges.len());
        let names = |id: NodeId| {
            let index = ids.iter().position(|candidate| *candidate == id).unwrap();
            seeds[index].node.qualified_name.clone()
        };
        let expected: Vec<(String, String, f32)> = edges
            .iter()
            .map(|(a, b, score)| (names(*a), names(*b), *score))
            .collect();
        let actual: Vec<(String, String, f32)> = output
            .pairs
            .unwrap()
            .into_iter()
            .map(|pair| {
                (
                    pair.a.qualified_name,
                    pair.b.qualified_name,
                    pair.similarity,
                )
            })
            .collect();
        assert_eq!(actual.len(), expected.len());
        for (got, want) in actual.iter().zip(&expected) {
            assert_eq!((&got.0, &got.1), (&want.0, &want.1), "cap {cap}");
            assert!(
                (got.2 - want.2).abs() < 1e-5,
                "cap {cap}: {got:?} vs {want:?}"
            );
        }
    }
}

/// Timing probe for the default cap: a full scan of 2,510 seeds with 1,024-dimension vectors,
/// the production-seed count of `coding-agent-tui-split-4`. Run it alone with
/// `--ignored --nocapture`; measure the peak memory with `time -f %M` around the test binary.
#[test]
#[ignore = "timing probe: run alone with --ignored --nocapture"]
fn full_scan_of_2510_seeds_with_dim_1024_fits_the_default_cap() {
    const N: usize = 2_510;
    let seeds: Vec<SeedCtx> = lcg_vectors(N, 1_024, 11)
        .into_iter()
        .enumerate()
        .map(|(index, vector)| seed_from_vector(index, vector))
        .collect();
    for threshold in [0.95, 0.0] {
        let mut request = scoring_request(seeds.clone(), "pairs");
        request.threshold = threshold;
        let started = std::time::Instant::now();
        let output = score_semantic_overlaps(request);
        let wall = started.elapsed();
        println!(
            "threshold {threshold}: scored {} of {} pairs, {} matches, kept {} edges in {wall:?}",
            output.scan_stats.scored_pair_count,
            output.scan_stats.candidate_pair_count,
            output.scan_stats.threshold_match_count,
            output.scan_stats.capped_edge_count,
        );
        assert_eq!(output.scan_stats.scored_pair_count, N * (N - 1) / 2);
        assert!(!output.scan_stats.truncated_by_scored_pair_cap);
    }
}

/// output-9 step 2: a scan in which no scored pair reaches the threshold gives the best pair
/// under it, the same pair in the parallel scan and in the serial cross-crate scan. On-point
/// slice 5 (defect `04 I-4`): a scan in which a pair passes gives the best pair of a seed that has
/// no edge (it gave none).
#[test]
fn a_scan_with_no_pair_gives_the_best_pair_below_the_threshold() {
    // a·b = 0.6, b·c = 0.8, a·c = 0.0; a and b are in crate 10, c is in crate 11.
    let seeds = vec![
        seed_ctx(1, "crate::a", 10, [1; 16], vec![1.0, 0.0]),
        seed_ctx(2, "crate::b", 10, [2; 16], vec![0.6, 0.8]),
        seed_ctx(3, "other::c", 11, [3; 16], vec![0.0, 1.0]),
    ];
    for cross_crate_only in [false, true] {
        for output_mode in ["pairs", "clusters"] {
            let mut request = scoring_request(seeds.clone(), output_mode);
            request.threshold = 0.95;
            request.cross_crate_only = cross_crate_only;
            let output = score_semantic_overlaps(request);
            assert_eq!(output.total_pair_count, 0);
            let best = output
                .best_below_threshold
                .expect("the best pair below the threshold");
            let mut names = [
                best.a.qualified_name.as_str(),
                best.b.qualified_name.as_str(),
            ];
            names.sort_unstable();
            assert_eq!(
                names,
                ["crate::b", "other::c"],
                "cross_crate_only={cross_crate_only}"
            );
            assert!((best.similarity - 0.8).abs() < 1e-5, "{}", best.similarity);
        }
    }

    for cross_crate_only in [false, true] {
        let mut request = scoring_request(seeds.clone(), "pairs");
        request.threshold = 0.7;
        request.cross_crate_only = cross_crate_only;
        let output = score_semantic_overlaps(request);
        assert_eq!(output.total_pair_count, 1);
        // b·c passes; a has no edge, and its best pair is a·b (0.6) in the full scan, a·c (0.0)
        // in the cross-crate scan (a and b share a crate).
        let best = output
            .best_below_threshold
            .expect("the best pair of the seed with no edge");
        assert_eq!(best.a.qualified_name, "crate::a", "{best:?}");
        let (partner, score) = if cross_crate_only {
            ("other::c", 0.0)
        } else {
            ("crate::b", 0.6)
        };
        assert_eq!(best.b.qualified_name, partner, "{best:?}");
        assert!(
            (best.similarity - score).abs() < 1e-5,
            "{}",
            best.similarity
        );
    }
    let mut request = scoring_request(seeds, "pairs");
    request.threshold = 0.0;
    let output = score_semantic_overlaps(request);
    assert!(
        output.best_below_threshold.is_none(),
        "every seed has an edge: {output:?}"
    );
}

#[test]
fn oversized_clusters_record_exact_drop_stats_and_clear_when_cap_raised() {
    let mut seeds: Vec<SeedCtx> = (1..=18u8)
        .map(|i| {
            seed_ctx(
                i,
                &format!("crate::giant_{i:02}"),
                10,
                [i; 16],
                vec![1.0, 0.0],
            )
        })
        .collect();
    let mut giant_only = scoring_request(seeds.clone(), "clusters");
    giant_only.threshold = 0.75;
    giant_only.max_cluster_size = 15;
    let scored = score_semantic_overlaps_with_stats(giant_only);
    assert!(scored.output.scan_stats.emitted_edge_count > 0);
    assert_eq!(scored.output.total_cluster_count, 0);
    assert!(scored.output.clusters.as_ref().unwrap().is_empty());
    assert_eq!(
        scored.oversized_cluster_drops,
        OversizedClusterDropStats {
            max_cluster_size: 15,
            dropped_oversized_cluster_count: 1,
            dropped_oversized_member_count: 18,
            largest_dropped_cluster_size: 18,
        }
    );

    // Add a disjoint 2-item cluster: it survives while the 18-item component is dropped.
    seeds.push(seed_ctx(19, "crate::pair_a", 10, [19; 16], vec![0.0, 1.0]));
    seeds.push(seed_ctx(20, "crate::pair_b", 10, [20; 16], vec![0.0, 1.0]));
    let mut mixed = scoring_request(seeds.clone(), "clusters");
    mixed.threshold = 0.75;
    mixed.max_cluster_size = 15;
    let mixed_scored = score_semantic_overlaps_with_stats(mixed);
    assert_eq!(mixed_scored.output.total_cluster_count, 1);
    assert_eq!(mixed_scored.output.clusters.as_ref().unwrap()[0].size, 2);
    assert_eq!(
        mixed_scored
            .oversized_cluster_drops
            .dropped_oversized_cluster_count,
        1
    );
    assert_eq!(
        mixed_scored
            .oversized_cluster_drops
            .largest_dropped_cluster_size,
        18
    );

    // Raising `max_cluster_size` to 18 or disabling it (0) keeps both clusters with 0 drops.
    for cap in [18, 0] {
        let mut raised = scoring_request(seeds.clone(), "clusters");
        raised.threshold = 0.75;
        raised.max_cluster_size = cap;
        let raised_scored = score_semantic_overlaps_with_stats(raised);
        assert_eq!(raised_scored.output.total_cluster_count, 2, "cap={cap}");
        assert!(
            !raised_scored.oversized_cluster_drops.has_drops(),
            "cap={cap}"
        );
    }
}

#[test]
fn complete_linkage_families_breaks_single_linkage_bridge_and_keeps_clique_drops() {
    let unit = |deg: f32| vec![deg.to_radians().cos(), deg.to_radians().sin(), 0.0];
    // Sub-families f1..f3 (0/2/10 deg) & f4..f6 (26/34/36 deg) share one bridge (f3<->f4 ~0.961).
    let mut seeds: Vec<SeedCtx> = [0.0, 2.0, 10.0, 26.0, 34.0, 36.0]
        .into_iter()
        .enumerate()
        .map(|(i, deg)| {
            let id = (i + 1) as u8;
            seed_ctx(id, &format!("crate::f{id}"), 10, [id; 16], unit(deg))
        })
        .collect();
    let mut single = scoring_request(seeds.clone(), "clusters");
    single.threshold = 0.955;
    assert_eq!(score_semantic_overlaps(single).clusters.unwrap()[0].size, 6);

    // Orthogonal 18-item true clique exceeding max_cluster_size = 15.
    for i in 10..28u8 {
        let name = format!("crate::q_{i:02}");
        seeds.push(seed_ctx(i, &name, 10, [i; 16], vec![0.0, 0.0, 1.0]));
    }
    let mut families = scoring_request_for_purpose(seeds, Purpose::Families, 0.94);
    families.threshold = 0.955;
    let scored = score_semantic_overlaps_with_stats(families);
    let clusters = scored.output.clusters.as_ref().unwrap();
    let mut groups: Vec<Vec<&str>> = clusters
        .iter()
        .map(|c| {
            c.members
                .iter()
                .map(|m| m.qualified_name.as_str())
                .collect()
        })
        .collect();
    groups.sort();
    assert_eq!(
        groups,
        vec![
            vec!["crate::f1", "crate::f2", "crate::f3"],
            vec!["crate::f4", "crate::f5", "crate::f6"],
        ]
    );
    let drops = scored.oversized_cluster_drops;
    assert_eq!(drops.dropped_oversized_cluster_count, 1);
    assert_eq!(drops.dropped_oversized_member_count, 18);
    assert_eq!(drops.largest_dropped_cluster_size, 18);
}
