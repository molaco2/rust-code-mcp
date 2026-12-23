use super::*;
use crate::model::CodemapOptions;
use crate::test_support::{
    assert_qns, incoming_callers, item_copies, item_copy_pair, mtime_of, multi_target_fixture,
    prompt_seed_pool, run_fixture, run_multi_target, shared_fixture, test_tempdir, write_stamped,
};

fn opts(max_nodes: usize, depth: u8) -> CodemapOptions {
    CodemapOptions {
        max_nodes,
        depth,
        ..CodemapOptions::default()
    }
}

async fn assert_direct_neighbor_positive(seed: &str, neighbor: &str) {
    let names = vec![format!("synthetic_codemap_crate::{seed}")];
    let cm = run_fixture(None, Some(&names), None, &CodemapOptions::default()).await;
    let target_qn = format!("synthetic_codemap_crate::{neighbor}");
    let node = cm
        .nodes
        .iter()
        .find(|n| n.qualified_name == target_qn)
        .expect("direct neighbor must be retained at depth>=1");
    assert!(
        node.relevance > 0.0,
        "direct neighbor {neighbor} of {seed} must have graph_prox > 0 (relevance={})",
        node.relevance
    );
}

// ===== pure tests =====

#[test]
fn prune_preserves_seeds_when_budget_below_seed_count() {
    let seeds: HashSet<NodeId> = (0u8..10).map(|b| NodeId::from_raw_bytes([b; 32])).collect();
    let extra_a = NodeId::from_raw_bytes([0xC1; 32]);
    let extra_b = NodeId::from_raw_bytes([0xC2; 32]);
    let mut retained = seeds.clone();
    retained.extend([extra_a, extra_b]);

    let mut relevance: HashMap<NodeId, f32> = seeds.iter().map(|&s| (s, 0.0)).collect();
    relevance.extend([(extra_a, 99.0), (extra_b, 99.0)]);
    let mut qualified_names: HashMap<NodeId, String> = seeds
        .iter()
        .enumerate()
        .map(|(i, &s)| (s, format!("seed_{i:02}")))
        .collect();
    qualified_names.extend([
        (extra_a, "extra_a".to_string()),
        (extra_b, "extra_b".to_string()),
    ]);

    let kept = prune_to_budget(&seeds, &retained, &relevance, &qualified_names, 3);
    assert_eq!(kept.len(), seeds.len());
    for s in &seeds {
        assert!(kept.contains(s), "seed {s:?} must be retained");
    }
    assert!(!kept.contains(&extra_a) && !kept.contains(&extra_b));
}

#[test]
fn effective_prompt_seed_cap_bounds_by_max_nodes_and_depth() {
    let cases = [
        (0, 0, 20, 0),
        (0, 2, 20, 0),
        (1, 0, 20, 1),
        (1, 2, 20, 1),
        (2, 2, 20, 1),
        (10, 0, 0, 0),
        (10, 2, 0, 0),
        (10, 0, 20, 10),
        (10, 2, 20, 5),
        (15, 2, 20, 7),
        (20, 2, 20, 10),
        (80, 3, 20, 20),
        (500, 3, 20, 20),
        (10, 2, 3, 3),
    ];
    for (max_nodes, depth, top_k_seeds, expected) in cases {
        let mut options = opts(max_nodes, depth);
        options.top_k_seeds = top_k_seeds;
        assert_eq!(
            effective_prompt_seed_cap(&options),
            expected,
            "max_nodes={max_nodes} depth={depth} top_k_seeds={top_k_seeds}"
        );
    }
}

#[test]
fn edge_recording_dedups_repeats() {
    let mut edges: HashMap<(NodeId, NodeId, EdgeKind), u32> = HashMap::new();
    let a = NodeId::from_raw_bytes([0xAA; 32]);
    let b = NodeId::from_raw_bytes([0xBB; 32]);
    for _ in 0..3 {
        edges.entry((a, b, EdgeKind::Calls)).or_insert(1);
    }
    assert_eq!(edges[&(a, b, EdgeKind::Calls)], 1);
    assert_eq!(edges.len(), 1);
}

#[test]
fn newest_source_mtime_picks_max_across_rs_files() {
    let dir = test_tempdir("mtime-max");
    write_stamped(&dir.path().join("a.rs"), "// a", 1_000_000);
    write_stamped(&dir.path().join("nested/b.rs"), "// b", 1_000_060);
    assert_eq!(mtime_of(dir.path()), Some(1_000_060));
}

#[test]
fn newest_source_mtime_skips_target_git_and_skeleton_dirs() {
    let dir = test_tempdir("mtime-skip");
    write_stamped(&dir.path().join("src/kept.rs"), "// rs", 1_000_000);
    for excluded in [
        "target/skipped.rs",
        ".git/skipped.rs",
        ".skeleton/skipped.rs",
    ] {
        write_stamped(&dir.path().join(excluded), "// rs", 2_000_000);
    }
    assert_eq!(mtime_of(dir.path()), Some(1_000_000));
}

#[test]
fn newest_source_mtime_returns_none_when_no_rs_files() {
    let dir = test_tempdir("mtime-none");
    std::fs::write(dir.path().join("readme.md"), "# nope").expect("write");
    assert!(mtime_of(dir.path()).is_none());
}

#[test]
fn newest_source_mtime_walks_only_package_roots_beside_scratch_tree() {
    let dir = test_tempdir("mtime-pkg-roots");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    write_stamped(&dir.path().join("src/lib.rs"), "pub fn f() {}\n", 1_000_000);
    write_stamped(
        &dir.path().join(".docs/scratchpad/newer.rs"),
        "pub fn f() {}\n",
        2_000_000,
    );
    write_stamped(&dir.path().join("stray.rs"), "pub fn f() {}\n", 2_000_500);
    assert_eq!(mtime_of(dir.path()), Some(1_000_000));
}

// ===== fixture-dependent tests (build_codemap end-to-end) =====

#[tokio::test]
async fn build_codemap_override_seeds_resolves_deterministically() {
    let fixture = shared_fixture();
    let names = vec![
        "synthetic_codemap_crate::caller".to_string(),
        "synthetic_codemap_crate::callee".to_string(),
    ];
    let cm = run_fixture(None, Some(&names), None, &CodemapOptions::default()).await;

    assert_eq!(cm.stats.seed_count, 2);
    assert!(cm.diagnostics.is_empty());
    assert!(!cm.snapshot_id.is_empty());
    assert_eq!(cm.prompt, "");

    let rtxn = fixture.snap.read_txn().expect("read_txn");
    let seed_qns: Vec<String> = cm
        .seeds
        .iter()
        .map(|nid| node_qualified_name(&fixture.snap, &rtxn, *nid))
        .collect();
    assert_eq!(
        seed_qns,
        vec![
            "synthetic_codemap_crate::callee",
            "synthetic_codemap_crate::caller",
        ]
    );

    let find_id = |qn: &str| cm.nodes.iter().find(|n| n.qualified_name == qn).unwrap().id;
    let caller = find_id("synthetic_codemap_crate::caller");
    let callee = find_id("synthetic_codemap_crate::callee");
    for kind in [EdgeKind::Calls, EdgeKind::Uses] {
        assert!(
            cm.edges
                .iter()
                .any(|e| e.from == caller && e.to == callee && e.kind == kind)
        );
    }
}

#[tokio::test]
async fn build_codemap_depth_zero_returns_only_seeds() {
    let names = vec!["synthetic_codemap_crate::caller".to_string()];
    let cm = run_fixture(None, Some(&names), None, &opts(80, 0)).await;

    assert_eq!(cm.stats.seed_count, 1);
    assert_eq!(cm.stats.node_count, 1);
    assert_eq!(cm.stats.edge_count, 0);
    assert_eq!(cm.nodes.len(), 1);
    assert!(cm.nodes[0].is_seed);
    assert_eq!(
        cm.nodes[0].qualified_name,
        "synthetic_codemap_crate::caller"
    );
}

#[tokio::test]
async fn build_codemap_unresolved_seed_records_diagnostic() {
    let names = vec![
        "synthetic_codemap_crate::caller".to_string(),
        "synthetic_codemap_crate::does_not_exist_xyzzy".to_string(),
    ];
    let cm = run_fixture(None, Some(&names), None, &CodemapOptions::default()).await;

    assert_eq!(cm.stats.seed_count, 1);
    assert_eq!(
        cm.diagnostics,
        vec![
            "unresolved seed: synthetic_codemap_crate::does_not_exist_xyzzy \
             (parent module resolves; leaf likely private or not indexed)"
        ]
    );
}

#[tokio::test]
async fn build_codemap_multi_seed_stress_prunes_and_diagnostics() {
    use std::time::Instant;

    let mut names: Vec<String> = (0..32)
        .map(|i| format!("synthetic_codemap_crate::seed_{i:02}"))
        .chain((0..32).map(|i| format!("synthetic_codemap_crate::missing_{i:02}")))
        .collect();
    names.extend([
        "synthetic_codemap_crate::seed_00".to_string(),
        "synthetic_codemap_crate::seed_00".to_string(),
        "synthetic_codemap_crate::seed_01".to_string(),
    ]);

    let started = Instant::now();
    let cm = run_fixture(None, Some(&names), None, &opts(16, 0)).await;

    assert_eq!(cm.stats.seed_count, 32);
    assert_eq!(cm.seeds.len(), 32);
    assert_eq!(cm.stats.node_count, 32);
    assert_eq!(cm.stats.edge_count, 0);
    assert_eq!(cm.stats.embeddings_computed, 0);
    assert_eq!(cm.stats.embedded_nodes, 0);
    assert_eq!(cm.diagnostics.len(), 33);
    for (i, diag) in cm.diagnostics[..32].iter().enumerate() {
        assert!(
            diag.starts_with(&format!(
                "unresolved seed: synthetic_codemap_crate::missing_{i:02}"
            )),
            "diagnostic[{i}] unexpected: {diag}"
        );
    }
    assert_eq!(
        cm.diagnostics[32],
        "explicit seeds (32) exceed max_nodes (16); all explicit seeds retained"
    );
    assert_eq!(cm.nodes.len(), 32);
    assert!(cm.nodes.iter().all(|n| n.is_seed));
    let mut seed_qns: Vec<&str> = cm.nodes.iter().map(|n| n.qualified_name.as_str()).collect();
    seed_qns.sort_unstable();
    let expected: Vec<String> = (0..32)
        .map(|i| format!("synthetic_codemap_crate::seed_{i:02}"))
        .collect();
    assert!(seed_qns.into_iter().eq(expected.iter().map(String::as_str)));
    assert!(started.elapsed().as_secs() < 10);
}

#[tokio::test]
async fn prompt_seeds_cap_with_bfs_headroom_and_depth_zero() {
    let pool = prompt_seed_pool(&shared_fixture().snap);

    for (max_nodes, expected_seeds) in [(10, 5), (20, 10)] {
        let cm = run_fixture(Some("caller"), None, Some(&pool), &opts(max_nodes, 2)).await;
        assert_eq!(cm.stats.seed_count, expected_seeds, "max_nodes={max_nodes}");
        assert_eq!(cm.seeds.len(), cm.stats.seed_count);
        assert!(cm.nodes.len() <= max_nodes, "max_nodes={max_nodes}");
        assert_eq!(cm.stats.node_count, cm.nodes.len());
        assert!(
            cm.nodes
                .iter()
                .any(|n| !n.is_seed && n.qualified_name == "synthetic_codemap_crate::callee"),
            "BFS neighbor callee must be admitted at max_nodes={max_nodes}"
        );
        assert!(cm.diagnostics.is_empty());
    }

    let cm = run_fixture(Some("caller"), None, Some(&pool), &opts(10, 0)).await;
    assert_eq!(cm.stats.seed_count, 10);
    assert_eq!(cm.seeds.len(), cm.stats.seed_count);
    assert_eq!(cm.nodes.len(), 10);
    assert!(cm.nodes.iter().all(|n| n.is_seed));
    assert!(cm.diagnostics.is_empty());
}

#[tokio::test]
async fn prompt_seeds_edge_cases_max_nodes_one_zero_and_empty() {
    let pool = prompt_seed_pool(&shared_fixture().snap);

    let cm_one = run_fixture(Some("caller"), None, Some(&pool), &opts(1, 2)).await;
    assert_eq!(cm_one.stats.seed_count, 1);
    assert_eq!(cm_one.seeds.len(), 1);
    assert_eq!(cm_one.nodes.len(), 1);
    assert!(cm_one.nodes[0].is_seed);
    assert_eq!(
        cm_one.nodes[0].qualified_name,
        "synthetic_codemap_crate::caller"
    );
    assert!(cm_one.diagnostics.is_empty());

    let cm_zero = run_fixture(Some("caller"), None, Some(&pool), &opts(0, 2)).await;
    assert_eq!(cm_zero.stats.seed_count, 0);
    assert!(cm_zero.seeds.is_empty());
    assert!(cm_zero.nodes.is_empty());
    assert!(cm_zero.edges.is_empty());
    assert!(cm_zero.diagnostics.is_empty());

    let cm_empty = run_fixture(Some("caller"), None, Some(&[]), &opts(10, 2)).await;
    assert_eq!(
        cm_empty.diagnostics,
        vec!["no search hits resolved to graph items"]
    );

    let cm_empty_override = run_fixture(Some("caller"), Some(&[]), Some(&pool), &opts(10, 2)).await;
    assert_eq!(cm_empty_override.stats.seed_count, 5);
    assert_eq!(cm_empty_override.seeds.len(), 5);
    assert!(cm_empty_override.nodes.len() <= 10);

    let cm_empty_both = run_fixture(None, Some(&[]), None, &opts(10, 2)).await;
    assert_eq!(cm_empty_both.stats.seed_count, 0);
    assert!(cm_empty_both.diagnostics.is_empty());
}

#[tokio::test]
async fn explicit_override_seeds_exceeding_max_nodes_preserved_with_diagnostic() {
    let names: Vec<String> = std::iter::once("synthetic_codemap_crate::caller".to_string())
        .chain((0..5).map(|i| format!("synthetic_codemap_crate::seed_{i:02}")))
        .collect();
    let cm = run_fixture(None, Some(&names), None, &opts(3, 2)).await;

    assert_eq!(cm.stats.seed_count, 6);
    assert_eq!(cm.seeds.len(), cm.stats.seed_count);
    assert_eq!(cm.nodes.len(), 6);
    assert!(cm.nodes.iter().all(|n| n.is_seed));
    assert_eq!(
        cm.diagnostics,
        vec!["explicit seeds (6) exceed max_nodes (3); all explicit seeds retained"]
    );

    let mostly_unresolved = vec![
        "synthetic_codemap_crate::caller".to_string(),
        "synthetic_codemap_crate::missing_a".to_string(),
        "synthetic_codemap_crate::missing_b".to_string(),
        "synthetic_codemap_crate::missing_c".to_string(),
    ];
    let cm_unresolved = run_fixture(None, Some(&mostly_unresolved), None, &opts(2, 0)).await;
    assert_eq!(cm_unresolved.stats.seed_count, 1);
    assert_eq!(cm_unresolved.diagnostics.len(), 3);
    assert!(
        cm_unresolved
            .diagnostics
            .iter()
            .all(|d| !d.contains("exceed max_nodes"))
    );
}

#[tokio::test]
async fn graph_prox_positive_for_direct_callee_of_seed() {
    assert_direct_neighbor_positive("caller", "callee").await;
}

#[tokio::test]
async fn graph_prox_positive_for_direct_caller_of_seed() {
    assert_direct_neighbor_positive("callee", "caller").await;
}

#[tokio::test]
async fn multi_target_bfs_dedups_copies_self_loops_and_incoming_slots() {
    let snap = &multi_target_fixture().snap;
    let roles = RoleMap::for_snapshot(snap).expect("role map");
    for qn in ["core_lib::tick", "apex::main", "replay::run_offline"] {
        assert!(item_copies(snap, qn).len() >= 2, "{qn}");
    }

    let names = vec!["core_lib::tick".to_string()];
    let mut options = opts(25, 2);
    options.max_incoming_per_node = 3;
    let cm = run_multi_target(None, Some(&names), None, &options).await;

    assert_eq!(cm.seeds.len(), 1);
    let seed_id = cm.seeds[0];
    assert_eq!(seed_id, roles.representative(seed_id));
    assert!(cm.nodes.iter().all(|n| n.id == roles.representative(n.id)));
    assert!(cm.edges.iter().all(|e| e.from != e.to), "no self-loops");
    let unique_edges: HashSet<_> = cm.edges.iter().map(|e| (e.from, e.to, e.kind)).collect();
    assert_eq!(unique_edges.len(), cm.edges.len(), "no duplicate edges");
    assert!(
        cm.nodes
            .iter()
            .all(|n| !n.qualified_name.contains("::tests::"))
    );
    assert_eq!(
        incoming_callers(&cm, seed_id),
        vec!["apex::lib_entry", "apex::main", "replay::run_offline"]
    );

    options.include_tests = true;
    let cm_tests = run_multi_target(None, Some(&names), None, &options).await;
    assert_eq!(
        incoming_callers(&cm_tests, seed_id),
        vec![
            "apex::lib_entry",
            "apex::main",
            "core_lib::tests::test_tick"
        ]
    );
}

#[tokio::test]
async fn prompt_seeds_and_explicit_test_seed_honor_include_tests() {
    let snap = &multi_target_fixture().snap;
    let roles = RoleMap::for_snapshot(snap).expect("role map");
    let (tick_rep, tick_other) = item_copy_pair(snap, &roles, "core_lib::tick");
    let (replay_rep, replay_other) = item_copy_pair(snap, &roles, "replay::run_offline");
    let test_tick = roles.representative(item_copies(snap, "core_lib::tests::test_tick")[0]);
    let test_helper = roles.representative(item_copies(snap, "core_lib::tests::test_helper")[0]);

    // Test seeds are dropped BEFORE effective_prompt_seed_cap when include_tests=false.
    let raw_seeds = [
        (test_tick, 100.0),
        (test_helper, 99.0),
        (tick_rep, 4.0),
        (tick_other, 12.0),
        (replay_other, 6.0),
    ];
    let cm = run_multi_target(Some("tick"), None, Some(&raw_seeds), &opts(2, 0)).await;
    assert_eq!(cm.seeds.len(), 2);
    assert!(cm.seeds.contains(&tick_rep));
    assert!(cm.seeds.contains(&replay_rep));
    let rel = |id| cm.nodes.iter().find(|n| n.id == id).unwrap().relevance;
    assert!((rel(tick_rep) - 1.0).abs() < 1e-5);
    assert!((rel(replay_rep) - 0.7).abs() < 1e-5);

    let only_tests = run_multi_target(Some("tick"), None, Some(&raw_seeds[..2]), &opts(2, 0)).await;
    assert!(only_tests.seeds.is_empty());
    assert_eq!(
        only_tests.diagnostics,
        vec![
            "all 2 resolved seed item(s) were excluded by include_tests=false; \
             pass include_tests=true to include tests"
        ]
    );

    let mut with_tests = opts(2, 0);
    with_tests.include_tests = true;
    let cm_tests = run_multi_target(Some("tick"), None, Some(&raw_seeds), &with_tests).await;
    assert!(cm_tests.seeds.contains(&test_tick));
    assert!(cm_tests.seeds.contains(&test_helper));

    // Explicit test seed stays admitted while its BFS test neighbors are filtered out.
    let names = vec!["core_lib::tests::test_tick".to_string()];
    let mut bfs_opts = opts(20, 1);
    let single = run_multi_target(None, Some(&names), None, &bfs_opts).await;
    assert_qns(
        &single,
        &["core_lib::tests::test_tick", "core_lib::tick"],
        &[
            "core_lib::tests::test_helper",
            "core_lib::tests::test_caller",
        ],
    );

    // Direct edge between two explicit test seeds is preserved even when include_tests=false.
    let pair = vec![
        "core_lib::tests::test_tick".to_string(),
        "core_lib::tests::test_helper".to_string(),
    ];
    let paired = run_multi_target(None, Some(&pair), None, &bfs_opts).await;
    assert!(
        paired
            .edges
            .iter()
            .any(|e| e.from == test_tick && e.to == test_helper)
    );
    assert_qns(&paired, &[], &["core_lib::tests::test_caller"]);

    bfs_opts.include_tests = true;
    let all = run_multi_target(None, Some(&names), None, &bfs_opts).await;
    assert_qns(
        &all,
        &[
            "core_lib::tests::test_helper",
            "core_lib::tests::test_caller",
        ],
        &[],
    );
}

#[tokio::test]
async fn build_codemap_include_snippets_stops_at_short_item_spans() {
    let names = vec!["synthetic_codemap_crate::caller".to_string()];
    let options = CodemapOptions {
        include_snippets: true,
        ..CodemapOptions::default()
    };
    let cm = run_fixture(None, Some(&names), None, &options).await;

    let snippet_of = |qn: &str| {
        cm.nodes
            .iter()
            .find(|n| n.qualified_name == qn)
            .and_then(|n| n.snippet.as_deref())
    };
    assert_eq!(
        snippet_of("synthetic_codemap_crate::callee"),
        Some("pub fn callee() {}")
    );
    assert_eq!(
        snippet_of("synthetic_codemap_crate::caller"),
        Some("pub fn caller() {\n    callee();\n    let _callee_value = callee;\n}")
    );
}
