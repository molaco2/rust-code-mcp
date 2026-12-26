use super::*;
use rmc_graph_model::EMBEDDING_UNIT_ORDINAL_V1;
use std::collections::BTreeMap;

#[cfg(test)]
pub(super) fn for_each_seed_pair<F>(seeds: &[SeedCtx], cross_crate_only: bool, mut visit: F)
where
    F: FnMut(usize, usize),
{
    for_each_seed_pair_until(seeds, cross_crate_only, |i, j| {
        visit(i, j);
        true
    });
}

#[cfg(test)]
fn for_each_seed_pair_until<F>(seeds: &[SeedCtx], cross_crate_only: bool, mut visit: F) -> bool
where
    F: FnMut(usize, usize) -> bool,
{
    if !cross_crate_only {
        for i in 0..seeds.len() {
            for j in (i + 1)..seeds.len() {
                if !visit(i, j) {
                    return false;
                }
            }
        }
        return true;
    }

    let mut by_crate: BTreeMap<Option<NodeId>, Vec<usize>> = BTreeMap::new();
    for (index, seed) in seeds.iter().enumerate() {
        by_crate.entry(seed.node.crate_id).or_default().push(index);
    }
    let groups: Vec<Vec<usize>> = by_crate.into_values().collect();
    for left_index in 0..groups.len() {
        for right_index in (left_index + 1)..groups.len() {
            for &left in &groups[left_index] {
                for &right in &groups[right_index] {
                    if !visit(left, right) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

pub(super) fn nid(byte: u8) -> NodeId {
    let mut id = [0u8; 32];
    id[0] = byte;
    NodeId::from_raw_bytes(id)
}

pub(super) fn seed_ctx(
    byte: u8,
    qualified_name: &str,
    crate_byte: u8,
    content_hash: [u8; 16],
    cached_vec: Vec<f32>,
) -> SeedCtx {
    seed_ctx_with_kind(
        byte,
        qualified_name,
        crate_byte,
        content_hash,
        cached_vec,
        ItemKind::Function,
    )
}

pub(super) fn seed_ctx_with_kind(
    byte: u8,
    qualified_name: &str,
    crate_byte: u8,
    content_hash: [u8; 16],
    cached_vec: Vec<f32>,
    item_kind: ItemKind,
) -> SeedCtx {
    SeedCtx {
        id: nid(byte),
        node: Node {
            id: nid(byte),
            kind: NodeKind::Item,
            display_name: qualified_name
                .rsplit("::")
                .next()
                .unwrap_or(qualified_name)
                .to_string(),
            qualified_name: qualified_name.to_string(),
            crate_id: Some(nid(crate_byte)),
            parent_id: None,
            item_kind: Some(item_kind),
            file: Some(format!("src/{byte}.rs")),
            span: Some((u32::from(byte), u32::from(byte) + 1)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        unit_kind: EmbeddingUnitKind::Body,
        unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
        split_part: 0,
        split_total: 1,
        truncated: false,
        input_hash: content_hash,
        cached_vec,
    }
}

pub(super) fn split_seed_ctx(
    byte: u8,
    qualified_name: &str,
    unit_ordinal: u16,
    split_total: u16,
    content_hash: [u8; 16],
    cached_vec: Vec<f32>,
) -> SeedCtx {
    let mut seed = seed_ctx(byte, qualified_name, 10, content_hash, cached_vec);
    seed.unit_kind = EmbeddingUnitKind::SplitBody;
    seed.unit_ordinal = unit_ordinal;
    seed.split_part = unit_ordinal;
    seed.split_total = split_total;
    seed
}

pub(super) fn scoring_request(
    seeds: Vec<SeedCtx>,
    output_mode: &str,
) -> SemanticOverlapScoringRequest {
    let seed_count = seeds.len();
    SemanticOverlapScoringRequest {
        seeds,
        scope: SemanticOverlapScope {
            directory: "/workspace".to_string(),
            crate_name: Some("crate".to_string()),
            item_kind: Some("Function".to_string()),
            seed_count,
        },
        threshold: 0.8,
        limit: 50,
        offset: 0,
        summary: false,
        max_cluster_size: 15,
        output_mode: output_mode.to_string(),
        cross_crate_only: false,
        top_k_per_node: DEFAULT_TOP_K_PER_NODE,
        max_scored_pairs: DEFAULT_MAX_SCORED_PAIRS,
        max_emitted_edges: DEFAULT_MAX_EMITTED_EDGES,
        excluded_trivial_kind_count: 0,
        include_trivial_kinds: false,
        min_cluster_size: MIN_CLUSTER_SIZE_DEFAULT,
        cohesion_floor: None,
        clustering_mode: ClusteringMode::SingleLinkage,
        surface_exact_first: false,
    }
}

/// Build a scoring request the way `run_semantic_overlaps` would once a
/// `purpose` (intent) was resolved against the model baseline threshold,
/// with no explicit per-knob overrides. Keeps the purpose semantics under
/// test in lockstep with the resolution code without needing a backend.
pub(super) fn scoring_request_for_purpose(
    seeds: Vec<SeedCtx>,
    purpose: Purpose,
    baseline_threshold: f32,
) -> SemanticOverlapScoringRequest {
    let threshold = purpose.default_threshold(baseline_threshold);
    let mut request = scoring_request(seeds, purpose.default_output_mode());
    request.threshold = threshold;
    request.min_cluster_size = purpose.min_cluster_size();
    // Floor is keyed off the baseline, mirroring run_semantic_overlaps.
    request.cohesion_floor = purpose.cohesion_floor(baseline_threshold);
    request.clustering_mode = if matches!(purpose, Purpose::Families) {
        ClusteringMode::CompleteLinkage
    } else {
        ClusteringMode::SingleLinkage
    };
    request.surface_exact_first = matches!(purpose, Purpose::DuplicatePairs);
    request
}

#[test]
fn purpose_default_threshold_raises_for_duplicates_and_lowers_for_families() {
    // duplicate_pairs floors at the "definitely duplicate" 0.95 and never
    // drops below the model baseline; families keeps the baseline directly so
    // uncalibrated profiles never sit below their own cohesion floor.
    assert_eq!(Purpose::DuplicatePairs.default_threshold(0.80), 0.95);
    assert!((Purpose::DuplicatePairs.default_threshold(0.97) - 0.97).abs() < 1e-6);
    assert!((Purpose::Families.default_threshold(0.80) - 0.80).abs() < 1e-6);
    assert!((Purpose::Families.default_threshold(0.85) - 0.85).abs() < 1e-6);

    assert_eq!(Purpose::DuplicatePairs.default_output_mode(), "pairs");
    assert_eq!(Purpose::Families.default_output_mode(), "clusters");
    assert_eq!(
        Purpose::DuplicatePairs.min_cluster_size(),
        MIN_CLUSTER_SIZE_DEFAULT
    );
    assert_eq!(Purpose::Families.min_cluster_size(), 3);
    // Cohesion floor is keyed off the model baseline (re-tightens the lowered
    // family edge threshold), and is None for duplicate_pairs.
    assert_eq!(Purpose::DuplicatePairs.cohesion_floor(0.80), None);
    assert_eq!(Purpose::Families.cohesion_floor(0.80), Some(0.80));
}

#[test]
fn purpose_parse_round_trips_snake_case_and_rejects_unknown() {
    assert_eq!(
        Purpose::parse("duplicate_pairs").unwrap(),
        Purpose::DuplicatePairs
    );
    assert_eq!(Purpose::parse("families").unwrap(), Purpose::Families);
    let err = Purpose::parse("dupes").unwrap_err();
    assert!(matches!(err, GraphSimilarityError::InvalidPurpose(ref s) if s == "dupes"));
    // serde snake_case rename matches the hand parser.
    let json = serde_json::to_string(&Purpose::DuplicatePairs).unwrap();
    assert_eq!(json, "\"duplicate_pairs\"");
}

#[test]
fn semantic_overlap_trivial_kind_filter_defaults_and_override() {
    let seed_pair = |byte, kind| {
        let ctx = seed_ctx_with_kind(
            byte,
            &format!("crate::item_{byte}"),
            10,
            [byte; 16],
            vec![1.0, 0.0],
            kind,
        );
        (ctx.id, ctx.node)
    };
    let make_seeds = || {
        vec![
            seed_pair(1, ItemKind::Function),
            seed_pair(2, ItemKind::EnumVariant),
            seed_pair(3, ItemKind::AssocConst),
            seed_pair(4, ItemKind::AssocType),
            seed_pair(5, ItemKind::Static),
        ]
    };

    let mut default_seeds = make_seeds();
    let excluded = filter_trivial_similarity_seeds(&mut default_seeds, false);
    let kept_kinds: Vec<ItemKind> = default_seeds
        .iter()
        .filter_map(|(_, node)| node.item_kind)
        .collect();
    assert_eq!(excluded, 3);
    assert_eq!(kept_kinds, vec![ItemKind::Function, ItemKind::Static]);

    let mut override_seeds = make_seeds();
    let excluded = filter_trivial_similarity_seeds(&mut override_seeds, true);
    assert_eq!(excluded, 0);
    assert_eq!(override_seeds.len(), 5);
}

use crate::role_fixture;

/// The seed kinds of the role tests: trivial kinds out, derived members in (no derive in the
/// role fixture).
const LEGACY_SEED_KINDS: SeedKindFilter = SeedKindFilter {
    include_trivial_kinds: false,
    include_derived: true,
};

fn seeds_for(snap: &OpenedSnapshot, roles: RoleFilter) -> SimilaritySeedEnumeration {
    enumerate_similarity_seeds_with_options(snap, None, None, roles, LEGACY_SEED_KINDS).unwrap()
}

fn seed_names(enumeration: &SimilaritySeedEnumeration) -> Vec<String> {
    let mut names: Vec<String> = enumeration
        .seeds
        .iter()
        .map(|(_, node)| node.qualified_name.clone())
        .collect();
    names.sort();
    names
}

#[test]
fn seeds_are_one_node_for_each_item_with_the_default_role_filter() {
    use role_fixture::*;
    let fixture = RoleFixture::new();
    let snap = &fixture.snapshot;
    let enumeration = seeds_for(snap, RoleFilter::PRODUCTION);
    // `app::prod` has a lib copy and a lib-test copy: one seed.
    assert_eq!(seed_names(&enumeration), names(&[PRODUCTION_ITEMS]));
    assert_eq!(
        enumeration.excluded_by_role,
        ExcludedByRole {
            test: TEST_ITEMS.len(),
            test_support: TEST_SUPPORT_ITEMS.len(),
            example_bench: EXAMPLE_BENCH_ITEMS.len(),
        }
    );
    // `app::g` stays a seed, marked unknown.
    assert_eq!(enumeration.unknown_role_items, 1);
    let g = enumeration
        .seeds
        .iter()
        .find(|(_, node)| node.qualified_name == "app::g")
        .map(|(id, _)| *id)
        .unwrap();
    assert_eq!(enumeration.roles.get(&g), Some(&CodeRole::Unknown));
    // The seed of a production item is its lib copy, not its lib-test copy. (`app::g` exists only
    // in the lib-test copy.)
    let rtxn = snap.read_txn().unwrap();
    for (id, node) in &enumeration.seeds {
        if enumeration.roles.get(id) != Some(&CodeRole::Production) {
            continue;
        }
        let kind = node
            .crate_id
            .and_then(|krate| snap.node_by_id(&rtxn, krate).unwrap())
            .and_then(|krate| krate.crate_target_kind);
        assert_ne!(kind.as_deref(), Some("test"), "{}", node.qualified_name);
    }
}

#[test]
fn role_flags_add_test_support_example_and_bench_seeds() {
    use role_fixture::*;
    let fixture = RoleFixture::new();
    let snap = &fixture.snapshot;
    let tests = RoleFilter {
        include_tests: true,
        include_examples: false,
    };
    let enumeration = seeds_for(snap, tests);
    assert_eq!(
        seed_names(&enumeration),
        names(&[PRODUCTION_ITEMS, TEST_ITEMS, TEST_SUPPORT_ITEMS])
    );
    assert_eq!(
        enumeration.excluded_by_role,
        ExcludedByRole {
            test: 0,
            test_support: 0,
            example_bench: EXAMPLE_BENCH_ITEMS.len(),
        }
    );
    let all = seeds_for(snap, RoleFilter::ALL);
    let all_names = seed_names(&all);
    assert_eq!(
        all_names,
        names(&[
            PRODUCTION_ITEMS,
            TEST_ITEMS,
            TEST_SUPPORT_ITEMS,
            EXAMPLE_BENCH_ITEMS
        ])
    );
    assert_eq!(all.excluded_by_role.total(), 0);
    // No item is a seed two times, with every role admitted.
    assert!(all_names.windows(2).all(|pair| pair[0] != pair[1]));
}

#[test]
fn the_cost_estimate_uses_the_same_seeds_and_the_old_alias() {
    use role_fixture::*;
    let fixture = RoleFixture::new();
    let snap = &fixture.snapshot;
    let default = estimate_semantic_overlap_cost(snap, &SemanticOverlapOptions::default()).unwrap();
    assert_eq!(default.seed_count, PRODUCTION_ITEMS.len());
    assert_eq!(
        default.candidate_pair_count,
        pair_count_of(PRODUCTION_ITEMS.len())
    );
    let with_tests = estimate_semantic_overlap_cost(
        snap,
        &SemanticOverlapOptions {
            include_tests: Some(true),
            include_examples: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    let every_role = PRODUCTION_ITEMS.len()
        + TEST_ITEMS.len()
        + TEST_SUPPORT_ITEMS.len()
        + EXAMPLE_BENCH_ITEMS.len();
    assert_eq!(with_tests.seed_count, every_role);
    assert_eq!(with_tests.candidate_pair_count, pair_count_of(every_role));
    // `skip_test_chunks = false` is the old spelling of `include_tests = true`.
    let alias = estimate_semantic_overlap_cost(
        snap,
        &SemanticOverlapOptions {
            skip_test_chunks: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        alias.seed_count,
        PRODUCTION_ITEMS.len() + TEST_ITEMS.len() + TEST_SUPPORT_ITEMS.len()
    );
}

#[test]
fn copies_of_one_item_give_no_pair_and_use_no_budget() {
    use role_fixture::*;
    let fixture = RoleFixture::new();
    let snap = &fixture.snapshot;
    let enumeration = seeds_for(snap, RoleFilter::ALL);
    // The same vector for every seed: every pair passes the threshold.
    let seeds: Vec<SeedCtx> = enumeration
        .seeds
        .iter()
        .enumerate()
        .map(|(index, (id, node))| SeedCtx {
            id: *id,
            node: node.clone(),
            unit_kind: EmbeddingUnitKind::Body,
            unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
            split_part: 0,
            split_total: 1,
            truncated: false,
            input_hash: [index as u8; 16],
            cached_vec: vec![1.0, 0.0],
        })
        .collect();
    let seed_count = seeds.len();
    let mut request = scoring_request(seeds, "pairs");
    request.limit = usize::MAX;
    request.top_k_per_node = 0;
    let output = score_semantic_overlaps(request);
    // Every scored pair is a pair of two distinct items.
    assert_eq!(
        output.scan_stats.scored_pair_count,
        pair_count_of(seed_count)
    );
    let pairs = output.pairs.unwrap();
    assert_eq!(pairs.len(), pair_count_of(seed_count));
    assert!(
        pairs
            .iter()
            .all(|pair| pair.a.qualified_name != pair.b.qualified_name)
    );
}

fn pair_count_of(items: usize) -> usize {
    items * items.saturating_sub(1) / 2
}

/// `summary` output drops the file and the span of each item, but it keeps the item's role: the
/// roles are recorded with the same summary items that the output renders.
#[test]
fn summary_output_keeps_the_role_of_each_item() {
    use role_fixture::*;
    let fixture = RoleFixture::new();
    let snap = &fixture.snapshot;
    let enumeration = seeds_for(snap, RoleFilter::ALL);
    let seeds: Vec<SeedCtx> = enumeration
        .seeds
        .iter()
        .enumerate()
        .map(|(index, (id, node))| SeedCtx {
            id: *id,
            node: node.clone(),
            unit_kind: EmbeddingUnitKind::Body,
            unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
            split_part: 0,
            split_total: 1,
            truncated: false,
            input_hash: [index as u8; 16],
            cached_vec: vec![1.0, 0.0],
        })
        .collect();
    let mut request = scoring_request(seeds, "pairs");
    request.limit = usize::MAX;
    request.top_k_per_node = 0;
    request.summary = true;
    let output = score_semantic_overlaps(request);
    let expected: HashMap<String, CodeRole> = enumeration
        .seeds
        .iter()
        .map(|(id, node)| (node.qualified_name.clone(), enumeration.roles[id]))
        .collect();
    let mut item_roles_by_id = HashMap::with_capacity(enumeration.seeds.len());
    let item_roles = enumeration
        .seeds
        .iter()
        .map(|(id, node)| {
            let item = node_to_similarity_item(*id, node, true);
            assert_eq!(item.node_id, Some(*id));
            let role = enumeration.roles[id];
            item_roles_by_id.insert(*id, role);
            ((item.qualified_name, item.file, item.span), role)
        })
        .collect();
    let run = SemanticOverlapsRun {
        output,
        role_filter: RoleFilter::ALL,
        excluded_by_role: ExcludedByRole::default(),
        unknown_role_items: 0,
        excluded_derived: 0,
        oversized_cluster_drops: OversizedClusterDropStats::default(),
        baseline_threshold: None,
        diagnostics: Vec::new(),
        item_roles,
        item_roles_by_id,
    };
    let json = run.to_json().unwrap();
    let pairs = json["pairs"].as_array().unwrap();
    assert!(!pairs.is_empty());
    for pair in pairs {
        for side in ["a", "b"] {
            let end = &pair[side];
            assert!(
                end.get("file").is_none_or(serde_json::Value::is_null),
                "{end}"
            );
            assert!(
                end.get("node_id").is_none(),
                "node_id must stay skipped from wire JSON: {end}"
            );
            let name = end["qualified_name"].as_str().unwrap();
            assert_eq!(
                end["role"],
                serde_json::json!(expected[name].label()),
                "{end}"
            );
        }
    }
}

/// Summary-mode rows for two distinct declarations sharing a `qualified_name` retain their own
/// `node_id` and resolve their exact role via `item_roles_by_id` without cross-contamination.
#[test]
fn summary_output_disambiguates_colliding_qualified_names_by_node_id() {
    let prod_id = nid(11);
    let test_id = nid(22);
    let mut prod_node = seed_ctx(11, "dup::shared_fn", 1, [1; 16], vec![1.0, 0.0]);
    prod_node.node.file = Some("src/prod.rs".to_string());
    prod_node.node.span = Some((0, 20));
    let mut test_node = seed_ctx(22, "dup::shared_fn", 2, [2; 16], vec![1.0, 0.0]);
    test_node.node.file = Some("src/test.rs".to_string());
    test_node.node.span = Some((30, 50));

    let enumeration = SimilaritySeedEnumeration {
        seeds: vec![
            (prod_id, prod_node.node.clone()),
            (test_id, test_node.node.clone()),
        ],
        roles: HashMap::from([(prod_id, CodeRole::Production), (test_id, CodeRole::Test)]),
        excluded_trivial_kind_count: 0,
        excluded_derived: 0,
        excluded_by_role: ExcludedByRole::default(),
        unknown_role_items: 0,
    };
    let embeddings = HashMap::from([
        (
            prod_id,
            vec![crate::cache::ResolvedEmbedding {
                unit_kind: EmbeddingUnitKind::Body,
                unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
                split_part: 0,
                split_total: 1,
                truncated: false,
                input_hash: [1; 16],
                vector: vec![1.0, 0.0],
            }],
        ),
        (
            test_id,
            vec![crate::cache::ResolvedEmbedding {
                unit_kind: EmbeddingUnitKind::Body,
                unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
                split_part: 0,
                split_total: 1,
                truncated: false,
                input_hash: [2; 16],
                vector: vec![1.0, 0.0],
            }],
        ),
    ]);
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").expect("backend");
    let plan = OverlapPlan::new(
        SemanticOverlapOptions {
            summary: Some(true),
            output_mode: Some("clusters".to_string()),
            threshold: Some(0.5),
            include_tests: Some(true),
            ..Default::default()
        },
        &backend,
    )
    .expect("plan");
    let (request, parts) = plan.scoring_request(Path::new("/ws"), enumeration, embeddings);
    let scored = score_semantic_overlaps_with_stats(request);
    let run = parts.into_run(scored);

    let clusters = run.output.clusters.as_ref().expect("clusters");
    assert_eq!(clusters.len(), 1);
    let members = &clusters[0].members;
    assert_eq!(members.len(), 2);
    assert!(members.iter().all(|m| m.file.is_none() && m.span.is_none()));
    let prod_item = members
        .iter()
        .find(|m| m.node_id == Some(prod_id))
        .expect("prod member retains prod_id");
    let test_item = members
        .iter()
        .find(|m| m.node_id == Some(test_id))
        .expect("test member retains test_id");
    assert_eq!(run.role_of(prod_item), Some(CodeRole::Production));
    assert_eq!(run.role_of(test_item), Some(CodeRole::Test));
}

#[test]
fn built_in_derive_header_text_is_one_empty_automatically_derived_trait_impl() {
    use crate::derived::is_builtin_derive_header_text;
    assert!(is_builtin_derive_header_text(
        "#[automatically_derived] impl ::core::clone::Clone for A {}"
    ));
    assert!(is_builtin_derive_header_text(
        "#[automatically_derived]\nimpl<T: ::core::fmt::Debug> ::core::fmt::Debug for W<T> {}"
    ));
    // A hand-written impl, a proc-macro impl with a body, an inherent impl, and two items.
    assert!(!is_builtin_derive_header_text(
        "impl Clone for C { fn clone(&self) -> Self { C } }"
    ));
    assert!(!is_builtin_derive_header_text(
        "#[automatically_derived] impl Clone for A { fn clone(&self) -> Self { *self } }"
    ));
    assert!(!is_builtin_derive_header_text(
        "#[automatically_derived] impl A {}"
    ));
    assert!(!is_builtin_derive_header_text(
        "#[automatically_derived] impl Clone for A {}\n#[automatically_derived] impl Copy for A {}"
    ));
    assert!(!is_builtin_derive_header_text("not rust {"));
}

const DERIVE_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = 'derives'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    (
        "src/lib.rs",
        "#[derive(Clone)]\npub struct A {\n    pub x: u32,\n}\n\
         #[derive(Clone)]\npub struct B {\n    pub y: u32,\n}\n\
         pub struct C {\n    pub z: u32,\n}\n\
         impl Clone for C {\n    fn clone(&self) -> Self {\n        C { z: self.z }\n    }\n}\n",
    ),
];

fn clone_members(enumeration: &SimilaritySeedEnumeration) -> Vec<String> {
    seed_names(enumeration)
        .into_iter()
        .filter(|name| name.ends_with("::clone"))
        .collect()
}

#[test]
fn built_in_derive_members_are_overlap_seeds_only_on_request() {
    let fixture = rmc_graph_build::WorkspaceFixture::new("similarity-derives", DERIVE_FILES)
        .expect("write fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declarations");
    let snap = fixture.publish(&graph).expect("publish declaration graph");

    let all = enumerate_similarity_seeds_with_options(
        &snap,
        None,
        None,
        RoleFilter::ALL,
        SeedKindFilter {
            include_trivial_kinds: false,
            include_derived: true,
        },
    )
    .unwrap();
    let all_clones = clone_members(&all);
    assert_eq!(all_clones.len(), 3, "{all_clones:?}");
    assert_eq!(all.excluded_derived, 0);

    let default = enumerate_similarity_seeds_with_options(
        &snap,
        None,
        None,
        RoleFilter::ALL,
        SeedKindFilter {
            include_trivial_kinds: false,
            include_derived: false,
        },
    )
    .unwrap();
    // Only the hand-written `<C as Clone>::clone` stays; the two derived members go.
    let default_clones = clone_members(&default);
    assert_eq!(default_clones.len(), 1, "{default_clones:?}");
    assert!(default_clones[0].contains("<C as "), "{default_clones:?}");
    assert_eq!(default.excluded_derived, 2);
    // The types themselves stay seeds.
    let names = seed_names(&default);
    for adt in ["derives::A", "derives::B", "derives::C"] {
        assert!(names.iter().any(|name| name == adt), "{adt} in {names:?}");
    }
}

#[test]
fn overlap_plan_uses_the_profile_cutoffs_and_explicit_values_win() {
    let plan = |backend: &EmbeddingBackend, purpose: Option<Purpose>, threshold: Option<f32>| {
        let options = SemanticOverlapOptions {
            purpose,
            threshold,
            ..SemanticOverlapOptions::default()
        };
        OverlapPlan::new(options, backend).unwrap()
    };
    let close = |a: f32, b: f32| (a - b).abs() < 1e-6;

    let mut calibrated = rmc_engine_embeddings::EmbeddingProfile::parse("local-gpu-small").unwrap();
    calibrated.overlap_thresholds = Some(rmc_engine_embeddings::OverlapThresholds {
        baseline_milli: 940,
        duplicate_milli: 970,
        family_milli: 955,
        similar_to_strong_milli: 930,
    });
    let voyage = EmbeddingBackend::from_profile(calibrated);
    assert!(close(
        plan(&voyage, Some(Purpose::DuplicatePairs), None).threshold,
        0.97
    ));
    let families = plan(&voyage, Some(Purpose::Families), None);
    assert!(close(families.threshold, 0.955));
    assert!(close(families.cohesion_floor.unwrap(), 0.94));
    assert_eq!(families.clustering_mode, ClusteringMode::CompleteLinkage);
    assert!(close(plan(&voyage, None, None).threshold, 0.94));
    let overridden = plan(&voyage, Some(Purpose::Families), Some(0.5));
    assert!(close(overridden.threshold, 0.5));
    assert!(close(overridden.cohesion_floor.unwrap(), 0.5));

    // A profile with no measured cutoffs keeps its baseline for families (no <
    // baseline paradox).
    let local = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    assert!(close(
        plan(&local, Some(Purpose::DuplicatePairs), None).threshold,
        0.95
    ));
    let families = plan(&local, Some(Purpose::Families), None);
    assert!(close(families.threshold, 0.80));
    assert!(close(families.cohesion_floor.unwrap(), 0.80));
    assert_eq!(families.clustering_mode, ClusteringMode::CompleteLinkage);
}
