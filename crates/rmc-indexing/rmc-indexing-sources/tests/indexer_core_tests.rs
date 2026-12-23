
use super::*;
use rmc_workspace_fs::WorkspaceRoot;

#[test]
fn process_source_needs_no_filesystem_access() {
    let mut core =
        IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default()).unwrap();
    core.chunk_token_override = Some(Arc::new(|_| None));
    let processed = core
        .process_source(
            Path::new("src/lib.rs"),
            "pub fn value() -> u32 { 1 }\n".into(),
        )
        .unwrap();
    assert_eq!(processed.path, Path::new("src/lib.rs"));
    assert!(!processed.chunks.is_empty());
}

#[test]
fn source_without_indexable_symbols_is_a_policy_skip() {
    let core =
        IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default()).unwrap();
    let error = core
        .process_source(
            Path::new("src/prelude.rs"),
            "pub use anyhow::Result;\n".into(),
        )
        .unwrap_err();
    assert!(matches!(error, IndexingError::PolicySkip(_)));
}

/// The fixture sits in `tests/`, a source tree of the root package: since the on-point walk fix a
/// package at the workspace root walks only `src/`, `tests/`, `examples/` and `benches/` for
/// nested manifests, not every top-level directory.
#[test]
fn nearest_nested_manifest_overrides_enclosing_package_edition() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        "[package]\nname='outer'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("src/lib.rs"),
        "pub fn outer() {}\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace_dir.path().join("tests/fixtures/legacy/src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("tests/fixtures/legacy/Cargo.toml"),
        "[package]\nname='legacy'\nversion='0.1.0'\nedition='2015'\n",
    )
    .unwrap();
    let source = "pub fn async() -> u32 { 15 }\n";
    std::fs::write(
        workspace_dir.path().join("tests/fixtures/legacy/src/lib.rs"),
        source,
    )
    .unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let mut core =
        IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default()).unwrap();
    core.set_current_syntax_editions(Some(&workspace), &EditionSource::CargoMetadata)
        .unwrap();

    let processed = core
        .process_source(Path::new("tests/fixtures/legacy/src/lib.rs"), source.into())
        .unwrap();
    assert!(
        processed
            .chunks
            .iter()
            .any(|chunk| chunk.context.symbol_name == "async")
    );
}

/// On-point walk fix: in a virtual workspace the nested-manifest walk takes the member package
/// directories that Cargo metadata reports, so a fixture crate inside a member keeps its own
/// edition, while a scratch tree beside the members is never walked. Scratch below this repo's
/// `target/`, never the system temp directory.
#[test]
fn a_fixture_crate_inside_a_member_package_keeps_its_edition() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/source-roots-tests");
    std::fs::create_dir_all(&base).unwrap();
    // Canonical, as Cargo metadata reports package paths: a `..` would keep them from stripping.
    let workspace_dir = tempfile::tempdir_in(base.canonicalize().unwrap()).unwrap();
    let root = workspace_dir.path();
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("Cargo.toml", "[workspace]\nmembers = [\"crates/outer\"]\n");
    write(
        "crates/outer/Cargo.toml",
        "[package]\nname='outer'\nversion='0.1.0'\nedition='2024'\n",
    );
    write("crates/outer/src/lib.rs", "pub fn outer() {}\n");
    write(
        "crates/outer/fixtures/legacy/Cargo.toml",
        "[package]\nname='legacy'\nversion='0.1.0'\nedition='2015'\n",
    );
    let source = "pub fn async() -> u32 { 15 }\n";
    write("crates/outer/fixtures/legacy/src/lib.rs", source);
    for case in 0..10_050 {
        write(&format!(".docs/scratchpad/run/case-{case:05}.txt"), "");
    }
    let workspace = WorkspaceRoot::open(root).unwrap().handle();
    let mut core =
        IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default()).unwrap();
    core.set_current_syntax_editions(Some(&workspace), &EditionSource::CargoMetadata)
        .expect("a scratch tree beside the members does not reach the walk bounds");

    let processed = core
        .process_source(
            Path::new("crates/outer/fixtures/legacy/src/lib.rs"),
            source.into(),
        )
        .unwrap();
    assert!(
        processed
            .chunks
            .iter()
            .any(|chunk| chunk.context.symbol_name == "async"),
        "the 2015 fixture parses `async` as an identifier"
    );
}

#[test]
fn supplied_editions_govern_syntax_indexing_without_cargo_and_none_uses_the_default() {
    let workspace_dir = tempfile::tempdir().unwrap();
    // No Cargo.toml anywhere: only the supplied editions know that the nested crate is 2015.
    std::fs::create_dir_all(workspace_dir.path().join("src")).unwrap();
    std::fs::create_dir_all(workspace_dir.path().join("fixtures/legacy/src")).unwrap();
    let source = "pub fn async() -> u32 { 15 }\n";
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let supplied = EditionSource::Supplied(SuppliedEditions::from_target_roots([
        (PathBuf::from("src/lib.rs"), RustEdition::Rust2021),
        (
            PathBuf::from("fixtures/legacy/src/lib.rs"),
            RustEdition::Rust2015,
        ),
    ]));
    let core_with = |source: &EditionSource| {
        let mut core =
            IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default())
                .unwrap();
        core.set_current_syntax_editions(Some(&workspace), source)
            .unwrap();
        core
    };
    let core = core_with(&supplied);
    let processed = core
        .process_source(Path::new("fixtures/legacy/src/lib.rs"), source.into())
        .unwrap();
    assert!(
        processed
            .chunks
            .iter()
            .any(|chunk| chunk.context.symbol_name == "async")
    );
    assert!(
        processed
            .chunks
            .iter()
            .all(|chunk| chunk.context.module_path == ["crate"]),
        "a supplied root file labels as the crate root"
    );
    assert!(
        core.process_source(Path::new("src/lib.rs"), source.into())
            .is_err(),
        "the 2021 root does not take 2015 syntax"
    );
    // `None` supplies no edition: the default edition (2021) parses, and there is no edition marker.
    let none = core_with(&EditionSource::None);
    assert!(
        none.process_source(Path::new("fixtures/legacy/src/lib.rs"), source.into())
            .is_err(),
        "the default edition is 2021"
    );
    assert_eq!(none.syntax_edition_identity(), None);
    assert!(core.syntax_edition_identity().is_some());
}

#[test]
fn syntax_only_module_path_uses_custom_cargo_target_root() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        "[package]\nname='custom-root-fixture'\nversion='0.1.0'\nedition='2021'\n\
             [lib]\npath='entry/custom.rs'\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace_dir.path().join("entry/child")).unwrap();
    std::fs::write(
        workspace_dir.path().join("entry/custom.rs"),
        "pub mod child;\npub fn root_item() {}\n",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("entry/child/mod.rs"),
        "pub fn nested_item() {}\n",
    )
    .unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let mut core =
        IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default()).unwrap();
    core.chunk_token_override = Some(Arc::new(|_| None));
    core.set_current_syntax_editions(Some(&workspace), &EditionSource::CargoMetadata)
        .unwrap();

    let root = core
        .process_source(
            Path::new("entry/custom.rs"),
            "pub mod child;\npub fn root_item() {}\n".into(),
        )
        .unwrap();
    let root_chunk = root
        .chunks
        .iter()
        .find(|chunk| chunk.context.symbol_name == "root_item")
        .expect("root_item chunk");
    assert_eq!(
        root_chunk.context.module_path,
        vec!["crate".to_string()],
        "custom Cargo root must label as crate, not the raw file stem"
    );

    let nested = core
        .process_source(
            Path::new("entry/child/mod.rs"),
            "pub fn nested_item() {}\n".into(),
        )
        .unwrap();
    let nested_chunk = nested
        .chunks
        .iter()
        .find(|chunk| chunk.context.symbol_name == "nested_item")
        .expect("nested_item chunk");
    assert_eq!(
        nested_chunk.context.module_path,
        vec!["crate".to_string(), "child".to_string()],
        "nested modules under a custom root must not use raw path stems only"
    );

    // Path-only fallback still mislabels without Cargo roots.
    let naive = Chunker::new().syntax_module_path(Path::new("entry/custom.rs"));
    assert_ne!(
        naive,
        vec!["crate".to_string()],
        "fixture must exercise the path-heuristic failure mode"
    );
}
