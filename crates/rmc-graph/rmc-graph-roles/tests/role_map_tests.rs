//! The role map on a real Cargo workspace (`.plans/test-role-filter.md`, section 6).

use rmc_graph_build::WorkspaceFixture;
use rmc_graph_model::{BindingKind, NodeId, NodeKind};
use rmc_graph_roles::{CodeRole, CompilationKind, CrossCrateSiteKind, RoleFilter, RoleMap};
use rmc_graph_store::OpenedSnapshot;

const WORKSPACE: &str = "[workspace]\nmembers = ['app', 'shared', 'support']\nresolver = '2'\n";

const APP_MANIFEST: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
     [features]\ntesting = []\n\
     [dependencies]\nshared = { path = '../shared' }\n\
     [dev-dependencies]\nsupport = { path = '../support' }\n";

/// The library of `app`. The build script keeps `custom_flag` unknown, so `g` is missing from the
/// base compilation for an unknown reason.
const APP_LIB: &str = r#"pub fn prod() { shared::shared_fn(); }

#[test]
fn t() { prod(); }

#[cfg_attr(test, test)]
fn u() {}

#[cfg(not(test))]
pub fn real() {}

#[cfg(feature = "testing")]
pub fn f() {}

#[cfg(any(test, custom_flag))]
pub fn g() {}

#[cfg(test)]
mod tests {
    pub fn helper() { support::fixture_data(); }
}

#[cfg(test)]
#[path = "../tests/unit/x.rs"]
mod x;
"#;

const FILES: &[(&str, &str)] = &[
    ("Cargo.toml", WORKSPACE),
    ("app/Cargo.toml", APP_MANIFEST),
    ("app/build.rs", "fn main() {}\n"),
    ("app/src/lib.rs", APP_LIB),
    ("app/tests/unit/x.rs", "pub fn path_helper() {}\n"),
    (
        "app/tests/it.rs",
        "fn integration_helper() {}\n#[test]\nfn it() { app::prod(); integration_helper(); support::fixture_data(); }\n",
    ),
    (
        "app/examples/demo.rs",
        "fn demo_main() { support::fixture_data(); }\nfn main() { demo_main(); }\n",
    ),
    (
        "app/benches/b.rs",
        "fn bench_helper() {}\nfn main() { bench_helper(); }\n",
    ),
    (
        "shared/Cargo.toml",
        "[package]\nname = 'shared'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("shared/src/lib.rs", "pub fn shared_fn() {}\n"),
    (
        "support/Cargo.toml",
        "[package]\nname = 'support'\nversion = '0.1.0'\nedition = '2021'\n\
         [dependencies]\nshared = { path = '../shared' }\n",
    ),
    (
        "support/src/lib.rs",
        "pub fn fixture_data() -> u32 { shared::shared_fn(); 1 }\n",
    ),
];

struct Fixture {
    _fixture: WorkspaceFixture,
    snapshot: OpenedSnapshot,
}

fn fixture() -> Fixture {
    let fixture = WorkspaceFixture::new("role-map", FILES).expect("write fixture workspace");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declarations");
    let snapshot = fixture.publish(&graph).expect("publish declaration graph");
    Fixture {
        _fixture: fixture,
        snapshot,
    }
}

fn instances(snapshot: &OpenedSnapshot, name: &str) -> Vec<NodeId> {
    let instances: Vec<NodeId> = snapshot
        .lookup_all_by_qualified_name(name)
        .expect("read qualified name")
        .into_iter()
        .filter(|(_, node)| node.kind == NodeKind::Item)
        .map(|(id, _)| id)
        .collect();
    assert!(!instances.is_empty(), "no item named {name}");
    instances
}

fn role(map: &RoleMap, snapshot: &OpenedSnapshot, name: &str) -> CodeRole {
    let ids = instances(snapshot, name);
    let roles: Vec<CodeRole> = ids.iter().map(|id| map.role_of_node(*id)).collect();
    assert!(
        roles.windows(2).all(|pair| pair[0] == pair[1]),
        "copies of {name} have different roles: {roles:?}"
    );
    roles[0]
}

#[test]
fn each_case_of_the_plan_gets_its_role() {
    let fixture = fixture();
    let snapshot = &fixture.snapshot;
    let map = RoleMap::build(snapshot).expect("build role map");

    // Production: a lib item, also when its lib-test copy exists; and the cfg-gated variants
    // that the base compilation keeps.
    assert_eq!(role(&map, snapshot, "app::prod"), CodeRole::Production);
    assert_eq!(role(&map, snapshot, "app::real"), CodeRole::Production);
    assert_eq!(role(&map, snapshot, "app::f"), CodeRole::Production);
    // `cfg_attr(test, test)` gives no attribute where `test` is false, so rustc compiles `u` as a
    // normal function in the base compilation: it is production code.
    assert_eq!(role(&map, snapshot, "app::u"), CodeRole::Production);
    // Test: `#[test]`, `#[cfg(test)]` modules, `#[path]` test files, and integration targets.
    assert_eq!(role(&map, snapshot, "app::t"), CodeRole::Test);
    assert_eq!(role(&map, snapshot, "app::tests::helper"), CodeRole::Test);
    assert_eq!(role(&map, snapshot, "app::x::path_helper"), CodeRole::Test);
    assert_eq!(
        role(&map, snapshot, "it::integration_helper"),
        CodeRole::Test
    );
    // ExampleBench: examples and benches.
    assert_eq!(
        role(&map, snapshot, "demo::demo_main"),
        CodeRole::ExampleBench
    );
    assert_eq!(
        role(&map, snapshot, "b::bench_helper"),
        CodeRole::ExampleBench
    );
    // TestSupport wins over the support crate's own lib compilation.
    assert_eq!(
        role(&map, snapshot, "support::fixture_data"),
        CodeRole::TestSupport
    );
    // A lib that a production compilation also reaches stays Production.
    assert_eq!(
        role(&map, snapshot, "shared::shared_fn"),
        CodeRole::Production
    );
    // Unknown: the base copy is missing because `custom_flag` is unknown there.
    assert_eq!(role(&map, snapshot, "app::g"), CodeRole::Unknown);
}

#[test]
fn copies_of_one_item_share_one_production_representative() {
    let fixture = fixture();
    let snapshot = &fixture.snapshot;
    let map = RoleMap::build(snapshot).expect("build role map");
    let copies = instances(snapshot, "app::prod");
    assert!(
        copies.len() >= 2,
        "app::prod needs a lib and a lib-test copy"
    );
    let representative = map.representative(copies[0]);
    assert!(
        copies
            .iter()
            .all(|copy| map.representative(*copy) == representative)
    );
    let rtxn = snapshot.read_txn().expect("read");
    let owner = snapshot
        .node_by_id(&rtxn, representative)
        .expect("read representative")
        .and_then(|node| node.crate_id)
        .and_then(|krate| snapshot.node_by_id(&rtxn, krate).ok().flatten())
        .and_then(|krate| krate.crate_target_kind);
    assert_eq!(owner.as_deref(), Some("lib"));
    // Distinct items stay distinct.
    let real = instances(snapshot, "app::real");
    assert_ne!(map.representative(real[0]), representative);
}

#[test]
fn spans_get_the_role_of_their_innermost_item_or_file_module() {
    let fixture = fixture();
    let snapshot = &fixture.snapshot;
    let map = RoleMap::build(snapshot).expect("build role map");
    let offset = |needle: &str| {
        let start = APP_LIB.find(needle).expect("needle in lib") as u32;
        (start, start + needle.len() as u32)
    };
    assert_eq!(
        map.role_of_span("app/src/lib.rs", offset("shared::shared_fn();")),
        CodeRole::Production
    );
    assert_eq!(
        map.role_of_span("app/src/lib.rs", offset("support::fixture_data();")),
        CodeRole::Test
    );
    assert_eq!(
        map.role_of_span("app/tests/unit/x.rs", (0, 3)),
        CodeRole::Test
    );
    assert_eq!(
        map.role_of_span("not/compiled.rs", (0, 1)),
        CodeRole::Unknown
    );
}

/// The crate node of `name` with the target kind `kind`.
fn compilation(snapshot: &OpenedSnapshot, name: &str, kind: &str) -> NodeId {
    let rtxn = snapshot.read_txn().expect("read");
    let ids: Vec<NodeId> = rtxn
        .nodes()
        .expect("nodes")
        .map(|row| row.expect("node"))
        .filter(|(_, node)| {
            node.kind == NodeKind::Crate
                && node.qualified_name == name
                && node.crate_target_kind.as_deref() == Some(kind)
        })
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids.len(), 1, "one {kind} compilation of {name}");
    ids[0]
}

#[test]
fn compilations_know_their_base_crate_and_role() {
    let fixture = fixture();
    let snapshot = &fixture.snapshot;
    let map = RoleMap::build(snapshot).expect("build role map");
    let lib = compilation(snapshot, "app", "lib");
    let lib_facts = map.compilation(lib).expect("app lib");
    assert_eq!(lib_facts.kind, CompilationKind::Library);
    assert_eq!(lib_facts.base, lib);
    assert_eq!(lib_facts.role, CodeRole::Production);
    assert_eq!(lib_facts.package_dir.as_deref(), Some("app"));

    // The cfg(test) copy of the lib has the kind `test` and the lib's name: its rows join the lib.
    let rtxn = snapshot.read_txn().expect("read");
    let copies: Vec<NodeId> = rtxn
        .nodes()
        .expect("nodes")
        .map(|row| row.expect("node"))
        .filter(|(id, node)| {
            node.kind == NodeKind::Crate
                && map.compilation(*id).is_some_and(|facts| {
                    facts.kind == CompilationKind::TestCopy && facts.base == lib
                })
        })
        .map(|(id, _)| id)
        .collect();
    assert_eq!(copies.len(), 1, "one cfg(test) copy of the app lib");
    assert_eq!(map.base_compilation(copies[0]), lib);
    assert_eq!(
        map.compilation(copies[0]).expect("copy").role,
        CodeRole::Test
    );

    let it = compilation(snapshot, "it", "test");
    let it_facts = map.compilation(it).expect("integration test");
    assert_eq!(it_facts.kind, CompilationKind::TestTarget);
    assert_eq!(it_facts.base, it);
    assert_eq!(it_facts.role, CodeRole::Test);
    assert_eq!(it_facts.package_dir.as_deref(), Some("app"));
    let support = compilation(snapshot, "support", "lib");
    assert_eq!(
        map.compilation(support).expect("support").role,
        CodeRole::TestSupport
    );

    // A site that the lib holds is production code, also with no known container (a macro
    // expansion); a site of an integration test is test code. A site that only the cfg(test)
    // copy holds is test code, unless its container is unknown or an unknown cfg outside test
    // mode may hide it in the lib.
    let copy = copies[0];
    assert_eq!(
        map.site_role(CodeRole::Production, [lib, copy], || true),
        CodeRole::Production
    );
    assert_eq!(
        map.site_role(CodeRole::Unknown, [lib], || true),
        CodeRole::Production
    );
    assert_eq!(
        map.site_role(CodeRole::Unknown, [it], || true),
        CodeRole::Test
    );
    assert_eq!(
        map.site_role(CodeRole::Production, [copy], || false),
        CodeRole::Test
    );
    assert_eq!(
        map.site_role(CodeRole::Production, [copy], || true),
        CodeRole::Unknown
    );
    assert_eq!(
        map.site_role(CodeRole::Test, [copy], || true),
        CodeRole::Test
    );
    assert_eq!(
        map.site_role(CodeRole::Unknown, [copy], || false),
        CodeRole::Unknown
    );
    assert_eq!(
        map.site_role(CodeRole::Production, [support], || false),
        CodeRole::TestSupport
    );
    assert_eq!(
        map.site_role(CodeRole::Production, [], || false),
        CodeRole::Unknown
    );
}

#[test]
fn the_map_is_memoized_by_graph_id() {
    let fixture = fixture();
    let first = RoleMap::for_snapshot(&fixture.snapshot).expect("first map");
    let second = RoleMap::for_snapshot(&fixture.snapshot).expect("second map");
    assert!(std::sync::Arc::ptr_eq(&first, &second));
}

// Output-7 step 5: code that only a dev-dependency feature keeps.

const GATED_SUPPORT_LIB: &str = r#"pub fn always() {}

#[cfg(any(test, feature = "test-support"))]
pub mod helpers {
    pub fn mock() {}
    pub struct Fake;
    impl Fake {
        pub fn new() -> Self { Fake }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/fixtures.rs"]
pub mod fixtures;

#[cfg(feature = "test-support")]
pub fn gated_fn() { helpers::mock(); }

#[cfg(feature = "prod")]
pub fn prod_fn() { always(); }

#[cfg(any(unix, feature = "test-support"))]
pub fn either_fn() {}
"#;

const GATED_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = ['app', 'support']\nresolver = '2'\n",
    ),
    (
        "app/Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
         [dependencies]\nsupport = { path = '../support', features = ['prod'] }\n\
         [dev-dependencies]\nsupport = { path = '../support', features = ['test-support'] }\n",
    ),
    ("app/src/lib.rs", "pub fn app() { support::always(); }\n"),
    (
        "support/Cargo.toml",
        "[package]\nname = 'support'\nversion = '0.1.0'\nedition = '2021'\nautotests = false\n\
         [features]\ntest-support = []\nprod = []\n",
    ),
    ("support/src/lib.rs", GATED_SUPPORT_LIB),
    (
        "support/tests/fixtures.rs",
        "pub fn fixture() {}\npub mod nested {\n    pub fn deep() {}\n}\n",
    ),
];

#[test]
fn code_that_only_a_dev_dependency_feature_keeps_is_test_support() {
    // The rule reads the unit of the compilation through its declarations accounting, which only
    // a checked build publishes.
    let fixture = WorkspaceFixture::new("role-map-gated", GATED_FILES).expect("write fixture");
    fixture
        .build(
            rmc_graph_build::BuildOptions {
                force_rebuild: true,
                ..rmc_graph_build::BuildOptions::legacy_cargo()
            },
            rmc_graph_build::FixturePolicy::Production,
        )
        .expect("build and publish the fixture");
    let snapshot = fixture.snapshot().expect("open the published snapshot");
    let map = RoleMap::build(&snapshot).expect("build role map");

    for name in [
        "support::helpers::mock",
        "support::helpers::Fake",
        "support::helpers::Fake::new",
        "support::fixtures::fixture",
        "support::fixtures::nested::deep",
        "support::gated_fn",
    ] {
        assert_eq!(role(&map, &snapshot, name), CodeRole::TestSupport, "{name}");
    }
    // A feature that a normal edge enables, ungated code, and a cfg that holds without the
    // dev-only feature stay production.
    for name in [
        "support::prod_fn",
        "support::always",
        "support::either_fn",
        "app::app",
    ] {
        assert_eq!(role(&map, &snapshot, name), CodeRole::Production, "{name}");
    }
    // The file of a gated module and a site in gated code are test-support code.
    assert_eq!(
        map.role_of_file("support/tests/fixtures.rs"),
        CodeRole::TestSupport
    );
    let site = GATED_SUPPORT_LIB.find("helpers::mock();").expect("site") as u32;
    let container = map.role_of_span("support/src/lib.rs", (site, site + 1));
    assert_eq!(container, CodeRole::TestSupport);
    let support = compilation(&snapshot, "support", "lib");
    assert_eq!(
        map.compilation(support).expect("support lib").role,
        CodeRole::Production
    );
    assert_eq!(
        map.site_role(container, [support], || false),
        CodeRole::TestSupport
    );
    // The role filter removes it by default, as other test-support code.
    assert!(!RoleFilter::PRODUCTION.admits(CodeRole::TestSupport));
    assert!(
        RoleFilter {
            include_tests: true,
            include_examples: false
        }
        .admits(CodeRole::TestSupport)
    );
}

#[test]
fn cross_crate_sites_classifies_manifest_prelude_vs_explicit_extern_crate() {
    use std::collections::BTreeMap;

    const EXTERN_FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\n\
             members = ['app', 'unused_dep', 'explicit_dep', \
             'crate_vis_dep', 'cfg_dep', 'dev_support']\n\
             resolver = '2'\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nunused_dep = { path = '../unused_dep' }\n\
             explicit_dep = { path = '../explicit_dep' }\n\
             crate_vis_dep = { path = '../crate_vis_dep' }\n\
             cfg_dep = { path = '../cfg_dep' }\n\
             [dev-dependencies]\ndev_support = { path = '../dev_support' }\n",
        ),
        ("app/build.rs", "fn main() {}\n"),
        (
            "app/src/lib.rs",
            "extern crate explicit_dep;\npub(crate) extern crate crate_vis_dep;\n\
             #[cfg(any(test, custom_flag))]\nextern crate cfg_dep;\n\
             pub fn run() { explicit_dep::ping(); }\n",
        ),
        (
            "unused_dep/Cargo.toml",
            "[package]\nname = 'unused_dep'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("unused_dep/src/lib.rs", "pub fn idle() {}\n"),
        (
            "explicit_dep/Cargo.toml",
            "[package]\nname = 'explicit_dep'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("explicit_dep/src/lib.rs", "pub fn ping() {}\n"),
        (
            "crate_vis_dep/Cargo.toml",
            "[package]\nname = 'crate_vis_dep'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("crate_vis_dep/src/lib.rs", "pub fn pong() {}\n"),
        (
            "cfg_dep/Cargo.toml",
            "[package]\nname = 'cfg_dep'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("cfg_dep/src/lib.rs", "pub fn gated() {}\n"),
        (
            "dev_support/Cargo.toml",
            "[package]\nname = 'dev_support'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("dev_support/src/lib.rs", "pub fn helper() {}\n"),
    ];
    let fixture = WorkspaceFixture::new("role-map-extern-prelude", EXTERN_FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build declarations");
    let snap = fixture.publish(&graph).expect("publish");
    let map = RoleMap::build(&snap).expect("role map");
    let rtxn = snap.read_txn().expect("rtxn");
    let nodes: BTreeMap<_, _> = rtxn
        .nodes()
        .expect("nodes")
        .collect::<Result<_, _>>()
        .expect("collect nodes");
    let sites = map
        .cross_crate_sites(&snap, &nodes, |_, _, _, _| true)
        .expect("cross_crate_sites");
    let app = compilation(&snap, "app", "lib");
    let kinds_to = |producer_name: &str| -> Vec<(CrossCrateSiteKind, CodeRole)> {
        let producer = compilation(&snap, producer_name, "lib");
        sites
            .iter()
            .filter(|s| s.consumer == app && s.producer == producer)
            .map(|s| (s.kind, s.role))
            .collect()
    };

    // Synthetic Cargo extern-prelude only -> ManifestPrelude, no Import/Usage.
    assert_eq!(
        kinds_to("unused_dep"),
        vec![(CrossCrateSiteKind::ManifestPrelude, CodeRole::Production)]
    );
    // Explicit `extern crate` + usage -> keeps both ManifestPrelude and real Import/Usage.
    let explicit_kinds = kinds_to("explicit_dep");
    assert!(
        explicit_kinds.contains(&(CrossCrateSiteKind::ManifestPrelude, CodeRole::Production)),
        "{explicit_kinds:?}"
    );
    assert!(
        explicit_kinds.contains(&(
            CrossCrateSiteKind::Import(BindingKind::ExternCrateImport),
            CodeRole::Production,
        )),
        "{explicit_kinds:?}"
    );
    assert!(
        explicit_kinds.contains(&(CrossCrateSiteKind::Usage, CodeRole::Production)),
        "{explicit_kinds:?}"
    );
    // Explicit `pub(crate) extern crate` at crate root has a BindingSite -> Import, not prelude.
    assert_eq!(
        kinds_to("crate_vis_dep"),
        vec![(
            CrossCrateSiteKind::Import(BindingKind::ExternCrateImport),
            CodeRole::Production,
        )]
    );
    // Explicit `#[cfg(any(test, custom_flag))] extern crate` respects unknown-cfg gaps -> Unknown
    // (preserved under RoleFilter::PRODUCTION), while its synthetic prelude stays Production.
    let cfg_kinds = kinds_to("cfg_dep");
    assert!(
        cfg_kinds.contains(&(CrossCrateSiteKind::ManifestPrelude, CodeRole::Production)),
        "{cfg_kinds:?}"
    );
    assert!(
        cfg_kinds.contains(&(
            CrossCrateSiteKind::Import(BindingKind::ExternCrateImport),
            CodeRole::Unknown,
        )),
        "{cfg_kinds:?}"
    );
    assert!(RoleFilter::PRODUCTION.admits(CodeRole::Unknown));
    // Dev-only manifest dep gets Test role on prelude even with an UnknownCfg gap in
    // `app/src/lib.rs`, and compilation_dependents still classifies `dev_support` (declared by
    // its `support` name segment) as TestSupport.
    assert_eq!(
        kinds_to("dev_support"),
        vec![(CrossCrateSiteKind::ManifestPrelude, CodeRole::Test)]
    );
    assert_eq!(
        map.compilation(compilation(&snap, "dev_support", "lib"))
            .expect("dev_support")
            .role,
        CodeRole::TestSupport
    );
}

/// `viewer` and `kit` are only dev-dependencies of `app`. Another workspace may link `viewer`
/// as a product, so only `kit`, declared by its `tests/support/` path, is test support (G3).
const DEV_ONLY_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = ['app', 'viewer', 'tests/support/kit']\nresolver = '2'\n",
    ),
    (
        "app/Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
         [dev-dependencies]\nviewer = { path = '../viewer' }\n\
         kit = { path = '../tests/support/kit' }\n",
    ),
    ("app/src/lib.rs", "pub fn app() {}\n"),
    (
        "app/tests/it.rs",
        "#[test]\nfn it() { app::app(); viewer::draw(); kit::fixture(); }\n",
    ),
    (
        "viewer/Cargo.toml",
        "[package]\nname = 'viewer'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("viewer/src/lib.rs", "pub fn draw() {}\n"),
    (
        "tests/support/kit/Cargo.toml",
        "[package]\nname = 'kit'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("tests/support/kit/src/lib.rs", "pub fn fixture() {}\n"),
];

#[test]
fn a_dev_only_library_is_test_support_only_when_it_declares_it() {
    let fixture = WorkspaceFixture::new("role-map-dev-only", DEV_ONLY_FILES).expect("fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declarations");
    let snapshot = fixture.publish(&graph).expect("publish declaration graph");
    let map = RoleMap::build(&snapshot).expect("build role map");

    assert_eq!(role(&map, &snapshot, "viewer::draw"), CodeRole::Production);
    let viewer = compilation(&snapshot, "viewer", "lib");
    assert_eq!(
        map.compilation(viewer).expect("viewer lib").role,
        CodeRole::Production
    );
    assert!(RoleFilter::PRODUCTION.admits(role(&map, &snapshot, "viewer::draw")));

    assert_eq!(role(&map, &snapshot, "kit::fixture"), CodeRole::TestSupport);
    let kit = compilation(&snapshot, "kit", "lib");
    assert_eq!(
        map.compilation(kit).expect("kit lib").role,
        CodeRole::TestSupport
    );
}
