//! A real Cargo workspace with one item of each code role (`.plans/test-role-filter.md`,
//! section 6), shared by the seed and KNN tests. The same layout as the fixture of
//! `rmc-graph-roles`.

use rmc_graph_build::WorkspaceFixture;
use rmc_graph_store::OpenedSnapshot;

const FILES: &[(&str, &str)] = &[
    ("Cargo.toml", "[workspace]\nmembers = ['app', 'shared', 'support']\nresolver = '2'\n"),
    (
        "app/Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
         [features]\ntesting = []\n\
         [dependencies]\nshared = { path = '../shared' }\n\
         [dev-dependencies]\nsupport = { path = '../support' }\n",
    ),
    // The build script keeps `custom_flag` unknown.
    ("app/build.rs", "fn main() {}\n"),
    (
        "app/src/lib.rs",
        "pub fn prod() { shared::shared_fn(); }\n\
         #[test]\nfn t() { prod(); }\n\
         #[cfg_attr(test, test)]\nfn u() {}\n\
         #[cfg(not(test))]\npub fn real() {}\n\
         #[cfg(feature = \"testing\")]\npub fn f() {}\n\
         #[cfg(any(test, custom_flag))]\npub fn g() {}\n\
         #[cfg(test)]\nmod tests {\n    pub fn helper() { support::fixture_data(); }\n}\n\
         #[cfg(test)]\n#[path = \"../tests/unit/x.rs\"]\nmod x;\n",
    ),
    ("app/tests/unit/x.rs", "pub fn path_helper() {}\n"),
    (
        "app/tests/it.rs",
        "fn integration_helper() {}\n#[test]\nfn it() { app::prod(); integration_helper(); support::fixture_data(); }\n",
    ),
    (
        "app/examples/demo.rs",
        "fn demo_main() { support::fixture_data(); }\nfn main() { demo_main(); }\n",
    ),
    ("app/benches/b.rs", "fn bench_helper() {}\nfn main() { bench_helper(); }\n"),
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
    ("support/src/lib.rs", "pub fn fixture_data() -> u32 { shared::shared_fn(); 1 }\n"),
];

/// Production and unknown items (the default seeds).
pub(crate) const PRODUCTION_ITEMS: &[&str] = &[
    "app::f",
    "app::g",
    "app::prod",
    "app::real",
    "app::u",
    "build_script_build::main",
    "shared::shared_fn",
];
/// Test items (`include_tests`).
pub(crate) const TEST_ITEMS: &[&str] = &[
    "app::t",
    "app::tests::helper",
    "app::x::path_helper",
    "it::integration_helper",
    "it::it",
];
/// Test-support items (`include_tests`).
pub(crate) const TEST_SUPPORT_ITEMS: &[&str] = &["support::fixture_data"];
/// Example and bench items (`include_examples`).
pub(crate) const EXAMPLE_BENCH_ITEMS: &[&str] =
    &["b::bench_helper", "b::main", "demo::demo_main", "demo::main"];

pub(crate) struct RoleFixture {
    _fixture: WorkspaceFixture,
    pub(crate) snapshot: OpenedSnapshot,
}

impl RoleFixture {
    pub(crate) fn new() -> Self {
        let fixture = WorkspaceFixture::new("similarity-roles", FILES).expect("write fixture");
        let graph = fixture.declaration_graph().expect("plan and build declarations");
        let snapshot = fixture.publish(&graph).expect("publish declaration graph");
        Self {
            _fixture: fixture,
            snapshot,
        }
    }
}

/// The sorted union of item-name lists.
pub(crate) fn names(lists: &[&[&str]]) -> Vec<String> {
    let mut names: Vec<String> = lists
        .iter()
        .flat_map(|list| list.iter().map(|name| (*name).to_owned()))
        .collect();
    names.sort();
    names
}
