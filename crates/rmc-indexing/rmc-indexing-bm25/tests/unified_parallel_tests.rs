use super::*;
use rmc_workspace_fs::WorkspaceRoot;
use std::path::Path;

#[cfg(target_family = "unix")]
#[test]
fn preparation_is_confined_and_skips_generated_trees() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("src")).unwrap();
    std::fs::create_dir_all(temp.path().join("target")).unwrap();
    std::fs::write(temp.path().join("src/lib.rs"), "pub fn live() {}\n").unwrap();
    std::fs::write(
        temp.path().join("target/generated.rs"),
        "pub fn generated() {}\n",
    )
    .unwrap();
    std::fs::write(outside.path().join("secret.rs"), "pub fn outside() {}\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), temp.path().join("cache-link")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("missing"),
        temp.path().join("dangling-link"),
    )
    .unwrap();
    let workspace = WorkspaceRoot::open(temp.path()).unwrap().handle();
    let core = IndexerCore::with_backend(Path::new("unused"), None, Default::default()).unwrap();
    let mut stats = IndexStats::default();
    let prepared = prepare_workspace(&workspace, &core, &mut stats).unwrap();
    assert_eq!(prepared.sources.len(), 1);
    assert!(prepared.sources[0].path.ends_with("src/lib.rs"));
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// On-point walk fix: preparation walks only the workspace source roots from the manifests. A
/// scratch tree with more files than the walk bounds beside the packages, and a stray `.rs` file
/// outside every package, are never visited; a nested fixture crate inside a package still is.
/// Scratch below this repo's `target/`, never the system temp directory.
#[test]
fn preparation_walks_only_the_package_roots_beside_a_large_scratch_tree() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/source-roots-tests");
    std::fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    let root = temp.path();
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
    };
    write(root, "Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    write(root, "crates/live/Cargo.toml", &package("live"));
    write(root, "crates/live/src/lib.rs", "pub fn live() {}\n");
    write(root, "crates/live/tests/it.rs", "#[test]\nfn it() {}\n");
    write(root, "crates/live/fixtures/demo/Cargo.toml", &package("demo"));
    write(root, "crates/live/fixtures/demo/src/lib.rs", "pub fn demo() {}\n");
    write(root, "stray.rs", "fn stray() {}\n");
    for run in 0..101 {
        for case in 0..100 {
            write(
                root,
                &format!(".docs/scratchpad/run-{run:03}/case-{case:03}.rs"),
                "fn scratch() {}\n",
            );
        }
    }
    let workspace = WorkspaceRoot::open(root).unwrap().handle();
    let core = IndexerCore::with_backend(Path::new("unused"), None, Default::default()).unwrap();
    let mut stats = IndexStats::default();
    let prepared = prepare_workspace(&workspace, &core, &mut stats)
        .expect("10,100 scratch files beside the packages do not reach the walk bounds");
    let mut paths: Vec<String> = prepared
        .sources
        .iter()
        .map(|source| source.path.display().to_string())
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            "crates/live/fixtures/demo/src/lib.rs",
            "crates/live/src/lib.rs",
            "crates/live/tests/it.rs",
        ]
    );
}

/// A package at the workspace root indexes its source trees, not the other trees of the root.
#[test]
fn preparation_of_a_root_package_takes_its_src_and_tests_but_not_docs() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/source-roots-tests");
    std::fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    let root = temp.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"rooted\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "pub fn live() {}\n");
    write(root, "tests/it.rs", "#[test]\nfn it() {}\n");
    write(root, "build.rs", "fn main() {}\n");
    write(root, ".docs/example.rs", "fn doc() {}\n");
    write(root, "docs/example.rs", "fn doc() {}\n");
    let workspace = WorkspaceRoot::open(root).unwrap().handle();
    let core = IndexerCore::with_backend(Path::new("unused"), None, Default::default()).unwrap();
    let mut stats = IndexStats::default();
    let prepared = prepare_workspace(&workspace, &core, &mut stats).unwrap();
    let mut paths: Vec<String> = prepared
        .sources
        .iter()
        .map(|source| source.path.display().to_string())
        .collect();
    paths.sort();
    assert_eq!(paths, ["build.rs", "src/lib.rs", "tests/it.rs"]);
}
