//! A real Cargo workspace with one declaration that the build drops (missing-derive-types F1):
//! `app::dropped::Hidden` has an attribute that the frontend cannot prove inert, so the build
//! records a Declarations gap and emits no node. The crate `tidy` has complete declarations.

use rmc_graph_build::WorkspaceFixture;
use rmc_graph_store::OpenedSnapshot;

/// The source of `app/src/dropped.rs`: `Hidden` is quarantined, `kept` stays.
pub const APP_DROPPED: &str = "#[unproved_attribute]\npub struct Hidden;\n\npub fn kept() {}\n";

const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = ['app', 'tidy']\nresolver = '2'\n",
    ),
    (
        "app/Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("app/src/lib.rs", "pub mod clean;\npub mod dropped;\n"),
    ("app/src/clean.rs", "pub fn present() {}\n"),
    ("app/src/dropped.rs", APP_DROPPED),
    (
        "tidy/Cargo.toml",
        "[package]\nname = 'tidy'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("tidy/src/lib.rs", "pub fn tidy_fn() {}\n"),
];

/// Re-exports of a dropped declaration across crates (missing-derive-types step 8b).
///
/// `reex_b::inner::Deep` is quarantined. The crate `reex_a` reaches it only through re-exports:
/// the named module re-export `reex_a::inner` (the root has no other import, so the root's
/// Bindings are complete), the glob in `reex_a::glob`, and the chain `reex_a::hop::again`. The
/// crates `tidy_a` and `tidy_b` have the same shape with complete declarations.
pub const REEXPORT_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = ['reex_a', 'reex_b', 'tidy_a', 'tidy_b']\nresolver = '2'\n",
    ),
    (
        "reex_b/Cargo.toml",
        "[package]\nname = 'reex_b'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("reex_b/src/lib.rs", "pub mod inner;\n"),
    (
        "reex_b/src/inner.rs",
        "#[unproved_attribute]\npub struct Deep;\n\npub fn present() {}\n",
    ),
    (
        "reex_a/Cargo.toml",
        "[package]\nname = 'reex_a'\nversion = '0.1.0'\nedition = '2021'\n\n[dependencies]\nreex_b = { path = '../reex_b' }\n",
    ),
    (
        "reex_a/src/lib.rs",
        "pub use reex_b::inner;\n\npub mod glob {\n    pub use reex_b::inner::*;\n}\n\npub mod hop {\n    pub use crate::inner as again;\n}\n",
    ),
    (
        "tidy_b/Cargo.toml",
        "[package]\nname = 'tidy_b'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("tidy_b/src/lib.rs", "pub mod inner;\n"),
    ("tidy_b/src/inner.rs", "pub struct Shown;\n"),
    (
        "tidy_a/Cargo.toml",
        "[package]\nname = 'tidy_a'\nversion = '0.1.0'\nedition = '2021'\n\n[dependencies]\ntidy_b = { path = '../tidy_b' }\n",
    ),
    ("tidy_a/src/lib.rs", "pub use tidy_b::inner;\n"),
];

/// The published fixture. The workspace lives as long as this value.
pub struct DeclarationsFixture {
    fixture: WorkspaceFixture,
    pub snapshot: OpenedSnapshot,
}

impl DeclarationsFixture {
    pub fn new(name: &str) -> Self {
        Self::with_files(name, FILES)
    }

    /// A fixture with other workspace files, for example [`REEXPORT_FILES`].
    pub fn with_files(name: &str, files: &[(&str, &str)]) -> Self {
        let fixture = WorkspaceFixture::new(name, files).expect("write declarations fixture");
        let graph = fixture
            .declaration_graph()
            .expect("plan and build declarations");
        let snapshot = fixture.publish(&graph).expect("publish declaration graph");
        Self { fixture, snapshot }
    }

    /// A single-crate workspace fixture from crate-relative source files.
    pub fn single_crate(name: &str, crate_name: &str, crate_files: &[(&str, &str)]) -> Self {
        let ws_toml = format!("[workspace]\nmembers = ['{crate_name}']\nresolver = '2'\n");
        let pkg_toml =
            format!("[package]\nname = '{crate_name}'\nversion = '0.1.0'\nedition = '2021'\n");
        let pkg_path = format!("{crate_name}/Cargo.toml");
        let owned: Vec<(String, &str)> = crate_files
            .iter()
            .map(|(rel, body)| (format!("{crate_name}/{rel}"), *body))
            .collect();
        let mut files: Vec<(&str, &str)> = Vec::with_capacity(owned.len() + 2);
        files.push(("Cargo.toml", &ws_toml));
        files.push((&pkg_path, &pkg_toml));
        files.extend(owned.iter().map(|(path, body)| (path.as_str(), *body)));
        Self::with_files(name, &files)
    }

    /// The workspace root.
    pub fn root(&self) -> &std::path::Path {
        self.fixture.root()
    }
}
