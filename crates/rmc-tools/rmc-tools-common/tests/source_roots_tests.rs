//! The workspace source roots as search starts (on-point walk fix).

use super::*;
use std::fs;

/// A scratch workspace below this repo's `target/`, never the system temp directory.
fn scratch() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/source-roots-tests");
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn the_starts_are_the_existing_package_roots_and_never_the_docs() {
    let dir = scratch();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\n",
    );
    write(
        root,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(root, "crates/a/src/lib.rs", "");
    write(root, ".docs/scratchpad/run/case.rs", "");
    assert_eq!(
        rust_source_search_starts(root).unwrap(),
        ["crates/a"],
        "the member, not the scratch tree"
    );
}

#[test]
fn a_root_package_starts_only_at_its_existing_source_trees() {
    let dir = scratch();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"rooted\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "");
    write(root, "tests/it.rs", "");
    assert_eq!(
        rust_source_search_starts(root).unwrap(),
        ["src", "tests"],
        "examples, benches and build.rs do not exist here"
    );
}

#[test]
fn no_root_manifest_keeps_the_whole_workspace() {
    let dir = scratch();
    write(dir.path(), "src/lib.rs", "");
    assert!(rust_source_search_starts(dir.path()).is_none());
}

#[test]
fn workspace_packages_resolve_crate_names_and_path_roles_process_free() {
    let dir = scratch();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\n",
    );
    write(
        root,
        "crates/my-app/Cargo.toml",
        "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(root, "crates/my-app/src/lib.rs", "");
    write(
        root,
        "crates/custom-lib/Cargo.toml",
        "[package]\nname = \"custom-pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"custom_crate\"\n",
    );
    write(root, "crates/custom-lib/src/lib.rs", "");

    let ws = WorkspaceRoot::open(root).unwrap().handle();
    let pkgs = WorkspacePackages::discover(&ws);
    assert_eq!(
        pkgs.crate_name_for_file("crates/my-app/src/paths.rs"),
        Some("my_app")
    );
    assert_eq!(
        pkgs.crate_name_for_file("crates/custom-lib/src/lib.rs"),
        Some("custom_crate")
    );
    assert_eq!(
        pkgs.path_role_for_file("crates/my-app/src/lib.rs"),
        Some(PathCodeRole::Production)
    );
    assert_eq!(
        pkgs.path_role_for_file("crates/my-app/build.rs"),
        Some(PathCodeRole::Production)
    );
    assert_eq!(
        pkgs.path_role_for_file("crates/my-app/tests/it.rs"),
        Some(PathCodeRole::Test)
    );
    assert_eq!(
        pkgs.path_role_for_file("crates/my-app/examples/demo.rs"),
        Some(PathCodeRole::ExampleBench)
    );
    assert_eq!(
        pkgs.path_role_for_file("crates/my-app/benches/perf.rs"),
        Some(PathCodeRole::ExampleBench)
    );
    assert_eq!(pkgs.path_role_for_file("scripts/helper.rs"), None);

    // Bare directory without Cargo.toml still classifies src/, tests/, examples/, benches/, build.rs.
    let bare = scratch();
    write(bare.path(), "src/lib.rs", "");
    let bare_ws = WorkspaceRoot::open(bare.path()).unwrap().handle();
    let bare_pkgs = WorkspacePackages::discover(&bare_ws);
    assert_eq!(
        bare_pkgs.path_role_for_file("src/lib.rs"),
        Some(PathCodeRole::Production)
    );
    assert_eq!(
        bare_pkgs.path_role_for_file("tests/it.rs"),
        Some(PathCodeRole::Test)
    );
    assert_eq!(
        bare_pkgs.path_role_for_file("examples/ex.rs"),
        Some(PathCodeRole::ExampleBench)
    );
    assert_eq!(bare_pkgs.path_role_for_file("other/x.rs"), None);
}
