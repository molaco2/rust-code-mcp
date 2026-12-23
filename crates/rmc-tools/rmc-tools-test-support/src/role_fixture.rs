//! A real Cargo workspace with one item of each code role (`.plans/test-role-filter.md`,
//! section 6), for the role-filter tests of the search and discover tools. The layout is the one
//! of the `rmc-graph-roles` fixture, plus one `const` in production code and one in test code:
//! a BM25 chunk on a `const` maps to no search item, so it is a keyword-only row.

use rmc_graph_build::WorkspaceFixture;
use rmc_graph_store::OpenedSnapshot;

/// The source of `app/src/lib.rs`.
pub const APP_LIB: &str = "pub fn prod() { shared::shared_fn(); }\n\
#[test]\nfn t() { prod(); }\n\
#[cfg_attr(test, test)]\nfn u() {}\n\
#[cfg(not(test))]\npub fn real() {}\n\
#[cfg(feature = \"testing\")]\npub fn f() {}\n\
#[cfg(any(test, custom_flag))]\npub fn g() {}\n\
pub const PROD_LIMIT: u32 = 3;\n\
#[cfg(test)]\nmod tests {\n    pub fn helper() { support::fixture_data(); }\n    pub const TEST_LIMIT: u32 = 4;\n}\n\
#[cfg(test)]\n#[path = \"../tests/unit/x.rs\"]\nmod x;\n";

/// The source of `app/tests/it.rs`.
pub const APP_IT: &str =
    "fn integration_helper() {}\n#[test]\nfn it() { app::prod(); integration_helper(); support::fixture_data(); }\n";

/// The source of `app/src/orphan.rs`, a file that no compilation contains.
pub const ORPHAN: &str = "pub const ORPHAN_LIMIT: u32 = 5;\n";

/// The source of `app/examples/demo.rs`.
pub const APP_DEMO: &str = "fn demo_main() { support::fixture_data(); }\nfn main() { demo_main(); }\n";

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
    ("app/src/lib.rs", APP_LIB),
    ("app/tests/unit/x.rs", "pub fn path_helper() {}\n"),
    ("app/tests/it.rs", APP_IT),
    ("app/examples/demo.rs", APP_DEMO),
    ("app/benches/b.rs", "fn bench_helper() {}\nfn main() { bench_helper(); }\n"),
    // A file that no module declares: no compilation contains it.
    ("app/src/orphan.rs", ORPHAN),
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

/// Production and unknown items: the default result scope.
pub const PRODUCTION_ITEMS: &[&str] = &[
    "app::f",
    "app::g",
    "app::prod",
    "app::real",
    "app::u",
    "build_script_build::main",
    "shared::shared_fn",
];
/// Test items (`include_tests`).
pub const TEST_ITEMS: &[&str] = &[
    "app::t",
    "app::tests::helper",
    "app::x::path_helper",
    "it::integration_helper",
    "it::it",
];
/// Test-support items (`include_tests`).
pub const TEST_SUPPORT_ITEMS: &[&str] = &["support::fixture_data"];
/// Example and bench items (`include_examples`).
pub const EXAMPLE_BENCH_ITEMS: &[&str] =
    &["b::bench_helper", "b::main", "demo::demo_main", "demo::main"];

/// The published role fixture. The workspace lives as long as this value.
pub struct RoleFixture {
    fixture: WorkspaceFixture,
    pub snapshot: OpenedSnapshot,
}

impl RoleFixture {
    pub fn new(name: &str) -> Self {
        let fixture = WorkspaceFixture::new(name, FILES).expect("write role fixture");
        let graph = fixture.declaration_graph().expect("plan and build declarations");
        let snapshot = fixture.publish(&graph).expect("publish declaration graph");
        Self { fixture, snapshot }
    }

    /// The workspace root.
    pub fn root(&self) -> &std::path::Path {
        self.fixture.root()
    }
}

/// The one-based line of the first line of `source` that contains `needle`.
pub fn line_of(source: &str, needle: &str) -> u32 {
    source
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("`{needle}` is not in the fixture source"))
        as u32
        + 1
}

/// The byte span of the first occurrence of `needle` in `source`.
pub fn span_of(source: &str, needle: &str) -> (u32, u32) {
    let start = source
        .find(needle)
        .unwrap_or_else(|| panic!("`{needle}` is not in the fixture source"));
    (start as u32, (start + needle.len()) as u32)
}

/// The sorted union of item-name lists.
pub fn names(lists: &[&[&str]]) -> Vec<String> {
    let mut names: Vec<String> = lists
        .iter()
        .flat_map(|list| list.iter().map(|name| (*name).to_owned()))
        .collect();
    names.sort();
    names
}
