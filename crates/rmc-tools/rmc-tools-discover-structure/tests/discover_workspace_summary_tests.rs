// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::discover::*;
use rmc_graph_model::NodeKind;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Output-7 step 17: a named test, example, or bench target kind turns on its role for the request
/// (with an advisory diagnostic), and an explicit `false` for that role is a request error.
#[test]
fn a_named_target_kind_turns_on_its_role_or_conflicts_with_an_explicit_false() {
    let implied = |kinds: &[CrateTargetKind], tests: Option<bool>, examples: Option<bool>| {
        implied_role_filter(
            "workspace_overview",
            "include_target_kinds",
            kinds,
            tests,
            examples,
        )
    };
    let (filter, diagnostic) = implied(&[CrateTargetKind::Test], None, None).unwrap();
    assert!(filter.include_tests && !filter.include_examples);
    let diagnostic = serde_json::to_value(diagnostic.expect("advisory diagnostic")).unwrap();
    assert_eq!(diagnostic["kind"], "role_filter_implied");
    assert_eq!(diagnostic["because"], "include_target_kinds");
    assert_eq!(diagnostic["enabled"], serde_json::json!(["include_tests"]));
    assert_eq!(diagnostic["target_kinds"], serde_json::json!(["test"]));

    let error = implied(&[CrateTargetKind::Test], Some(false), None).unwrap_err();
    assert!(
        error.message.contains("include_tests is false"),
        "{}",
        error.message
    );

    let (filter, diagnostic) = implied(
        &[CrateTargetKind::Bench, CrateTargetKind::Lib],
        Some(true),
        None,
    )
    .unwrap();
    assert!(filter.include_tests && filter.include_examples);
    let diagnostic = serde_json::to_value(diagnostic.expect("advisory diagnostic")).unwrap();
    assert_eq!(
        diagnostic["enabled"],
        serde_json::json!(["include_examples"])
    );
    assert_eq!(diagnostic["target_kinds"], serde_json::json!(["bench"]));

    let (filter, diagnostic) = implied(&[CrateTargetKind::Lib], None, None).unwrap();
    assert!(!filter.include_tests && !filter.include_examples);
    assert!(diagnostic.is_none());
    let (filter, diagnostic) = implied(&[], Some(true), Some(false)).unwrap();
    assert!(filter.include_tests && !filter.include_examples);
    assert!(diagnostic.is_none());
}

#[test]
fn workspace_overview_sort_matches_centrality_then_name() {
    let mut rows = vec![
        (
            synthetic_node_id(1),
            test_crate_node(1, "omega"),
            CrateTargetKind::Lib,
        ),
        (
            synthetic_node_id(2),
            test_crate_node(2, "zeta"),
            CrateTargetKind::Lib,
        ),
        (
            synthetic_node_id(3),
            test_crate_node(3, "alpha"),
            CrateTargetKind::Lib,
        ),
        (
            synthetic_node_id(4),
            test_crate_node(4, "middle"),
            CrateTargetKind::Lib,
        ),
    ];
    let metric_by_id: HashMap<NodeId, CrateMetric> = [
        test_crate_metric(2, "zeta", 1, 1),
        test_crate_metric(3, "alpha", 2, 0),
        test_crate_metric(4, "middle", 1, 0),
    ]
    .into_iter()
    .map(|metric| (metric.crate_id, metric))
    .collect();

    sort_workspace_overview_rows(&mut rows, &metric_by_id);

    let names = rows
        .iter()
        .map(|(_, node, _)| node.qualified_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["alpha", "zeta", "middle", "omega"]);
}

#[test]
fn workspace_overview_metrics_include_centrality() {
    // afferent 1, efferent 2: instability 2/3.
    let metric = test_crate_metric(5, "core", 1, 2);

    let metrics = workspace_overview_metrics(&metric);

    assert_eq!(metrics["centrality"], serde_json::json!(3));
    assert_eq!(metrics["afferent"], serde_json::json!(1));
    assert_eq!(metrics["efferent"], serde_json::json!(2));
    assert_eq!(metrics["item_count"], serde_json::json!(7));
    // Ratios are serialized with 2 decimals.
    assert_eq!(metrics["instability"], serde_json::json!(0.67));
    assert_eq!(metrics["abstractness"], serde_json::json!(0.25));
    // The crate candidate carries the target kind; the metrics do not repeat it.
    assert!(metrics.get("target_kind").is_none(), "{metrics:#?}");
}

#[test]
fn workspace_overview_summary_omits_preview_and_keeps_requested_metrics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_cluster_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    assert!(readiness.is_fresh());

    let params = || WorkspaceOverviewParams {
        profile: Some(crate::params::WorkspaceOverviewProfile::All),
        include_target_kinds: None,
        detail: Some(WorkspaceOverviewDetail::Full),
        include_metrics: Some(true),
        include_readiness: None,
        embedding_profile: None,
        include_tests: None,
        include_examples: None,
    };
    let full = workspace_overview(
        &workspace.display().to_string(),
        &readiness,
        params(),
        ListPage {
            offset: 0,
            limit: 10,
            summary: false,
        },
    )
    .expect("full workspace overview");
    // Step 11 (output-7): no preview, because the details give the same metrics.
    assert!(full.candidates[0].preview.is_none(), "{full:#?}");
    // One list: include_metrics puts the metrics in the crate candidate.
    let details = full.candidates[0].details.as_ref().expect("details");
    assert!(details.get("afferent").is_some(), "{details:#?}");
    // ID policy (PR-7): the raw `CrateMetric.crate_id` byte array must not
    // leak into the overview.
    let serialized = serde_json::to_string(&full).expect("serialize full overview");
    assert!(!serialized.contains("crate_id"), "{serialized}");
    assert!(!serialized.contains("crates_meta"), "{serialized}");

    let summary_page = ListPage {
        offset: 0,
        limit: 10,
        summary: true,
    };
    let summary = workspace_overview(
        &workspace.display().to_string(),
        &readiness,
        params(),
        summary_page,
    )
    .expect("summary workspace overview");
    assert!(summary.candidates[0].preview.is_none(), "{summary:#?}");
    // The requested metrics stay in summary mode.
    let details = summary.candidates[0].details.as_ref().expect("metrics");
    assert!(details.get("instability").is_some(), "{details:#?}");

    let lean = workspace_overview(
        &workspace.display().to_string(),
        &readiness,
        WorkspaceOverviewParams {
            include_metrics: None,
            ..params()
        },
        summary_page,
    )
    .expect("summary workspace overview without metrics");
    assert!(lean.candidates[0].details.is_none(), "{lean:#?}");
}

/// TM-03 close bar: on a workspace with 90 crate targets, a `limit=40`
/// overview serializes at most 40 crate rows with metrics (never one per
/// workspace target), every candidate carries a target kind that tells a
/// package's lib target from its test target, and the DEFAULT response
/// stays under 4,000 tokens.
#[test]
fn workspace_overview_pages_metric_rows_and_defaults_under_the_token_budget() {
    const PACKAGES: u16 = 45;
    const LIMIT: usize = 40;

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_many_target_snapshot(&workspace, PACKAGES);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    assert!(readiness.is_fresh());

    let directory = workspace.display().to_string();
    let page = ListPage {
        offset: 0,
        limit: LIMIT,
        summary: false,
    };
    // The test targets have no root module of the lib's source, so they are integration tests
    // (`include_tests`), not cfg(test) copies of the libs.
    let params = |include_metrics: bool| WorkspaceOverviewParams {
        profile: Some(crate::params::WorkspaceOverviewProfile::All),
        include_target_kinds: None,
        // The default detail: what a caller gets without asking.
        detail: None,
        include_metrics: Some(include_metrics),
        include_readiness: None,
        embedding_profile: None,
        include_tests: Some(true),
        include_examples: None,
    };

    // Production code by default: the test targets are removed and counted.
    let production = workspace_overview(
        &directory,
        &readiness,
        WorkspaceOverviewParams {
            include_tests: None,
            ..params(true)
        },
        page,
    )
    .expect("production workspace overview");
    assert_eq!(
        production.list_meta.total_match_count,
        usize::from(PACKAGES)
    );
    assert!(
        production
            .candidates
            .iter()
            .all(|candidate| candidate.target_kind == Some(CrateTargetKind::Lib)),
        "{production:#?}"
    );
    assert!(
        production.diagnostics.iter().any(|diagnostic| matches!(
            diagnostic,
            DiscoverDiagnostic::RoleFilter {
                mode: "workspace_overview",
                ..
            }
        )),
        "{:#?}",
        production.diagnostics
    );

    let mut with_metrics = workspace_overview(&directory, &readiness, params(true), page)
        .expect("workspace overview with metrics");
    finalize_response(&mut with_metrics, Instant::now());

    // Every crate target is counted, but only the page is serialized.
    assert_eq!(
        with_metrics.list_meta.total_match_count,
        usize::from(PACKAGES) * 2
    );
    let rows = &with_metrics.candidates;
    assert!(
        rows.len() <= LIMIT,
        "{} crate rows for limit {LIMIT}",
        rows.len()
    );
    assert_eq!(with_metrics.list_meta.returned_match_count, rows.len());
    for candidate in rows {
        assert!(candidate.target_kind.is_some(), "{candidate:#?}");
        let details = candidate.details.as_ref().expect("metrics");
        assert!(details.get("afferent").is_some(), "{details:#?}");
        assert!(details.get("target_kind").is_none(), "{details:#?}");
        // A test target is marked with its role.
        if candidate.target_kind == Some(CrateTargetKind::Test) {
            assert_eq!(details["role"], serde_json::json!("test"), "{details:#?}");
        }
    }
    // The two targets of one package are distinguishable: same
    // qualified_name, different target_kind.
    assert_eq!(rows[0].qualified_name, rows[1].qualified_name);
    assert_eq!(rows[0].target_kind, Some(CrateTargetKind::Lib));
    assert_eq!(rows[1].target_kind, Some(CrateTargetKind::Test));
    let serialized = serde_json::to_value(&with_metrics).expect("serialize");
    assert!(
        serialized["summary"]["workspace_overview"]
            .get("crates")
            .is_none(),
        "{serialized:#}"
    );

    // output-9 step 6: the `matched_*` totals count only the rows of the kind filter; with no
    // kind filter (`profile: all`), they are the workspace totals.
    let totals_of = |response: &DiscoverResponse| {
        response
            .summary
            .as_ref()
            .and_then(|summary| summary.workspace_overview.as_ref())
            .and_then(|overview| overview.totals.clone())
            .expect("totals")
    };
    let all_totals = totals_of(&with_metrics);
    assert_eq!(
        all_totals["matched_crate_targets"],
        usize::from(PACKAGES) * 2
    );
    assert_eq!(
        all_totals["matched_items"], all_totals["items"],
        "{all_totals:#}"
    );
    assert_eq!(
        all_totals["matched_modules"], all_totals["modules"],
        "{all_totals:#}"
    );
    let tests_only = workspace_overview(
        &directory,
        &readiness,
        WorkspaceOverviewParams {
            include_target_kinds: Some(vec![CrateTargetKind::Test]),
            ..params(false)
        },
        page,
    )
    .expect("test-target workspace overview");
    let test_totals = totals_of(&tests_only);
    assert_eq!(test_totals["matched_crate_targets"], usize::from(PACKAGES));
    assert_eq!(test_totals["items"], all_totals["items"], "{test_totals:#}");
    assert!(
        test_totals["matched_items"].as_u64() < test_totals["items"].as_u64(),
        "{test_totals:#}"
    );
    assert!(
        test_totals["matched_modules"].as_u64() < test_totals["modules"].as_u64(),
        "{test_totals:#}"
    );

    // The default response: compact detail, no metrics, no full stats.
    let mut default = workspace_overview(&directory, &readiness, params(false), page)
        .expect("default workspace overview");
    finalize_response(&mut default, Instant::now());
    let default_overview = default
        .summary
        .as_ref()
        .expect("summary")
        .workspace_overview
        .as_ref()
        .expect("workspace_overview");
    for candidate in &default.candidates {
        let details = candidate.details.as_ref().expect("centrality");
        // The centrality, and the role of a test target.
        let expected = if candidate.target_kind == Some(CrateTargetKind::Test) {
            2
        } else {
            1
        };
        assert_eq!(
            details.as_object().map(|details| details.len()),
            Some(expected),
            "{details:#?}"
        );
    }
    assert!(
        default_overview.graph_stats_all_compilations.is_none(),
        "full totals are opt-in: {default_overview:#?}"
    );
    assert!(default_overview.totals.is_some(), "headline totals stay");
    assert!(
        default
            .candidates
            .iter()
            .all(|candidate| candidate.preview.is_none()),
        "compact detail drops the centrality prose"
    );
    assert!(
        default.token_cost < 4_000,
        "default limit={LIMIT} overview costs {} tokens",
        default.token_cost
    );

    // detail=full restores the whole stats block and every metric of the rows, with no preview
    // text that repeats the metrics (output-7 step 11).
    let full = workspace_overview(
        &directory,
        &readiness,
        WorkspaceOverviewParams {
            detail: Some(WorkspaceOverviewDetail::Full),
            ..params(false)
        },
        page,
    )
    .expect("full workspace overview");
    let full_overview = full
        .summary
        .as_ref()
        .expect("summary")
        .workspace_overview
        .as_ref()
        .expect("workspace_overview");
    assert!(
        full_overview.graph_stats_all_compilations.is_some(),
        "{full_overview:#?}"
    );
    assert!(
        full.candidates[0].preview.is_none(),
        "{:#?}",
        full.candidates[0]
    );
    let details = full.candidates[0].details.as_ref().expect("full details");
    for metric in [
        "centrality",
        "afferent",
        "efferent",
        "item_count",
        "instability",
    ] {
        assert!(details.get(metric).is_some(), "{metric}: {details:#?}");
    }
}

/// A workspace shaped like a real one: `packages` packages, each with a lib
/// target and a test target that SHARE one crate name (TM-03's ambiguity),
/// plus one module and one item under each lib target.
fn persist_synthetic_many_target_snapshot(workspace_root: &Path, packages: u16) -> SnapshotCleanup {
    use rmc_graph_model::{ExtractionModel, workspace_hash};
    use rmc_graph_store::{compute_fingerprint, persist_complete_synthetic_model};

    std::fs::create_dir_all(workspace_root.join("src")).expect("create src");
    let graph_store = workspace_graph_store(workspace_root);
    let _ = rmc_graph_store::clear_workspace_snapshots(&graph_store, false);
    std::fs::write(
        workspace_root.join("Cargo.toml"),
        "[package]\nname = \"many-target-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    let source = "pub fn anchor() -> i32 {\n    1\n}\n";
    std::fs::write(workspace_root.join("src/lib.rs"), source).expect("write lib.rs");

    // Two-byte slot ids, tagged so they can never collide with the
    // `[byte; 32]` ids the other fixtures use.
    let node_id = |slot: u16| {
        let mut raw = [0u8; 32];
        raw[..2].copy_from_slice(&slot.to_be_bytes());
        raw[2] = 0xA5;
        NodeId::from_raw_bytes(raw)
    };
    let workspace_id = node_id(0);
    let mut nodes = BTreeMap::new();
    let mut contains = Vec::new();
    nodes.insert(
        workspace_id,
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "many-target-fixture-workspace".to_string(),
            qualified_name: "many-target-fixture-workspace".to_string(),
            crate_id: None,
            parent_id: None,
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: None,
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    );
    for package in 0..packages {
        let slot = 1 + package * 4;
        let lib_id = node_id(slot);
        let test_id = node_id(slot + 1);
        let module_id = node_id(slot + 2);
        let item_id = node_id(slot + 3);
        let crate_name = format!("many_target_fixture_crate_{package:02}");
        let crate_node = |id: NodeId, target_kind: &str| Node {
            id,
            kind: NodeKind::Crate,
            display_name: crate_name.clone(),
            qualified_name: crate_name.clone(),
            crate_id: Some(id),
            parent_id: Some(workspace_id),
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: Some(target_kind.to_string()),
        };
        for node in [
            crate_node(lib_id, "lib"),
            crate_node(test_id, "test"),
            Node {
                id: module_id,
                kind: NodeKind::Module,
                display_name: crate_name.clone(),
                qualified_name: crate_name.clone(),
                crate_id: Some(lib_id),
                parent_id: Some(lib_id),
                item_kind: None,
                file: Some("src/lib.rs".to_string()),
                span: Some((0, source.len() as u32)),
                module_source_file: Some("src/lib.rs".to_string()),
                module_child_dir: Some("src".to_string()),
                visibility: Some("pub".to_string()),
                attributes: Vec::new(),
                crate_target_kind: None,
            },
            Node {
                id: item_id,
                kind: NodeKind::Item,
                display_name: "anchor".to_string(),
                qualified_name: format!("{crate_name}::anchor"),
                crate_id: Some(lib_id),
                parent_id: Some(module_id),
                item_kind: Some(ItemKind::Function),
                file: Some("src/lib.rs".to_string()),
                span: Some((0, source.len() as u32)),
                module_source_file: None,
                module_child_dir: None,
                visibility: Some("pub".to_string()),
                attributes: Vec::new(),
                crate_target_kind: None,
            },
        ] {
            nodes.insert(node.id, node);
        }
        contains.extend([
            (workspace_id, lib_id),
            (workspace_id, test_id),
            (lib_id, module_id),
            (module_id, item_id),
        ]);
    }

    let model = ExtractionModel {
        workspace_root: workspace_root.to_path_buf(),
        workspace_hash: workspace_hash(workspace_root),
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains,
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let fingerprint = compute_fingerprint(&graph_store.workspace()).expect("compute fingerprint");
    persist_complete_synthetic_model(&graph_store, &fingerprint, &model)
        .expect("persist synthetic many-target snapshot");

    SnapshotCleanup { graph_store }
}

#[path = "discover_workspace_summary_crate_edges_tests.rs"]
mod crate_edges;

#[path = "discover_workspace_summary_aggregates_tests.rs"]
mod aggregates;

#[path = "discover_workspace_summary_declarations_tests.rs"]
mod declarations;

/// Step 4a (output-7, defect A8): every role applies `scope.crate_name`; only the roles whose
/// rows have paths apply `scope.module`, and the others refuse it.
#[test]
fn a_module_scope_applies_only_to_the_roles_with_paths() {
    let module = DiscoverScope {
        crate_name: None,
        module: Some("app::tests".to_string()),
    };
    for role in [
        StructuralAggregateRole::CrateMetrics,
        StructuralAggregateRole::NameCollisions,
    ] {
        let error = aggregate_scope(role, Some(&module)).expect_err("a refused module scope");
        assert!(
            error.message.contains("cannot apply scope.module"),
            "{error:?}"
        );
    }
    for role in [
        StructuralAggregateRole::CrateEdges,
        StructuralAggregateRole::DeadPubReport,
    ] {
        assert_eq!(
            aggregate_scope(role, Some(&module)).expect("an applied module scope"),
            AggregateScope::new(None, Some("app::tests"))
        );
    }
    let krate = DiscoverScope {
        crate_name: Some("app".to_string()),
        module: None,
    };
    assert_eq!(
        aggregate_scope(StructuralAggregateRole::CrateMetrics, Some(&krate)).expect("crate scope"),
        AggregateScope::new(Some("app"), None)
    );
    assert_eq!(
        aggregate_scope(StructuralAggregateRole::CrateEdges, None).expect("no scope"),
        AggregateScope::default()
    );
}

/// output-9 step 8: the `detail: full` statistics give one bucket for each visibility. The compat
/// aliases `pub_self` and `private` (the same count as `module_private`) and their notes go,
/// `pub_` is `pub`, and the share has 3 decimals. A `private` count above `module_private` stays
/// as the count of the private restrictions that did not resolve.
#[test]
fn the_full_graph_stats_give_one_bucket_for_each_visibility() {
    use rmc_graph_query::model::{NodeKindCounts, VisibilityCounts, WorkspaceStats};
    let stats = |private: usize| WorkspaceStats {
        nodes: NodeKindCounts::default(),
        items_by_kind: Default::default(),
        bindings_by_kind: Default::default(),
        visibility: VisibilityCounts {
            pub_: 976,
            pub_crate: 444,
            module_private: 2756,
            pub_self: 2756,
            restricted_to: 247,
            private,
        },
        visibility_notes: [("pub_self".to_string(), "alias".to_string())].into(),
        pub_crate_share: 0.312_676_056_338_028_2,
    };
    let value = discover_graph_stats(&stats(2756)).expect("stats");
    assert!(value.get("visibility_notes").is_none(), "{value:#}");
    assert_eq!(value["pub_crate_share"], 0.313);
    let visibility = value["visibility"].as_object().expect("visibility");
    let mut keys: Vec<_> = visibility.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["module_private", "pub", "pub_crate", "restricted_to"],
        "{value:#}"
    );
    assert_eq!(visibility["pub"], 976);
    let value = discover_graph_stats(&stats(2760)).expect("stats");
    assert_eq!(
        value["visibility"]["unresolved_private_restrictions"], 4,
        "{value:#}"
    );
}

fn fresh_snapshot_readiness(
    snapshot: &rmc_graph_store::OpenedSnapshot,
) -> rmc_runtime::readiness::Readiness<'_> {
    rmc_runtime::readiness::Readiness {
        snapshot: Some(snapshot),
        snapshot_state: rmc_runtime::readiness::SnapshotState::Fresh,
        embedded_items_for_profile: 0,
        total_eligible_items: 0,
        bm25_available: false,
        bm25_state: rmc_runtime::readiness::Bm25State::Missing,
        diagnostics: Vec::new(),
    }
}

#[test]
fn forbidden_dependencies_honors_role_filter_and_implied_consumer_kinds() {
    use rmc_tools_test_support::role_fixture::RoleFixture;

    // In RoleFixture:
    // - `app -> shared` is a production dependency
    // - `app -> support` is ONLY inside `#[cfg(test)] mod tests`
    let fixture = RoleFixture::new("forbidden-dep-role-filter");
    let directory = fixture.root().display().to_string();
    let readiness = fresh_snapshot_readiness(&fixture.snapshot);

    let rule_test_only = ForbiddenDependencyRule {
        consumer: "app".to_string(),
        producer: "support".to_string(),
        except: None,
        consumer_kinds: None,
        severity: Some("error".to_string()),
        message: Some("no prod dep on support".to_string()),
    };
    let page = ListPage {
        offset: 0,
        limit: 50,
        summary: false,
    };

    // 1. Default production-only audit: `app -> support` (cfg(test)-only) produces 0 violations,
    //    marks `status.answered: true` because rule_count > 0, and reports excluded test sites.
    let mut prod_resp = structural_summary(
        &directory,
        &readiness,
        StructuralSummaryParams {
            role: StructuralAggregateRole::ForbiddenDependencies,
            scope: None,
            crate_names: None,
            sort_by: None,
            source_scope: None,
            include_symbols: None,
            symbol_limit: None,
            symbol_offset: None,
            include_variants: None,
            include_tests: None,
            include_examples: None,
            rules: Some(vec![rule_test_only.clone()]),
        },
        page,
    )
    .expect("prod forbidden_dependencies");
    finalize_response(&mut prod_resp, Instant::now());
    assert!(
        prod_resp.status.answered && prod_resp.status.exhaustive,
        "passing forbidden_dependencies rules must set answered=true: {:?}",
        prod_resp.status
    );
    let prod_rows = &prod_resp
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("structural_aggregate")
        .rows;
    assert_eq!(prod_rows["totals"]["rule_count"], 1, "{prod_rows:#}");
    assert_eq!(prod_rows["totals"]["violation_count"], 0, "{prod_rows:#}");
    assert_eq!(prod_rows["rules"][0]["verdict"], "pass", "{prod_rows:#}");
    assert!(
        prod_resp.diagnostics.iter().any(|d| matches!(
            d,
            DiscoverDiagnostic::RoleFilter { .. } | DiscoverDiagnostic::RoleFilterLine { .. }
        )),
        "expected role_filter diagnostic for excluded test sites: {:?}",
        prod_resp.diagnostics
    );

    // 2. With include_tests=true: the cfg(test)-only dependency fires a violation.
    let with_tests_resp = structural_summary(
        &directory,
        &readiness,
        StructuralSummaryParams {
            role: StructuralAggregateRole::ForbiddenDependencies,
            scope: None,
            crate_names: None,
            sort_by: None,
            source_scope: None,
            include_symbols: None,
            symbol_limit: None,
            symbol_offset: None,
            include_variants: None,
            include_tests: Some(true),
            include_examples: None,
            rules: Some(vec![rule_test_only]),
        },
        page,
    )
    .expect("tests forbidden_dependencies");
    let test_rows = &with_tests_resp
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("structural_aggregate")
        .rows;
    assert_eq!(test_rows["totals"]["violation_count"], 1, "{test_rows:#}");
    assert_eq!(
        test_rows["violations"][0]["consumer"]["qualified_name"],
        "app"
    );
    assert_eq!(
        test_rows["violations"][0]["producer"]["qualified_name"],
        "support"
    );

    // 3. Explicit consumer_kinds=["test"] with include_tests=false conflicts cleanly.
    let conflict = structural_summary(
        &directory,
        &readiness,
        StructuralSummaryParams {
            role: StructuralAggregateRole::ForbiddenDependencies,
            scope: None,
            crate_names: None,
            sort_by: None,
            source_scope: None,
            include_symbols: None,
            symbol_limit: None,
            symbol_offset: None,
            include_variants: None,
            include_tests: Some(false),
            include_examples: None,
            rules: Some(vec![ForbiddenDependencyRule {
                consumer: "*".to_string(),
                producer: "shared".to_string(),
                except: None,
                consumer_kinds: Some(vec!["test".to_string()]),
                severity: None,
                message: None,
            }]),
        },
        page,
    );
    assert!(
        conflict.is_err(),
        "consumer_kinds=[test] + include_tests=false must conflict"
    );
}

#[test]
fn issue_07_workspace_overview_filtered_target_counts_and_named_hidden_crate() {
    use rmc_tools_test_support::role_fixture::RoleFixture;

    let fixture = RoleFixture::new("issue-07-overview-role-counts");
    let directory = fixture.root().display().to_string();
    let readiness = fresh_snapshot_readiness(&fixture.snapshot);
    let run = |profile, include_tests| {
        let params = WorkspaceOverviewParams {
            profile: Some(profile),
            include_tests,
            ..Default::default()
        };
        let page = crate::response::list_page(&Default::default());
        let mut resp = workspace_overview(&directory, &readiness, params, page).unwrap();
        finalize_response(&mut resp, Instant::now());
        let ov = resp.summary.unwrap().workspace_overview.unwrap();
        let msg = resp.diagnostics.into_iter().find_map(|d| match d {
            DiscoverDiagnostic::RoleFilterLine { message, .. } => Some(message),
            _ => None,
        });
        (ov, resp.candidates.len(), msg)
    };

    // Landing default hides `support` (test_support lib): counts match candidates and name it.
    let (ov, count, msg) = run(WorkspaceOverviewProfile::Landing, None);
    let msg = msg.expect("role_filter line");
    assert_eq!(ov.filtered_target_counts.get("lib"), Some(&2));
    assert_eq!(ov.filtered_target_counts.len(), 1);
    assert_eq!(ov.totals.unwrap()["matched_crate_targets"], 2);
    assert_eq!(count, 2);
    assert!(
        msg.contains("1 crate target left out by role (support)"),
        "{msg}"
    );
    assert!(!msg.contains("1 crate targets"), "{msg}");

    // Profile `all` sums filtered_target_counts == matched_crate_targets and names hidden targets.
    let (ov, count, msg) = run(WorkspaceOverviewProfile::All, None);
    let msg = msg.expect("role_filter line");
    let sum: usize = ov.filtered_target_counts.values().sum();
    assert_eq!(sum as u64, ov.totals.unwrap()["matched_crate_targets"]);
    assert_eq!(sum, count);
    assert!(msg.contains("4 crate targets left out by role ("), "{msg}");
    assert!(msg.contains("support"), "{msg}");

    // Enabling include_tests brings `support` back into filtered_target_counts.
    let (ov, count, _) = run(WorkspaceOverviewProfile::Landing, Some(true));
    assert_eq!(ov.filtered_target_counts.get("lib"), Some(&3));
    assert_eq!(ov.filtered_target_counts.len(), 1);
    assert_eq!(count, 3);
}

#[test]
fn crate_metrics_response_sorted_respects_all_sort_orders() {
    use super::super::workspace_roles::RoleCrateMetric;
    use rmc_graph_model::NodeId;
    use rmc_graph_roles::{CodeRole, ExcludedByRole};

    let mk = |byte: u8, name: &str, afferent: u32, efferent: u32, instability: f64, items: u32| {
        let id = NodeId::from_raw_bytes([byte; 32]);
        RoleCrateMetric {
            krate: RoleCrate {
                id,
                name: name.to_string(),
                target_kind: CrateTargetKind::Lib,
                role: CodeRole::Production,
                package_dir: None,
            },
            metric: CrateMetric {
                crate_id: id,
                crate_name: name.to_string(),
                efferent,
                afferent,
                instability,
                abstractness: 0.0,
                item_count: items,
            },
            module_count: 1,
        }
    };
    let metrics = RoleMetrics {
        metrics: vec![
            mk(1, "zeta", 10, 1, 0.09, 5),
            mk(2, "alpha", 0, 8, 1.0, 20),
            mk(3, "mid", 3, 3, 0.5, 50),
        ],
        excluded_by_role: ExcludedByRole::default(),
        excluded_crates_by_role: ExcludedByRole::default(),
        unknown_role_items: 0,
        items: 75,
        modules: 3,
    };
    let page = ListPage {
        offset: 0,
        limit: 10,
        summary: false,
    };
    let names_for = |sort_by: Option<CrateMetricSortBy>| -> Vec<String> {
        let resp = crate_metrics_response_sorted("/ws", None, &metrics, page, sort_by)
            .expect("crate_metrics_response_sorted");
        resp.summary.unwrap().structural_aggregate.unwrap().rows["metrics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["qualified_name"].as_str().unwrap().to_string())
            .collect()
    };

    assert_eq!(names_for(None), vec!["zeta", "alpha", "mid"]);
    assert_eq!(
        names_for(Some(CrateMetricSortBy::Name)),
        vec!["alpha", "mid", "zeta"]
    );
    assert_eq!(
        names_for(Some(CrateMetricSortBy::Afferent)),
        vec!["zeta", "mid", "alpha"]
    );
    assert_eq!(
        names_for(Some(CrateMetricSortBy::Efferent)),
        vec!["alpha", "mid", "zeta"]
    );
    assert_eq!(
        names_for(Some(CrateMetricSortBy::Instability)),
        vec!["alpha", "mid", "zeta"]
    );
    assert_eq!(
        names_for(Some(CrateMetricSortBy::ItemCount)),
        vec!["mid", "alpha", "zeta"]
    );
}

/// End-to-end tests of `workspace_overview` on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use crate::params::{DiscoverParams, DiscoverRequest};
    use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
    use rmc_tools_test_support::on_point_fixture::{on_point, v2_flat_json};
    use serde_json::{Value, json};

    /// One `workspace_overview` call on the shared fixture, through the mode handler of this
    /// file as `rmc-tools-discover/src/discover.rs` runs it.
    fn overview(params: Value) -> Value {
        let fixture = on_point();
        let arguments = json!({
            "workspace": fixture.directory(),
            "request": { "mode": "workspace_overview", "params": params },
        });
        let params: DiscoverParams = serde_json::from_value(arguments).expect("overview params");
        let DiscoverRequest::WorkspaceOverview(params) = params.request else {
            unreachable!();
        };
        let directory = fixture.directory();
        let backend = resolve_embedding_backend_for_mcp(None, fixture.root()).expect("backend");
        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let guard = fixture.guard();
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        let page = crate::response::list_page(&Default::default());
        let response = super::workspace_overview(&directory, &readiness, params, page);
        v2_flat_json(response.and_then(|mut response| {
            crate::discover::response::finalize_response(&mut response, std::time::Instant::now());
            crate::response::json_result_with_lines(&response, readiness.snapshot)
        }))
    }

    fn crates(response: &Value) -> Vec<(String, String)> {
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
                            row["target_kind"].as_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One `structural_summary` call on the shared fixture, as [`overview`] runs its mode.
    fn summary(params: Value) -> Value {
        let fixture = on_point();
        let arguments = json!({
            "workspace": fixture.directory(),
            "request": { "mode": "structural_summary", "params": params },
        });
        let params: DiscoverParams = serde_json::from_value(arguments).expect("summary params");
        let DiscoverRequest::StructuralSummary(params) = params.request else {
            unreachable!();
        };
        let directory = fixture.directory();
        let backend = resolve_embedding_backend_for_mcp(None, fixture.root()).expect("backend");
        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let guard = fixture.guard();
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        let page = crate::response::list_page(&Default::default());
        let response = super::structural_summary(&directory, &readiness, params, page);
        v2_flat_json(response.and_then(|mut response| {
            crate::discover::response::finalize_response(&mut response, std::time::Instant::now());
            crate::response::json_result_with_lines(&response, readiness.snapshot)
        }))
    }

    /// On-point slice 1 (proposal 7.4.8, defect `07 I-13`): a rule glob that no crate matches, and
    /// an `except` that names no consumer of the rule, get a `never_matches` notice. The package
    /// name `cli` is not the crate name `coding_agent`.
    #[test]
    fn defect_07_i_13_rule_globs_that_match_no_crate_are_named() {
        let response = summary(json!({
            "role": "forbidden_dependencies",
            "rules": [
                { "consumer": "cli", "producer": "store" },
                { "consumer": "agent", "producer": "*", "except": "store" },
                { "consumer": "coding_agent", "producer": "store" },
            ],
        }));
        let notices: Vec<Value> = response["diagnostics"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|row| row["kind"] == "request_notice")
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let fields: Vec<&str> = notices
            .iter()
            .filter_map(|notice| notice["field"].as_str())
            .collect();
        assert_eq!(
            fields,
            [
                "request.params.rules[0].consumer",
                "request.params.rules[1].except"
            ],
            "{response:#}"
        );
        assert!(
            notices
                .iter()
                .all(|notice| notice["notice"] == "never_matches"),
            "{notices:#?}"
        );
        assert!(
            notices[1]["message"]
                .as_str()
                .is_some_and(|text| text.contains("consumer crate only")),
            "{notices:#?}"
        );
        // On-point slice 6b (the rest of `07 I-13`): one verdict for each rule, its patterns
        // echoed, and the note that only direct crate edges are checked.
        let rows = &response["summary"]["structural_aggregate"]["rows"];
        assert_eq!(rows["edges_checked"], "direct", "{rows:#}");
        let rules = rows["rules"].as_array().expect("one verdict for each rule");
        assert_eq!(rules.len(), 3, "{rows:#}");
        for (index, rule) in rules.iter().enumerate() {
            assert_eq!(rule["rule_index"], index, "{rule:#}");
            let count = rule["violation_count"].as_u64().expect("count");
            let verdict = if count == 0 { "pass" } else { "fail" };
            assert_eq!(rule["verdict"], verdict, "{rule:#}");
        }
        assert_eq!(rules[0]["consumer"], "cli", "{rules:#?}");
        assert_eq!(
            rules[0]["verdict"], "pass",
            "a rule that matches no crate passes"
        );
        assert_eq!(rules[1]["except"], "store", "{rules:#?}");
        let total: u64 = rules
            .iter()
            .filter_map(|rule| rule["violation_count"].as_u64())
            .sum();
        assert_eq!(rows["totals"]["violation_count"], total, "{rows:#}");
    }

    /// On-point slice 1 (proposal 7.4.5, defect `01 I-2`): `profile` is a closed, lower-case set.
    #[test]
    fn defect_01_i_2_an_unknown_profile_is_refused() {
        for profile in ["bogus", "All", "ALL"] {
            let arguments = json!({
                "workspace": "/ws",
                "request": { "mode": "workspace_overview", "params": { "profile": profile } },
            });
            let error = serde_json::from_value::<DiscoverParams>(arguments)
                .expect_err("an unknown profile is refused");
            assert!(error.to_string().contains(profile), "{profile}: {error}");
        }
    }

    #[test]
    fn positive_the_all_profile_lists_the_bin() {
        let response = overview(json!({ "profile": "all" }));
        assert!(
            crates(&response).contains(&("coding_agent".to_owned(), "bin".to_owned())),
            "{response:#}"
        );
    }

    #[test]
    fn defect_01_i_3_the_landing_profile_shows_the_bin_or_says_libs_only() {
        let response = overview(json!({}));
        let shows_bin = crates(&response)
            .iter()
            .any(|(name, _)| name == "coding_agent");
        let schema = serde_json::to_value(schemars::schema_for!(
            crate::params::WorkspaceOverviewParams
        ))
        .expect("schema");
        let profile = schema["properties"]["profile"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase();
        let says_libs_only = profile.contains("only");
        assert!(
            shows_bin || says_libs_only,
            "the landing rows {:?} hide the bin, and the schema says `{profile}`",
            crates(&response)
        );
    }

    /// Slice 5b (`01 I-3`, decided): the landing profile lists the lib targets first, then the
    /// bin targets, and the schema says so; `all` keeps the centrality order.
    #[test]
    fn positive_the_landing_profile_lists_the_libs_then_the_bins() {
        let rows = crates(&overview(json!({})));
        let kinds: Vec<&str> = rows.iter().map(|(_, kind)| kind.as_str()).collect();
        let first_bin = kinds.iter().position(|kind| *kind == "bin");
        assert!(first_bin.is_some(), "a bin row: {rows:?}");
        assert!(
            kinds[first_bin.unwrap_or(0)..]
                .iter()
                .all(|kind| *kind == "bin"),
            "the libs come first: {rows:?}"
        );
        assert!(
            kinds.iter().all(|kind| matches!(*kind, "lib" | "bin")),
            "{rows:?}"
        );
        let schema = serde_json::to_value(schemars::schema_for!(
            crate::params::WorkspaceOverviewParams
        ))
        .expect("schema");
        let profile = schema["properties"]["profile"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(profile.contains("then the bin targets"), "{profile}");
    }
}
