//! Role-aware workspace aggregates on real Cargo workspaces: one row for each crate, each source
//! site one time, and production code by default.

use super::*;
use rmc_graph_build::WorkspaceFixture;
use rmc_graph_query::prelude::{SnapshotCratesExt, SnapshotOverlapsExt, SnapshotSurfaceExt};
use rmc_tools_test_support::role_fixture::RoleFixture;

const PRODUCTION: RoleFilter = RoleFilter::PRODUCTION;
const TESTS: RoleFilter = RoleFilter {
    include_tests: true,
    include_examples: false,
};

fn edge<'a>(
    edges: &'a RoleEdges,
    consumer: &str,
    kind: CrateTargetKind,
    producer: &str,
) -> Option<&'a RoleEdge> {
    edges.edges.iter().find(|edge| {
        edge.consumer.name == consumer
            && edge.consumer.target_kind == kind
            && edge.producer.name == producer
    })
}

/// Every cross-crate site is either in a row or in `excluded_by_role`.
fn site_total(edges: &RoleEdges) -> usize {
    edges
        .edges
        .iter()
        .map(|edge| edge.edge.total_refs_via_imports + edge.edge.total_refs_via_usages)
        .sum::<usize>()
        + edges.excluded_by_role.total()
}

#[test]
fn crate_edges_merge_the_test_copy_and_count_each_site_once() {
    let fixture = RoleFixture::new("roles-crate-edges");
    let snap = &fixture.snapshot;
    let context = RoleContext::new(snap).expect("role context");
    let production = context.edges(snap, PRODUCTION).expect("production edges");
    let tests = context.edges(snap, TESTS).expect("test edges");
    let all = context.edges(snap, RoleFilter::ALL).expect("all edges");

    // The graph has one compilation for `app`'s lib and one for its cfg(test) copy, so the
    // graph's own query gives `app → shared` two times.
    let raw = snap.crate_edges().expect("graph crate edges");
    let raw_usages: usize = raw
        .iter()
        .filter(|edge| edge.consumer_crate == "app" && edge.producer_crate == "shared")
        .map(|edge| edge.total_refs_via_usages)
        .sum();
    assert_eq!(raw_usages, 2, "{raw:#?}");

    // Production: one row, and the call `shared::shared_fn()` in `prod` counts one time without
    // `+1` crate-root inflation from the synthetic Cargo extern prelude.
    let app_shared =
        edge(&production, "app", CrateTargetKind::Lib, "shared").expect("app → shared");
    assert_eq!(app_shared.edge.unique_symbols, 1, "{app_shared:#?}");
    assert_eq!(app_shared.edge.total_refs_via_imports, 0, "{app_shared:#?}");
    assert_eq!(app_shared.edge.total_refs_via_usages, 1, "{app_shared:#?}");
    assert_eq!(app_shared.consumer.role, CodeRole::Production);
    for edge in &production.edges {
        assert!(
            matches!(edge.consumer.role, CodeRole::Production | CodeRole::Unknown),
            "{edge:#?}"
        );
        assert!(
            edge.refs_by_role
                .keys()
                .all(|role| matches!(role, CodeRole::Production | CodeRole::Unknown)),
            "{edge:#?}"
        );
    }
    // The test helper's call into the dev-dependency `support` is test code.
    assert!(edge(&production, "app", CrateTargetKind::Lib, "support").is_none());
    assert!(production.excluded_by_role.test > 0, "{production:#?}");
    assert!(
        production.excluded_by_role.test_support > 0,
        "{production:#?}"
    );
    // No crate pair shows two times.
    let mut pairs: Vec<_> = production
        .edges
        .iter()
        .map(|edge| (edge.consumer.id, edge.producer.id))
        .collect();
    pairs.sort();
    pairs.dedup();
    assert_eq!(pairs.len(), production.edges.len());

    // With tests: the cfg(test) copy joins the lib row, the shared call still counts one time,
    // and the integration test is its own consumer, labeled as a test.
    let app_shared = edge(&tests, "app", CrateTargetKind::Lib, "shared").expect("app → shared");
    assert_eq!(app_shared.edge.total_refs_via_usages, 1, "{app_shared:#?}");
    let app_support = edge(&tests, "app", CrateTargetKind::Lib, "support").expect("app → support");
    assert_eq!(
        app_support.edge.total_refs_via_usages, 1,
        "{app_support:#?}"
    );
    assert!(
        app_support
            .refs_by_role
            .get(&CodeRole::Test)
            .copied()
            .unwrap_or(0)
            >= 1,
        "{app_support:#?}"
    );
    let it_app = edge(&tests, "it", CrateTargetKind::Test, "app").expect("it → app");
    assert_eq!(it_app.consumer.role, CodeRole::Test);
    assert_eq!(it_app.consumer.package_dir.as_deref(), Some("app"));
    assert_eq!(it_app.edge.total_refs_via_usages, 1, "{it_app:#?}");
    // Examples stay out until include_examples.
    assert!(
        tests
            .edges
            .iter()
            .all(|edge| edge.consumer.role != CodeRole::ExampleBench)
    );
    assert!(
        all.edges
            .iter()
            .any(|edge| edge.consumer.name == "demo" && edge.producer.name == "support"),
        "{all:#?}"
    );

    // The totals plus the removed sites are the same set of sites under every filter.
    assert_eq!(site_total(&production), site_total(&all));
    assert_eq!(site_total(&tests), site_total(&all));
    assert!(all.excluded_by_role.is_empty());
}

#[test]
fn crate_metrics_give_one_row_for_each_crate_and_count_items_once() {
    let fixture = RoleFixture::new("roles-crate-metrics");
    let snap = &fixture.snapshot;
    let context = RoleContext::new(snap).expect("role context");
    assert!(context.test_copies > 0, "the fixture has cfg(test) copies");

    let metrics_for = |filter: RoleFilter| {
        let edges = context.edges(snap, filter).expect("edges");
        context.metrics(filter, &edges)
    };
    let production = metrics_for(PRODUCTION);
    let row = |metrics: &RoleMetrics, name: &str, kind: CrateTargetKind| {
        let rows: Vec<_> = metrics
            .metrics
            .iter()
            .filter(|row| row.krate.name == name && row.krate.target_kind == kind)
            .collect();
        assert!(rows.len() <= 1, "{name} has {} rows", rows.len());
        rows.first().map(|row| (*row).clone())
    };

    // `app`: prod, u, real, f, PROD_LIMIT (production) and g (unknown) — not the test-only
    // items t, tests::helper, tests::TEST_LIMIT, x::path_helper, and every item one time.
    let app = row(&production, "app", CrateTargetKind::Lib).expect("app row");
    assert_eq!(app.metric.item_count, 6, "{app:#?}");
    assert_eq!(production.unknown_role_items, 1);
    // The 4 test-only items of `app`, plus the 2 items of the removed integration test `it`;
    // the items of the removed support library, example, and bench are counted too.
    assert_eq!(production.excluded_by_role.test, 6, "{production:#?}");
    assert_eq!(
        production.excluded_by_role.test_support, 1,
        "{production:#?}"
    );
    assert_eq!(
        production.excluded_by_role.example_bench, 4,
        "{production:#?}"
    );
    // `shared` is used by `app` in production code; `support` only by test code.
    let shared = row(&production, "shared", CrateTargetKind::Lib).expect("shared row");
    assert_eq!(shared.metric.afferent, 1, "{shared:#?}");
    assert_eq!(app.metric.efferent, 1, "{app:#?}");
    assert!(row(&production, "support", CrateTargetKind::Lib).is_none());
    assert!(row(&production, "it", CrateTargetKind::Test).is_none());
    assert_eq!(
        production.excluded_crates_by_role.test, 1,
        "{production:#?}"
    );
    assert_eq!(
        production.excluded_crates_by_role.test_support, 1,
        "{production:#?}"
    );
    assert_eq!(
        production.items,
        production
            .metrics
            .iter()
            .map(|row| row.metric.item_count as usize)
            .sum::<usize>()
    );

    let tests = metrics_for(TESTS);
    let app = row(&tests, "app", CrateTargetKind::Lib).expect("app row");
    assert_eq!(app.metric.item_count, 10, "{app:#?}");
    let it = row(&tests, "it", CrateTargetKind::Test).expect("it row");
    assert_eq!(it.krate.role, CodeRole::Test);
    assert!(row(&tests, "support", CrateTargetKind::Lib).is_some());
    // The items of the removed crates and code are all counted: nothing is dropped in silence.
    let all = metrics_for(RoleFilter::ALL);
    assert_eq!(
        production.items + production.excluded_by_role.total(),
        all.items + all.excluded_by_role.total()
    );
}

#[test]
fn dead_pub_merges_the_test_copy_into_its_crate() {
    let fixture = RoleFixture::new("roles-dead-pub");
    let snap = &fixture.snapshot;
    let context = RoleContext::new(snap).expect("role context");
    let report = snap.dead_pub_report().expect("graph dead-pub report");
    // The graph reports `app` two times: its lib and its cfg(test) copy, where every pub item
    // is dead by construction (no crate links a cfg(test) copy), `prod` too.
    assert_eq!(
        report
            .iter()
            .filter(|krate| krate.crate_qualified_name == "app")
            .count(),
        2
    );

    let names = |merged: &RoleDeadPub| -> Vec<String> {
        let rows: Vec<_> = merged
            .crates
            .iter()
            .filter(|krate| {
                krate.krate.name == "app" && krate.krate.target_kind == CrateTargetKind::Lib
            })
            .collect();
        assert_eq!(rows.len(), 1, "one app row");
        let mut names: Vec<String> = rows[0]
            .findings
            .iter()
            .map(|finding| finding.finding.qualified_name.clone())
            .collect();
        names.sort();
        names
    };
    let production = context.dead_pub(PRODUCTION, &report);
    let found = names(&production);
    // `prod` is used by the integration test: its lib copy is live, so the dead test copy does
    // not count. `g` exists only in the cfg(test) copy, for an unknown reason: kept, unknown.
    assert!(!found.contains(&"app::prod".to_string()), "{found:?}");
    for name in ["app::real", "app::f", "app::g"] {
        assert!(found.contains(&name.to_string()), "{name} in {found:?}");
    }
    assert!(
        !found.iter().any(|name| name.starts_with("app::tests::")),
        "{found:?}"
    );
    assert!(production.unknown_role_items >= 1, "{production:#?}");
    assert!(production.excluded_by_role.test > 0, "{production:#?}");

    let tests = context.dead_pub(TESTS, &report);
    let found = names(&tests);
    assert!(
        found.contains(&"app::tests::helper".to_string()),
        "{found:?}"
    );
    assert!(!found.contains(&"app::prod".to_string()), "{found:?}");
    assert!(tests.crates.iter().any(|krate| krate.krate.name == "it"));
}

const COLLISION_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = ['alpha', 'beta']\nresolver = '2'\n",
    ),
    (
        "alpha/Cargo.toml",
        "[package]\nname = 'alpha'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    (
        "alpha/src/lib.rs",
        "pub struct Widget;\npub struct Shared;\n#[cfg(test)]\nmod tests {\n    pub struct Fixture;\n}\n",
    ),
    (
        "alpha/tests/it.rs",
        "pub struct Widget;\n#[test]\nfn it() {}\n",
    ),
    (
        "beta/Cargo.toml",
        "[package]\nname = 'beta'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    (
        "beta/src/lib.rs",
        "pub struct Shared;\n#[cfg(test)]\nmod tests {\n    pub struct Fixture;\n}\n",
    ),
];

#[test]
fn name_collisions_never_pair_an_item_with_its_test_copy() {
    let fixture =
        WorkspaceFixture::new("roles-collisions", COLLISION_FILES).expect("write fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declarations");
    let snap = fixture.publish(&graph).expect("publish declaration graph");
    let context = RoleContext::new(&snap).expect("role context");

    // The graph's own query sees `alpha::Widget` and its cfg(test) copy as a collision.
    let raw = snap.overlaps().expect("graph overlaps");
    let raw_widget = raw
        .cross_crate_type_collisions
        .iter()
        .find(|collision| collision.name == "Widget")
        .expect("raw Widget collision");
    assert!(
        raw_widget
            .locations
            .iter()
            .filter(|location| location.qualified_name == "alpha::Widget")
            .count()
            >= 2,
        "{raw_widget:#?}"
    );

    let collision_names = |overlaps: &RoleOverlaps| -> Vec<String> {
        overlaps
            .cross_crate_type_collisions
            .iter()
            .map(|collision| collision.name.clone())
            .collect()
    };
    let production = context.overlaps(PRODUCTION);
    // Only the real collision of two production types stays.
    assert_eq!(collision_names(&production), vec!["Shared".to_string()]);
    let shared = &production.cross_crate_type_collisions[0];
    let crates: Vec<&str> = shared
        .locations
        .iter()
        .map(|l| l.crate_name.as_str())
        .collect();
    assert_eq!(crates, vec!["alpha", "beta"]);
    assert!(production.excluded_by_role.test > 0, "{production:#?}");

    let tests = context.overlaps(TESTS);
    let mut names = collision_names(&tests);
    names.sort();
    assert_eq!(names, vec!["Fixture", "Shared", "Widget"]);
    let widget = tests
        .cross_crate_type_collisions
        .iter()
        .find(|collision| collision.name == "Widget")
        .expect("Widget with tests");
    assert_eq!(widget.locations.len(), 2, "{widget:#?}");
    let it = widget
        .locations
        .iter()
        .find(|location| location.crate_name == "it")
        .expect("the integration test location");
    assert_eq!(it.target_kind, CrateTargetKind::Test);
    assert_eq!(it.role, CodeRole::Test);
}

/// Step 4a (output-7, defect A8): a `structural_summary` scope keeps the edges, the rows, the
/// collisions, and the findings of its crate or module, and the counts are the ones of the scope.
#[test]
fn an_aggregate_scope_keeps_the_rows_of_its_crate_or_module() {
    let fixture = RoleFixture::new("roles-scope");
    let snap = &fixture.snapshot;
    let context = RoleContext::new(snap).expect("role context");
    let crate_scope = |name: &str| AggregateScope::new(Some(name), None);

    // Crate edges: only the edges that `app` takes part in, from either side.
    let all = context.edges(snap, TESTS).expect("all edges");
    assert!(
        edge(&all, "support", CrateTargetKind::Lib, "shared").is_some(),
        "{all:#?}"
    );
    let app = context
        .edges_in(snap, TESTS, &crate_scope("app"))
        .expect("app edges");
    assert!(!app.edges.is_empty());
    for edge in &app.edges {
        assert!(
            edge.consumer.name == "app" || edge.producer.name == "app",
            "{edge:#?}"
        );
    }
    assert!(
        edge(&app, "app", CrateTargetKind::Lib, "shared").is_some(),
        "{app:#?}"
    );
    assert!(
        edge(&app, "it", CrateTargetKind::Test, "app").is_some(),
        "{app:#?}"
    );
    assert!(
        edge(&app, "support", CrateTargetKind::Lib, "shared").is_none(),
        "{app:#?}"
    );
    // A module scope keeps the sites of the module: `app::tests::helper` calls `support`, and
    // the call in `app::prod` (in the root module) is not in `app::tests`.
    let module = AggregateScope::new(None, Some("app::tests"));
    let tests_module = context
        .edges_in(snap, TESTS, &module)
        .expect("module edges");
    let app_support =
        edge(&tests_module, "app", CrateTargetKind::Lib, "support").expect("app → support");
    assert_eq!(
        app_support.edge.total_refs_via_usages, 1,
        "{app_support:#?}"
    );
    assert!(edge(&tests_module, "app", CrateTargetKind::Lib, "shared").is_none());
    assert!(edge(&tests_module, "it", CrateTargetKind::Test, "app").is_none());
    // The production edges of the scope remove the test sites of the scope only.
    let production = context
        .edges_in(snap, PRODUCTION, &module)
        .expect("module edges");
    assert!(production.edges.is_empty(), "{production:#?}");
    assert_eq!(production.excluded_by_role.total(), 1, "{production:#?}");

    // Crate metrics: the rows of the scope crate, with the coupling of the whole workspace.
    let edges = context.edges(snap, PRODUCTION).expect("edges");
    let shared = context.metrics_in(PRODUCTION, &edges, &crate_scope("shared"));
    assert_eq!(shared.metrics.len(), 1, "{shared:#?}");
    assert_eq!(shared.metrics[0].krate.name, "shared");
    let unscoped = context.metrics(PRODUCTION, &edges);
    let unscoped_shared = unscoped
        .metrics
        .iter()
        .find(|row| row.krate.name == "shared")
        .expect("shared row");
    assert_eq!(
        shared.metrics[0].metric.afferent,
        unscoped_shared.metric.afferent
    );
    assert_eq!(shared.items, unscoped_shared.metric.item_count as usize);
    assert!(shared.excluded_by_role.is_empty(), "{shared:#?}");

    // Dead pub: the rows of the scope crate, and with a module only its findings.
    let report = snap.dead_pub_report().expect("graph dead-pub report");
    let dead = context.dead_pub_in(TESTS, &report, &crate_scope("app"));
    assert!(
        dead.crates.iter().all(|krate| krate.krate.name == "app"),
        "{dead:#?}"
    );
    let module_dead = context.dead_pub_in(TESTS, &report, &module);
    let found: Vec<&str> = module_dead
        .crates
        .iter()
        .flat_map(|krate| krate.findings.iter())
        .map(|finding| finding.finding.qualified_name.as_str())
        .collect();
    assert!(found.contains(&"app::tests::helper"), "{found:?}");
    assert!(
        found.iter().all(|name| name.starts_with("app::tests")),
        "{found:?}"
    );
}

#[test]
fn a_collision_scope_keeps_the_collisions_of_its_crate() {
    let fixture = WorkspaceFixture::new("roles-collision-scope", COLLISION_FILES).expect("fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declarations");
    let snap = fixture.publish(&graph).expect("publish declaration graph");
    let context = RoleContext::new(&snap).expect("role context");
    // `Shared` collides between `alpha` and `beta`: a scope on either crate keeps it, with the
    // location in the other crate.
    let beta = context.overlaps_in(PRODUCTION, &AggregateScope::new(Some("beta"), None));
    assert_eq!(beta.cross_crate_type_collisions.len(), 1, "{beta:#?}");
    assert_eq!(beta.cross_crate_type_collisions[0].locations.len(), 2);
    // With test code, `Widget` (alpha and its integration test) has no location in `beta`.
    let beta_tests = context.overlaps_in(TESTS, &AggregateScope::new(Some("beta"), None));
    assert!(
        beta_tests
            .cross_crate_type_collisions
            .iter()
            .all(|collision| collision.name != "Widget"),
        "{beta_tests:#?}"
    );
    let all_tests = context.overlaps(TESTS);
    assert!(
        all_tests
            .cross_crate_type_collisions
            .iter()
            .any(|collision| collision.name == "Widget"),
        "{all_tests:#?}"
    );
}

#[test]
fn overlaps_in_scope_local_no_vendor_excludes_vendor_crates() {
    use rmc_graph_query::model::OverlapScope;
    const VENDOR_COLLISION_FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['crates/alpha', 'crates/vendor/vendored']\nresolver = '2'\n",
        ),
        (
            "crates/alpha/Cargo.toml",
            "[package]\nname = 'alpha'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("crates/alpha/src/lib.rs", "pub struct Shared;\n"),
        (
            "crates/vendor/vendored/Cargo.toml",
            "[package]\nname = 'vendored'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("crates/vendor/vendored/src/lib.rs", "pub struct Shared;\n"),
    ];
    let fixture =
        WorkspaceFixture::new("roles-vendor-collisions", VENDOR_COLLISION_FILES).expect("fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declarations");
    let snap = fixture.publish(&graph).expect("publish declaration graph");
    let context = RoleContext::new(&snap).expect("role context");

    let all = context.overlaps_in_scope(PRODUCTION, &AggregateScope::default(), OverlapScope::All);
    assert!(
        all.cross_crate_type_collisions
            .iter()
            .any(|collision| collision.name == "Shared"),
        "source_scope=all must retain vendored collision: {all:#?}"
    );
    let local =
        context.overlaps_in_scope(PRODUCTION, &AggregateScope::default(), OverlapScope::Local);
    assert!(
        local
            .cross_crate_type_collisions
            .iter()
            .any(|collision| collision.name == "Shared"),
        "source_scope=local must retain workspace vendored lib collision: {local:#?}"
    );
    let no_vendor = context.overlaps_in_scope(
        PRODUCTION,
        &AggregateScope::default(),
        OverlapScope::LocalNoVendor,
    );
    assert!(
        no_vendor.cross_crate_type_collisions.is_empty(),
        "source_scope=local_no_vendor must exclude crates rooted under vendor/: {no_vendor:#?}"
    );
}

#[test]
fn within_crate_duplicate_carries_file_and_span_locations() {
    const DUP_FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['dup']\nresolver = '2'\n",
        ),
        (
            "dup/Cargo.toml",
            "[package]\nname = 'dup'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("dup/src/lib.rs", "pub mod a;\npub mod b;\n"),
        ("dup/src/a.rs", "pub struct Config { pub x: u8 }\n"),
        ("dup/src/b.rs", "pub enum Config { One, Two }\n"),
    ];
    let fixture = WorkspaceFixture::new("roles-within-crate-dup", DUP_FILES).expect("fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declarations");
    let snap = fixture.publish(&graph).expect("publish declaration graph");
    let context = RoleContext::new(&snap).expect("role context");

    let overlaps = context.overlaps(PRODUCTION);
    let dup = overlaps
        .within_crate_type_duplicates
        .iter()
        .find(|d| d.name == "Config")
        .expect("within-crate Config duplicate");
    assert_eq!(dup.crate_name, "dup");
    assert_eq!(
        dup.qualified_names,
        vec!["dup::a::Config", "dup::b::Config"]
    );
    assert_eq!(dup.locations.len(), 2, "{dup:#?}");
    assert_eq!(dup.locations[0].qualified_name, "dup::a::Config");
    assert_eq!(dup.locations[0].item_kind, "Struct");
    assert_eq!(dup.locations[0].file.as_deref(), Some("dup/src/a.rs"));
    assert!(dup.locations[0].span.is_some());
    assert_eq!(dup.locations[1].qualified_name, "dup::b::Config");
    assert_eq!(dup.locations[1].item_kind, "Enum");
    assert_eq!(dup.locations[1].file.as_deref(), Some("dup/src/b.rs"));
    assert!(dup.locations[1].span.is_some());

    let serialized = serde_json::to_value(&dup.locations).expect("serialize duplicate locations");
    assert_eq!(serialized[0]["item_kind"], "struct");
    assert_eq!(serialized[0]["file"], "dup/src/a.rs");
    assert!(serialized[0]["byte_start"].is_u64());
    assert!(serialized[0]["byte_end"].is_u64());
    assert_eq!(serialized[1]["item_kind"], "enum");
    assert_eq!(serialized[1]["file"], "dup/src/b.rs");
}

#[test]
fn manifest_prelude_edges_keep_zero_counts_without_root_inflation() {
    const PKG: &str = "version = '0.1.0'\nedition = '2021'\n";
    let pkg = |name: &str| format!("[package]\nname = '{name}'\n{PKG}");
    let app_toml = format!(
        "[package]\nname = 'app'\n{PKG}[dependencies]\n\
         unused = {{ path = '../unused' }}\nused = {{ path = '../used' }}\n\
         explicit = {{ path = '../explicit' }}\nmixed = {{ path = '../mixed' }}\n\
         [dev-dependencies]\ndev_dep = {{ path = '../dev_dep' }}\n"
    );
    let unused_toml = pkg("unused");
    let used_toml = pkg("used");
    let explicit_toml = pkg("explicit");
    let mixed_toml = pkg("mixed");
    let dev_toml = pkg("dev_dep");
    let files: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['app', 'unused', 'used', 'explicit', 'mixed', 'dev_dep']\n\
             resolver = '2'\n",
        ),
        ("app/Cargo.toml", &app_toml),
        (
            "app/src/lib.rs",
            "extern crate explicit;\npub mod sub {}\n\
             pub fn run() { used::one(); used::two(); }\n\
             #[cfg(test)]\nmod t { pub fn check() { mixed::ping(); } }\n",
        ),
        ("app/tests/it.rs", "#[test]\nfn it() {}\n"),
        ("unused/Cargo.toml", &unused_toml),
        ("unused/src/lib.rs", "pub fn idle() {}\n"),
        ("used/Cargo.toml", &used_toml),
        ("used/src/lib.rs", "pub fn one() {}\npub fn two() {}\n"),
        ("explicit/Cargo.toml", &explicit_toml),
        ("explicit/src/lib.rs", "pub fn keep() {}\n"),
        ("mixed/Cargo.toml", &mixed_toml),
        ("mixed/src/lib.rs", "pub fn ping() {}\n"),
        ("dev_dep/Cargo.toml", &dev_toml),
        ("dev_dep/src/lib.rs", "pub fn helper() {}\n"),
    ];
    let fixture = WorkspaceFixture::new("roles-manifest-prelude", files).expect("fixture");
    let graph = fixture.declaration_graph().expect("declarations");
    let snap = fixture.publish(&graph).expect("publish");
    let context = RoleContext::new(&snap).expect("role context");
    let counts = |e: &RoleEdge| {
        (
            e.edge.unique_symbols,
            e.edge.total_refs_via_imports,
            e.edge.total_refs_via_usages,
        )
    };

    let prod = context.edges(&snap, PRODUCTION).expect("prod edges");
    let unused = edge(&prod, "app", CrateTargetKind::Lib, "unused").expect("app -> unused");
    assert_eq!(counts(unused), (0, 0, 0), "{unused:#?}");
    assert!(unused.edge.symbols.is_empty() && unused.refs_by_role.is_empty());
    let used = edge(&prod, "app", CrateTargetKind::Lib, "used").expect("app -> used");
    assert_eq!(counts(used), (2, 0, 2), "{used:#?}");
    let explicit = edge(&prod, "app", CrateTargetKind::Lib, "explicit").expect("app -> explicit");
    assert_eq!(counts(explicit), (1, 1, 0), "{explicit:#?}");
    // Mixed-role edge (Production prelude + Test-only usage): 0/0/0 under PRODUCTION + excluded.
    let mixed_prod = edge(&prod, "app", CrateTargetKind::Lib, "mixed").expect("app -> mixed");
    assert_eq!(counts(mixed_prod), (0, 0, 0), "{mixed_prod:#?}");
    assert!(mixed_prod.refs_by_role.is_empty());
    assert_eq!(prod.excluded_by_role.test, 1, "{prod:#?}");
    assert!(edge(&prod, "app", CrateTargetKind::Lib, "dev_dep").is_none());
    assert!(edge(&prod, "it", CrateTargetKind::Test, "unused").is_none());

    // Scope checks: module scope excludes crate-root prelude; crate_name scope includes it.
    let sub_scope = context
        .edges_in(
            &snap,
            PRODUCTION,
            &AggregateScope::new(None, Some("app::sub")),
        )
        .expect("sub module scope");
    assert!(sub_scope.edges.is_empty(), "{sub_scope:#?}");
    let app_scope = context
        .edges_in(&snap, PRODUCTION, &AggregateScope::new(Some("app"), None))
        .expect("app crate scope");
    let scoped_unused = edge(&app_scope, "app", CrateTargetKind::Lib, "unused").expect("scoped");
    assert_eq!(counts(scoped_unused), (0, 0, 0));

    let tests = context.edges(&snap, TESTS).expect("test edges");
    assert_eq!(site_total(&prod), site_total(&tests));
    let mixed_test = edge(&tests, "app", CrateTargetKind::Lib, "mixed").expect("mixed tests");
    assert_eq!(counts(mixed_test), (1, 0, 1), "{mixed_test:#?}");
    assert_eq!(mixed_test.refs_by_role.get(&CodeRole::Test), Some(&1));
    assert_eq!(mixed_test.refs_by_role.len(), 1);
    let dev = edge(&tests, "app", CrateTargetKind::Lib, "dev_dep").expect("app -> dev_dep");
    assert_eq!(counts(dev), (0, 0, 0));
    let it_unused = edge(&tests, "it", CrateTargetKind::Test, "unused").expect("it -> unused");
    assert_eq!(counts(it_unused), (0, 0, 0));
}

fn cache_test_tempdir(prefix: &str) -> tempfile::TempDir {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|dir| dir.join("Cargo.lock").is_file())
        .expect("workspace root")
        .join("target/test-data");
    std::fs::create_dir_all(&base).expect("create target/test-data");
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&base)
        .expect("tempdir in target/test-data")
}

#[test]
fn cached_workspace_summary_hits_arc_matches_uncached_and_isolates_filters() {
    let fixture = RoleFixture::new("roles-summary-cache-parity");
    let snap = &fixture.snapshot;
    let uncached = RoleContext::new(snap).expect("uncached role context");

    let examples_only = RoleFilter {
        include_tests: false,
        include_examples: true,
    };
    let app_scope = AggregateScope::new(Some("app"), None);
    let multi_scope = AggregateScope::with_crates(["app".to_owned(), "shared".to_owned()]);

    let mut prod_arc: Option<Arc<CachedWorkspaceSummary>> = None;
    for filter in [PRODUCTION, TESTS, examples_only, RoleFilter::ALL] {
        let first = CachedWorkspaceSummary::for_snapshot(snap, filter).expect("summary miss");
        let second = CachedWorkspaceSummary::for_snapshot(snap, filter).expect("summary hit");
        assert!(Arc::ptr_eq(&first, &second), "same key must hit cache");

        // Compact RAM guard: cache stores only base crate nodes, never the full node table.
        assert_eq!(first.crates, uncached.crates);
        assert_eq!(first.crate_nodes.len(), first.crates.len());
        assert!(
            first
                .crate_nodes
                .values()
                .all(|node| node.kind == NodeKind::Crate),
            "crate_nodes must never pin non-crate nodes"
        );
        assert!(
            first.crate_nodes.len() < uncached.nodes.len(),
            "cached summary must not retain full workspace node table"
        );

        let uncached_edges = uncached.edges(snap, filter).expect("uncached edges");
        let uncached_metrics = uncached.metrics(filter, &uncached_edges);
        assert_eq!(first.edges, uncached_edges);
        assert_eq!(first.metrics, uncached_metrics);
        assert_eq!(
            first.metrics_in_crate_scope(&app_scope),
            uncached.metrics_in(filter, &uncached_edges, &app_scope)
        );
        assert_eq!(
            first.edges_in_crate_scope(&app_scope),
            uncached
                .edges_in(snap, filter, &app_scope)
                .expect("uncached app edges")
        );
        assert_eq!(
            first.edges_in_crate_scope(&multi_scope),
            uncached
                .edges_in(snap, filter, &multi_scope)
                .expect("uncached multi edges")
        );
        assert_eq!(
            first.excluded_crate_labels(&app_scope),
            uncached.excluded_crate_labels(filter, &app_scope)
        );

        let stats_first = first.workspace_stats(snap).expect("stats miss");
        let stats_second = first.workspace_stats(snap).expect("stats hit");
        assert!(Arc::ptr_eq(&stats_first, &stats_second));

        if filter == PRODUCTION {
            prod_arc = Some(first);
        } else if filter == TESTS {
            let prod = prod_arc.as_ref().expect("prod summary");
            assert!(
                !Arc::ptr_eq(prod, &first),
                "distinct RoleFilter must never collide"
            );
            assert_ne!(prod.edges, first.edges);
            assert_ne!(prod.metrics, first.metrics);
        }
    }
}

#[test]
fn cached_workspace_summary_invalidates_immediately_on_new_graph_id() {
    let files: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['a', 'b']\nresolver = '2'\n",
        ),
        (
            "a/Cargo.toml",
            "[package]\nname = 'a'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nb = { path = '../b' }\n",
        ),
        ("a/src/lib.rs", "pub fn a1() { b::b1(); }\n"),
        (
            "b/Cargo.toml",
            "[package]\nname = 'b'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("b/src/lib.rs", "pub fn b1() {}\n"),
    ];
    let fixture = WorkspaceFixture::new("roles-summary-rebuild", files).expect("fixture");
    let snap1 = fixture
        .publish(&fixture.declaration_graph().expect("graph 1"))
        .expect("publish 1");
    let first = CachedWorkspaceSummary::for_snapshot(&snap1, PRODUCTION).expect("summary 1");
    let items_before = first.metrics.items;

    std::fs::write(
        fixture.root().join("b/src/lib.rs"),
        "pub fn b1() {}\npub fn b2() {}\n",
    )
    .expect("edit b/src/lib.rs");
    let snap2 = fixture
        .publish(&fixture.declaration_graph().expect("graph 2"))
        .expect("publish 2");
    assert_ne!(snap1.graph_id(), snap2.graph_id());

    let second = CachedWorkspaceSummary::for_snapshot(&snap2, PRODUCTION).expect("summary 2");
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(second.metrics.items, items_before + 1);
}

#[test]
fn workspace_summary_cache_evicts_lru_at_cap_8_and_distinguishes_keys() {
    let dir_a = cache_test_tempdir("ws-summary-lru-a-");
    let dir_b = cache_test_tempdir("ws-summary-lru-b-");
    let id_a = rmc_workspace_fs::WorkspaceRoot::open(dir_a.path())
        .expect("root a")
        .handle()
        .identity();
    let id_b = rmc_workspace_fs::WorkspaceRoot::open(dir_b.path())
        .expect("root b")
        .handle()
        .identity();

    let key =
        |ws_id, root: &std::path::Path, graph_id: &str, filter: RoleFilter| WorkspaceSummaryKey {
            workspace_identity: ws_id,
            workspace_root: root.to_path_buf(),
            graph_id: graph_id.to_owned(),
            semantic_model_digest: format!("digest-{graph_id}"),
            fingerprint: format!("fp-{graph_id}"),
            filter,
        };
    let dummy_summary = |k: WorkspaceSummaryKey| {
        Arc::new(CachedWorkspaceSummary {
            filter: k.filter,
            key: k,
            crates: BTreeMap::new(),
            crate_nodes: BTreeMap::new(),
            edges: RoleEdges::default(),
            per_pair_excluded: BTreeMap::new(),
            per_pair_unknown: BTreeMap::new(),
            metrics: RoleMetrics::default(),
            per_crate_excluded: BTreeMap::new(),
            per_crate_unknown: BTreeMap::new(),
            declarations: None,
            stats: Mutex::new(None),
        })
    };

    let cache = WorkspaceSummaryCache::new(WORKSPACE_SUMMARY_CACHE_CAPACITY);
    assert_eq!(WORKSPACE_SUMMARY_CACHE_CAPACITY, 8);
    let keys: Vec<WorkspaceSummaryKey> = (0..9)
        .map(|i| key(id_a, dir_a.path(), &format!("graph-{i}"), PRODUCTION))
        .collect();
    let vals: Vec<Arc<CachedWorkspaceSummary>> = keys.iter().cloned().map(dummy_summary).collect();

    for i in 0..8 {
        let inserted = cache.insert(keys[i].clone(), Arc::clone(&vals[i]));
        assert!(Arc::ptr_eq(&inserted, &vals[i]));
    }
    assert_eq!(cache.len(), 8);
    // Touch key[0] so key[1] becomes the exact LRU victim.
    let touched = cache.get(&keys[0]).expect("hit key 0");
    assert!(Arc::ptr_eq(&touched, &vals[0]));

    cache.insert(keys[8].clone(), Arc::clone(&vals[8]));
    assert_eq!(cache.len(), 8);
    assert!(cache.get(&keys[1]).is_none(), "LRU victim must be evicted");
    assert!(cache.get(&keys[0]).is_some(), "MRU entry must stay");
    assert!(
        cache.get(&keys[8]).is_some(),
        "newly inserted entry must stay"
    );

    // Distinct filter and distinct workspace_root must never collide with keys[8].
    let k_tests = key(id_a, dir_a.path(), "graph-8", TESTS);
    let k_other_ws = key(id_b, dir_b.path(), "graph-8", PRODUCTION);
    assert!(cache.get(&k_tests).is_none());
    assert!(cache.get(&k_other_ws).is_none());
}
