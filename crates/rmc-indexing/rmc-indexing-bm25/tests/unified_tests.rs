// rmc-boundary: legacy-cargo

use super::*;
use rmc_engine_chunker::ChunkContextSource;
use rmc_graph_model::NodeKind;
use rmc_graph_store::{GraphStoreRoot, open_current};
use rmc_workspace_fs::{ArtifactRel, ArtifactRoot, WorkspaceRoot};

fn source_observation_fixture(
    mode: rmc_graph_store::PlanningMode,
) -> (
    tempfile::TempDir,
    WorkspaceFs,
    rmc_graph_store::OpenedSnapshot,
) {
    use rmc_graph_build::unit_inputs::{
        GeneratedInputs, InputCompleteness, ProducerIdentity, SourceOwnership, SourceRootInput,
        UnitInputSet, UnitInputs, UnitPlanSource,
    };
    use std::collections::{BTreeMap, BTreeSet};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let source = b"#![no_implicit_prelude]\npub fn value() {}\n";
    std::fs::write(root.join("src/lib.rs"), source).unwrap();
    // `src/orphan.rs`: a Rust file no module declares, inside a source root of the root package
    // (on-point walk fix: the BM25 walk takes only the package source roots).
    for path in [
        "src/orphan.rs",
        "vendor/graph_only.rs",
        "src/vendor/graph_only.rs",
        "src/.git/graph_only.rs",
        "src/secrets/filtered.rs",
        "target/neither.rs",
    ] {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), "pub fn orphan() {}\n").unwrap();
    }
    let workspace = WorkspaceRoot::open(&root).unwrap().handle();
    let artifacts_path = dir.path().join("artifacts");
    std::fs::create_dir(&artifacts_path).unwrap();
    let store = GraphStoreRoot::new(ArtifactRoot::open(&artifacts_path).unwrap().handle())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    let mut options = rmc_graph_build::BuildOptions {
        force_rebuild: true,
        ..rmc_graph_build::BuildOptions::legacy_cargo()
    };
    match mode {
        rmc_graph_store::PlanningMode::LegacyCargo => {
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname='source-observation-fixture'\nversion='0.1.0'\nedition='2021'\n",
            )
            .unwrap();
        }
        rmc_graph_store::PlanningMode::ExplicitInputs => {
            options.plan_source = UnitPlanSource::Explicit(UnitInputSet {
                schema: 1,
                producer: ProducerIdentity {
                    producer: "source-observation-fixture-v1".into(),
                    compiler: "supplied-compiler-v1".into(),
                    bridge: "supplied-bridge-v1".into(),
                },
                host_triple: "fixture-target".into(),
                target_triple: "fixture-target".into(),
                source_roots: vec![SourceRootInput {
                    id: "workspace".into(),
                    path: root.to_str().unwrap().into(),
                    ownership: SourceOwnership::Workspace,
                }],
                units: vec![UnitInputs {
                    external_aliases: Default::default(),
                    cfg_profile: None,
                    external_names: Default::default(),
                    id: "local".into(),
                    package_id: "local@0.1.0".into(),
                    package_name: "local".into(),
                    crate_name: "local".into(),
                    target_name: "local".into(),
                    target_kind: "lib".into(),
                    source_root: "workspace".into(),
                    root: "src/lib.rs".into(),
                    edition: "2021".into(),
                    target_triple: "fixture-target".into(),
                    domain: rmc_graph_build::native::CompilationDomain::Target,
                    cfg: BTreeSet::new(),
                    cfg_completeness: InputCompleteness::Complete,
                    features: BTreeSet::new(),
                    check_cfg: BTreeSet::new(),
                    semantic_options: BTreeMap::new(),
                    dependency_aliases: BTreeMap::new(),
                    sources: BTreeMap::from([("src/lib.rs".into(), Sha256::digest(source).into())]),
                    discovery: Vec::new(),
                    generated: GeneratedInputs {
                        completeness: InputCompleteness::Complete,
                        ..Default::default()
                    },
                }],
                declared_digest: None,
                cfg_profiles: Default::default(),
                external_packages: Default::default(),
            });
        }
    }
    rmc_graph_build::build_and_persist(&workspace, &store, options).unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    (dir, workspace, snapshot)
}

fn assert_shared_observation_matches_legacy(
    workspace: &WorkspaceFs,
    snapshot: &rmc_graph_store::OpenedSnapshot,
) -> WorkspaceIndexState {
    let fingerprint =
        rmc_graph_store::compute_fingerprint_for_manifest(workspace, snapshot.manifest()).unwrap();
    let legacy = current_workspace_index_state_with_fingerprint(
        workspace,
        Some((snapshot, &fingerprint)),
        &EditionSource::CargoMetadata,
    )
    .unwrap();
    let observed =
        observe_workspace_index_inputs(workspace, Some(snapshot), &EditionSource::CargoMetadata);
    assert_eq!(observed.graph_fingerprint().unwrap().unwrap(), fingerprint);
    assert_eq!(
        observed.index_state().unwrap(),
        &legacy,
        "v4 source digest, file count, syntax edition and graph binding must stay byte-identical"
    );
    assert_eq!(
        serde_json::to_vec(observed.index_state().unwrap()).unwrap(),
        serde_json::to_vec(&legacy).unwrap()
    );
    legacy
}

/// Markers only. That `None` and `Supplied` start no process is asserted by the serialized `native_index_no_process`
/// binaries of rmc-runtime and rmc-tools: the process-wide counter is racy among these parallel lib tests.
#[test]
fn the_edition_source_is_part_of_the_index_marker_and_none_is_the_default() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn value() {}\n").unwrap();
    let workspace = WorkspaceRoot::open(dir.path()).unwrap().handle();
    let supplied = |edition| {
        EditionSource::Supplied(crate::indexing::SuppliedEditions::from_target_roots([(
            std::path::PathBuf::from("src/lib.rs"),
            edition,
        )]))
    };
    let marker = |source: &EditionSource| {
        current_workspace_index_state(&workspace, source)
            .unwrap()
            .fingerprint
    };
    let sources = [
        EditionSource::None,
        supplied(rmc_graph_model::RustEdition::Rust2021),
        supplied(rmc_graph_model::RustEdition::Rust2015),
        EditionSource::CargoMetadata,
    ];
    let markers = sources.iter().map(marker).collect::<Vec<_>>();
    for (index, marker) in markers.iter().enumerate() {
        assert_eq!(
            markers.iter().filter(|other| *other == marker).count(),
            1,
            "source {index} shares its marker with another source"
        );
    }
    assert_eq!(
        marker(&sources[1]),
        markers[1],
        "the same source gives the same marker"
    );
    // The default source is the one without a process.
    assert_eq!(EditionSource::default(), EditionSource::None);
}

#[test]
fn shared_source_observation_preserves_cargo_marker_and_graph_binding() {
    let (_dir, workspace, snapshot) =
        source_observation_fixture(rmc_graph_store::PlanningMode::LegacyCargo);
    let current = assert_shared_observation_matches_legacy(&workspace, &snapshot);
    assert_eq!(
        current.indexed_files, 2,
        "consumer exclusions and the sensitive-file policy are unchanged"
    );
    assert_eq!(
        current.semantic_graph_id.as_deref(),
        Some(snapshot.graph_id())
    );
    std::fs::write(
        workspace.admitted_label().join("Cargo.toml"),
        "[package]\nname='source-observation-fixture'\nversion='0.1.0'\nedition='2015'\n",
    )
    .unwrap();
    let changed = assert_shared_observation_matches_legacy(&workspace, &snapshot);
    assert_ne!(
        changed.fingerprint, current.fingerprint,
        "the current syntax-edition identity remains part of the v4 marker"
    );
    assert_eq!(
        changed.semantic_graph_id, None,
        "changed graph configuration cannot keep the old graph binding"
    );
}

#[test]
fn shared_source_observation_preserves_explicit_marker_and_graph_binding() {
    let (_dir, workspace, snapshot) =
        source_observation_fixture(rmc_graph_store::PlanningMode::ExplicitInputs);
    let current = assert_shared_observation_matches_legacy(&workspace, &snapshot);
    assert_eq!(
        current.indexed_files, 2,
        "BM25 still includes the graph-undeclared workspace source"
    );
    assert_eq!(
        current.semantic_graph_id.as_deref(),
        Some(snapshot.graph_id())
    );
    std::fs::write(
        workspace.admitted_label().join("src/lib.rs"),
        "#![no_implicit_prelude]\npub fn changed() {}\n",
    )
    .unwrap();
    let changed = assert_shared_observation_matches_legacy(&workspace, &snapshot);
    assert_ne!(changed.fingerprint, current.fingerprint);
    assert_eq!(
        changed.semantic_graph_id, None,
        "changed declared sources do not shape BM25 through the stale graph"
    );
}

#[test]
fn shared_source_observation_preserves_invalid_utf8_source_refusal() {
    let (_dir, workspace, snapshot) =
        source_observation_fixture(rmc_graph_store::PlanningMode::LegacyCargo);
    std::fs::write(
        workspace.admitted_label().join("src/orphan.rs"),
        [0xff, 0xfe],
    )
    .unwrap();
    let fingerprint =
        rmc_graph_store::compute_fingerprint_for_manifest(&workspace, snapshot.manifest()).unwrap();
    assert!(
        current_workspace_index_state_with_fingerprint(
            &workspace,
            Some((&snapshot, &fingerprint)),
            &EditionSource::CargoMetadata
        )
        .unwrap_err()
        .to_string()
        .contains("not UTF-8")
    );
    let observed =
        observe_workspace_index_inputs(&workspace, Some(&snapshot), &EditionSource::CargoMetadata);
    assert_eq!(
        observed.graph_fingerprint().unwrap().unwrap(),
        fingerprint,
        "a BM25-only refusal must not discard graph freshness evidence"
    );
    assert!(
        observed
            .index_state()
            .unwrap_err()
            .to_string()
            .contains("not UTF-8")
    );
}

#[tokio::test]
async fn unchanged_confined_workspace_reuses_published_state() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifacts, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    let first = indexer.index_workspace(&workspace, false).await.unwrap();
    let second = indexer.index_workspace(&workspace, false).await.unwrap();
    assert_eq!(first.indexed_files, 1);
    assert_eq!(second.unchanged_files, 1);
}

/// TM-06: a refused confined operation (a cancelled background merge is the
/// real case) must fail the index call and leave the freshness marker
/// unpublished, instead of returning success over a degraded BM25 index.
#[tokio::test]
async fn confined_directory_refusal_fails_the_index_and_withholds_the_marker() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifacts, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    indexer
        .index_workspace(&workspace, false)
        .await
        .expect("clean index publishes");
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_some()
    );

    // Shape of the refusal Tantivy only logs when it cancels a merge.
    indexer.tantivy.confinement_faults().record(
        "write",
        Path::new("segment.store"),
        &std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            rmc_workspace_fs::ErrorCode::LimitBytes.as_str(),
        ),
    );
    let error = indexer
        .index_workspace(&workspace, true)
        .await
        .expect_err("a refused confined operation must fail the index call");
    assert!(format!("{error:#}").contains("limit_bytes"), "{error:#}");
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_none(),
        "a degraded index must not publish a Fresh marker"
    );
}

#[test]
fn workspace_source_match_ignores_semantic_graph_id() {
    let base = WorkspaceIndexState {
        version: 4,
        workspace_identity: "1:2".into(),
        fingerprint: "abc".into(),
        indexed_files: 3,
        semantic_graph_id: Some("graph-a".into()),
    };
    let swapped = WorkspaceIndexState {
        semantic_graph_id: Some("graph-b".into()),
        ..base.clone()
    };
    let drifted = WorkspaceIndexState {
        fingerprint: "def".into(),
        ..base.clone()
    };
    assert!(base.matches_workspace_sources(&swapped));
    assert_ne!(base, swapped);
    assert!(!base.matches_workspace_sources(&drifted));
}

#[tokio::test]
async fn parse_failures_leave_state_unpublished_and_retry_identical_sources() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(workspace_dir.path().join("lib.rs"), "pub fn async() {}\n").unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifacts, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);

    let first = indexer.index_workspace(&workspace, false).await.unwrap();
    assert_eq!(first.indexed_files, 0);
    assert_eq!(first.skipped_files, 1);
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_none()
    );

    let second = indexer.index_workspace(&workspace, false).await.unwrap();
    assert_eq!(second.unchanged_files, 0);
    assert_eq!(second.indexed_files, 0);
    assert_eq!(second.skipped_files, 1);
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_none()
    );
}

/// N-01: a content-level skip next to a clean source must still publish the source-state
/// marker after force reindex — withholding it false-stales monorepo health (PR-50).
#[tokio::test]
async fn partial_source_skip_still_publishes_marker_after_force_reindex() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(workspace_dir.path().join("lib.rs"), "pub fn clean() {}\n").unwrap();
    // Content triggers SecretsScanner; path deliberately avoids `*secret*` path filters so
    // the file is prepared then skipped at process time (parse_failures > 0).
    std::fs::write(
        workspace_dir.path().join("aws_key_fixture.rs"),
        r#"const AWS_KEY = "AKIAIOSFODNN7EXAMPLE";"#,
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifacts, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);

    let stats = indexer.index_workspace(&workspace, true).await.unwrap();
    assert_eq!(stats.indexed_files, 1);
    assert_eq!(stats.skipped_files, 1);
    let state = read_workspace_index_state(&indexer.artifact_root)
        .unwrap()
        .expect("marker must publish when at least one source indexed");
    assert_eq!(state.indexed_files, 2, "stamp covers prepared sources");
    assert!(state.semantic_graph_id.is_none());
}

/// On-point walk fix: a Rust helper outside every package (`scripts/`) is never walked, so it
/// is neither indexed nor counted as a policy skip; it used to be visited and then skipped.
#[tokio::test]
async fn cargo_unowned_rust_helper_outside_the_packages_is_never_walked() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        "[workspace]\nmembers=['crates/app']\nresolver='2'\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace_dir.path().join("crates/app/src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("crates/app/Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("crates/app/src/lib.rs"),
        "pub fn indexed() {}\n",
    )
    .unwrap();
    std::fs::create_dir(workspace_dir.path().join("scripts")).unwrap();
    std::fs::write(
        workspace_dir.path().join("scripts/helper.rs"),
        "pub fn cargo_unowned() {}\n",
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifacts, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);

    let stats = indexer.index_workspace(&workspace, true).await.unwrap();
    assert_eq!(stats.indexed_files, 1);
    assert_eq!(
        stats.skipped_files, 0,
        "`scripts/helper.rs` lies outside the package roots and is never walked"
    );
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_some()
    );
}

/// R8-01: a real processing failure next to a clean source must not publish Fresh. The
/// identical next run must process both files again instead of reusing the partial marker.
#[tokio::test]
async fn partial_hard_failure_withholds_marker_and_retries_identical_sources() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(workspace_dir.path().join("clean.rs"), "pub fn clean() {}\n").unwrap();
    std::fs::write(workspace_dir.path().join("bad.rs"), "pub fn async() {}\n").unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifacts, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);

    for attempt in 0..2 {
        let stats = indexer
            .index_workspace(&workspace, attempt == 0)
            .await
            .unwrap();
        assert_eq!(
            stats.unchanged_files, 0,
            "attempt {attempt} must not reuse partial state"
        );
        assert_eq!(stats.indexed_files, 1);
        assert_eq!(stats.skipped_files, 1);
        assert!(
            read_workspace_index_state(&indexer.artifact_root)
                .unwrap()
                .is_none(),
            "attempt {attempt} must not publish Fresh after a hard failure",
        );
    }
}

#[tokio::test]
async fn fresh_graph_supplies_chunk_identity_imports_and_calls() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        r#"
[package]
name = "graph_chunk_fixture"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("src/lib.rs"),
        r#"
use crate::support::callee as helper;
mod support { pub fn callee() {} }
/// Calls through an imported alias.
#[must_use]
pub fn caller() { helper(); }
"#,
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let store = GraphStoreRoot::new(artifact_root.clone())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    rmc_graph_build::build_and_persist(
        &workspace,
        &store,
        rmc_graph_build::BuildOptions {
            force_rebuild: true,
            ..rmc_graph_build::BuildOptions::legacy_cargo()
        },
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    let txn = snapshot.read_txn().unwrap();

    let tantivy_root = artifact_root
        .create_subroot(&ArtifactRel::new("bm25").unwrap())
        .unwrap()
        .handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), tantivy_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    let stats = indexer
        .index_workspace_with_snapshot(&workspace, Some(&snapshot), true)
        .await
        .unwrap();
    assert!(stats.indexed_files >= 1);
    let second = indexer
        .index_workspace_with_snapshot(&workspace, Some(&snapshot), false)
        .await
        .unwrap();
    assert!(second.unchanged_files >= 1);
    let state = read_workspace_index_state(&indexer.artifact_root)
        .unwrap()
        .unwrap();
    assert_eq!(
        state.semantic_graph_id.as_deref(),
        Some(snapshot.graph_id())
    );
    let search = indexer.create_bm25_search().unwrap();
    let chunk = search
        .search("caller", 5)
        .unwrap()
        .into_iter()
        .map(|(_, _, chunk)| chunk)
        .find(|chunk| chunk.context.symbol_name == "caller")
        .unwrap();
    assert_eq!(chunk.context.context_source, ChunkContextSource::Graph);
    assert_eq!(chunk.context.symbol_kind, "function");
    let semantic_node_id = chunk.context.semantic_node_id.as_deref().unwrap();
    let semantic_node = txn
        .nodes()
        .unwrap()
        .filter_map(|row| row.ok())
        .find(|(id, _)| id.to_hex() == semantic_node_id)
        .unwrap()
        .1;
    assert_eq!(semantic_node.kind, NodeKind::Item);
    assert_eq!(semantic_node.display_name, "caller");
    assert!(
        chunk
            .context
            .attributes
            .iter()
            .any(|attribute| attribute == "#[must_use]")
    );
    assert!(
        chunk
            .context
            .imports
            .iter()
            .any(|import| import.contains("helper") && import.contains("callee"))
    );
    assert!(
        chunk
            .context
            .outgoing_calls
            .iter()
            .any(|call| call.ends_with("::support::callee"))
    );
}

#[tokio::test]
async fn fresh_graph_uses_cargo_edition_for_graph_absent_rust_2015_source() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        r#"
[package]
name = "graph_orphan_2015_fixture"
version = "0.1.0"
edition = "2015"
"#,
    )
    .unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("src/lib.rs"),
        "pub fn reachable() {}\n",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("src/orphan.rs"),
        "pub fn async() {}\n",
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let store = GraphStoreRoot::new(artifact_root.clone())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    rmc_graph_build::build_and_persist(
        &workspace,
        &store,
        rmc_graph_build::BuildOptions {
            force_rebuild: true,
            ..rmc_graph_build::BuildOptions::legacy_cargo()
        },
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    assert!(
        snapshot
            .source_editions(Path::new("src/orphan.rs"))
            .is_none(),
        "the fixture must exercise a source absent from graph SourceFile facts",
    );

    let tantivy_root = artifact_root
        .create_subroot(&ArtifactRel::new("graph-orphan-2015-bm25").unwrap())
        .unwrap()
        .handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), tantivy_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    let stats = indexer
        .index_workspace_with_snapshot(&workspace, Some(&snapshot), true)
        .await
        .unwrap();
    assert_eq!(stats.skipped_files, 0);
    assert_eq!(stats.indexed_files, 2);

    let search = indexer.create_bm25_search().unwrap();
    let orphan = search
        .search("async", 10)
        .unwrap()
        .into_iter()
        .map(|(_, _, chunk)| chunk)
        .find(|chunk| chunk.context.symbol_name == "async")
        .unwrap();
    assert_eq!(
        orphan.context.context_source,
        ChunkContextSource::SyntaxOnly
    );
    assert!(orphan.context.semantic_node_id.is_none());
    let reachable = search
        .search("reachable", 10)
        .unwrap()
        .into_iter()
        .map(|(_, _, chunk)| chunk)
        .find(|chunk| chunk.context.symbol_name == "reachable")
        .unwrap();
    assert_eq!(reachable.context.context_source, ChunkContextSource::Graph);
    assert!(reachable.context.semantic_node_id.is_some());
}

#[tokio::test]
async fn stale_snapshot_falls_back_without_semantic_claims() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        r#"
[package]
name = "stale_chunk_fixture"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    let source = workspace_dir.path().join("src/lib.rs");
    std::fs::write(&source, "pub fn before() {}\n").unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let store = GraphStoreRoot::new(artifact_root.clone())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    rmc_graph_build::build_and_persist(
        &workspace,
        &store,
        rmc_graph_build::BuildOptions {
            force_rebuild: true,
            ..rmc_graph_build::BuildOptions::legacy_cargo()
        },
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    std::fs::write(&source, "pub fn after() {}\n").unwrap();

    let tantivy_root = artifact_root
        .create_subroot(&ArtifactRel::new("stale-bm25").unwrap())
        .unwrap()
        .handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), tantivy_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    indexer
        .index_workspace_with_snapshot(&workspace, Some(&snapshot), true)
        .await
        .unwrap();
    let search = indexer.create_bm25_search().unwrap();
    let chunk = search.search("after", 5).unwrap()[0].2.clone();
    assert_eq!(chunk.context.context_source, ChunkContextSource::SyntaxOnly);
    assert!(chunk.context.semantic_node_id.is_none());
    assert!(chunk.context.imports.is_empty());
    assert!(chunk.context.outgoing_calls.is_empty());
}

#[tokio::test]
async fn stale_snapshot_syntax_fallback_detects_rust_2015_grammar() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        r#"
[package]
name = "stale_2015_fixture"
version = "0.1.0"
edition = "2015"
"#,
    )
    .unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    let source = workspace_dir.path().join("src/lib.rs");
    std::fs::write(&source, "pub fn before() {}\n").unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let store = GraphStoreRoot::new(artifact_root.clone())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    rmc_graph_build::build_and_persist(
        &workspace,
        &store,
        rmc_graph_build::BuildOptions {
            force_rebuild: true,
            ..rmc_graph_build::BuildOptions::legacy_cargo()
        },
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    std::fs::write(&source, "pub fn async() {}\n").unwrap();

    let tantivy_root = artifact_root
        .create_subroot(&ArtifactRel::new("stale-2015-bm25").unwrap())
        .unwrap()
        .handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), tantivy_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    indexer
        .index_workspace_with_snapshot(&workspace, Some(&snapshot), true)
        .await
        .unwrap();
    let search = indexer.create_bm25_search().unwrap();
    let chunk = search.search("async", 5).unwrap()[0].2.clone();
    assert_eq!(chunk.context.symbol_name, "async");
    assert_eq!(chunk.context.context_source, ChunkContextSource::SyntaxOnly);
    assert!(chunk.context.semantic_node_id.is_none());
}

#[tokio::test]
async fn stale_snapshot_syntax_fallback_rejects_source_invalid_for_current_edition() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        r#"
[package]
name = "stale_2021_fixture"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    let source = workspace_dir.path().join("src/lib.rs");
    std::fs::write(&source, "pub fn before() {}\n").unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let store = GraphStoreRoot::new(artifact_root.clone())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    rmc_graph_build::build_and_persist(
        &workspace,
        &store,
        rmc_graph_build::BuildOptions {
            force_rebuild: true,
            ..rmc_graph_build::BuildOptions::legacy_cargo()
        },
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    std::fs::write(&source, "pub fn async() {}\n").unwrap();

    let tantivy_root = artifact_root
        .create_subroot(&ArtifactRel::new("stale-2021-bm25").unwrap())
        .unwrap()
        .handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), tantivy_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    let stats = indexer
        .index_workspace_with_snapshot(&workspace, Some(&snapshot), true)
        .await
        .unwrap();
    assert_eq!(stats.indexed_files, 0);
    assert_eq!(stats.skipped_files, 1);
}

#[tokio::test]
async fn syntax_only_state_is_invalidated_when_current_cargo_edition_changes() {
    let workspace_dir = tempfile::tempdir().unwrap();
    let manifest = workspace_dir.path().join("Cargo.toml");
    std::fs::write(
        &manifest,
        "[package]\nname='edition-state'\nversion='0.1.0'\nedition='2015'\n",
    )
    .unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("src/lib.rs"),
        "pub fn async() {}\n",
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifact_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    let first = indexer.index_workspace(&workspace, false).await.unwrap();
    assert_eq!(first.indexed_files, 1);

    std::fs::write(
        &manifest,
        "[package]\nname='edition-state'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    let second = indexer.index_workspace(&workspace, false).await.unwrap();
    assert_eq!(second.unchanged_files, 0);
    assert_eq!(second.indexed_files, 0);
    assert_eq!(second.skipped_files, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn source_aba_during_preparation_is_rejected_before_state_publication() {
    use std::cell::Cell;
    use std::rc::Rc;

    let workspace_dir = tempfile::tempdir().unwrap();
    let source = workspace_dir.path().join("lib.rs");
    let stable = "pub fn stable() {}\n";
    let captured = "pub fn captured() {}\n";
    std::fs::write(&source, stable).unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifact_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    let armed = Rc::new(Cell::new(true));
    let hook_armed = Rc::clone(&armed);
    let hook_source = source.clone();
    let _hook = install_index_test_hook(move |point| {
        if !hook_armed.get() {
            return Ok(());
        }
        match point {
            IndexTestHookPoint::BeforePrepare => {
                std::fs::write(&hook_source, captured).unwrap();
            }
            IndexTestHookPoint::AfterPrepare => {
                std::fs::write(&hook_source, stable).unwrap();
                hook_armed.set(false);
            }
            _ => {}
        }
        Ok(())
    });

    let error = indexer.index_workspace(&workspace, true).await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("workspace indexing inputs changed before source-state publication")
    );
    assert_eq!(std::fs::read_to_string(source).unwrap(), stable);
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_none()
    );
    assert!(
        indexer
            .create_bm25_search()
            .unwrap()
            .search("captured", 5)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn source_aba_cannot_reuse_an_unchanged_state_marker() {
    use std::cell::Cell;
    use std::rc::Rc;

    let workspace_dir = tempfile::tempdir().unwrap();
    let source = workspace_dir.path().join("lib.rs");
    let indexed = "pub fn indexed() {}\n";
    let current = "pub fn current() {}\n";
    std::fs::write(&source, indexed).unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifact_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    indexer.index_workspace(&workspace, true).await.unwrap();
    std::fs::write(&source, current).unwrap();

    let armed = Rc::new(Cell::new(true));
    let hook_armed = Rc::clone(&armed);
    let hook_source = source.clone();
    let _hook = install_index_test_hook(move |point| {
        if !hook_armed.get() {
            return Ok(());
        }
        match point {
            IndexTestHookPoint::BeforePrepare => {
                std::fs::write(&hook_source, indexed).unwrap();
            }
            IndexTestHookPoint::AfterPrepare => {
                std::fs::write(&hook_source, current).unwrap();
                hook_armed.set(false);
            }
            _ => {}
        }
        Ok(())
    });

    let error = indexer
        .index_workspace(&workspace, false)
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("workspace indexing inputs changed before unchanged-state reuse")
    );
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_none()
    );
    assert!(
        indexer
            .create_bm25_search()
            .unwrap()
            .search("indexed", 5)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cargo_edition_aba_is_rejected_before_state_publication() {
    use std::cell::Cell;
    use std::rc::Rc;

    let workspace_dir = tempfile::tempdir().unwrap();
    let manifest = workspace_dir.path().join("Cargo.toml");
    let stable_manifest = "[package]\nname='edition-aba'\nversion='0.1.0'\nedition='2021'\n";
    let captured_manifest = "[package]\nname='edition-aba'\nversion='0.1.0'\nedition='2015'\n";
    std::fs::write(&manifest, stable_manifest).unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("src/lib.rs"),
        "pub fn async() {}\n",
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifact_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    let armed = Rc::new(Cell::new(true));
    let hook_armed = Rc::clone(&armed);
    let hook_manifest = manifest.clone();
    let _hook = install_index_test_hook(move |point| {
        if !hook_armed.get() {
            return Ok(());
        }
        match point {
            IndexTestHookPoint::BeforeSyntaxEditionLoad => {
                std::fs::write(&hook_manifest, captured_manifest).unwrap();
            }
            IndexTestHookPoint::AfterSyntaxEditionLoad => {
                std::fs::write(&hook_manifest, stable_manifest).unwrap();
                hook_armed.set(false);
            }
            _ => {}
        }
        Ok(())
    });

    let error = indexer.index_workspace(&workspace, true).await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("workspace indexing inputs changed before source-state publication")
    );
    assert_eq!(std::fs::read_to_string(manifest).unwrap(), stable_manifest);
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn forced_reindex_failure_after_delete_cannot_leave_a_fresh_marker() {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace_dir.path().join("lib.rs"),
        "pub fn indexed_before_failure() {}\n",
    )
    .unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifact_root = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifact_root, None)
        .await
        .unwrap()
        .with_edition_source(EditionSource::CargoMetadata);
    indexer.index_workspace(&workspace, true).await.unwrap();
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_some()
    );

    let _hook = install_index_test_hook(|point| {
        if matches!(point, IndexTestHookPoint::AfterDeleteAllCommit) {
            anyhow::bail!("injected failure after committed index deletion");
        }
        Ok(())
    });
    let error = indexer.index_workspace(&workspace, true).await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("injected failure after committed index deletion"),
        "{error:#}",
    );
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_none()
    );
    assert!(
        indexer
            .create_bm25_search()
            .unwrap()
            .search("indexed_before_failure", 5)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn single_commit_rebuild_replaces_old_chunks_atomically() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-data");
    std::fs::create_dir_all(&base).unwrap();
    let workspace_dir = tempfile::Builder::new().tempdir_in(&base).unwrap();
    let artifact_dir = tempfile::Builder::new().tempdir_in(&base).unwrap();
    std::fs::write(
        workspace_dir.path().join("a.rs"),
        "pub fn stale_before_rebuild() {}\n",
    )
    .unwrap();
    std::fs::write(workspace_dir.path().join("b.rs"), "pub fn keep_b() {}\n").unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = ArtifactRoot::open(artifact_dir.path()).unwrap().handle();
    let mut indexer = UnifiedIndexer::for_bm25(Path::new("unused"), artifacts, None)
        .await
        .unwrap();

    let first = indexer.index_workspace(&workspace, true).await.unwrap();
    assert_eq!(first.indexed_files, 2);
    assert_eq!(indexer.tantivy.commit_count(), 1);

    std::fs::write(
        workspace_dir.path().join("a.rs"),
        "pub fn fresh_after_rebuild() {}\n",
    )
    .unwrap();
    std::fs::write(workspace_dir.path().join("c.rs"), "pub fn extra_c() {}\n").unwrap();
    indexer.tantivy.reset_commit_count();

    let second = indexer.index_workspace(&workspace, true).await.unwrap();
    assert_eq!(second.indexed_files, 3);
    assert_eq!(indexer.tantivy.commit_count(), 1);
    assert!(
        read_workspace_index_state(&indexer.artifact_root)
            .unwrap()
            .is_some()
    );
    let search = indexer.create_bm25_search().unwrap();
    assert!(search.search("stale_before_rebuild", 5).unwrap().is_empty());
    assert!(!search.search("fresh_after_rebuild", 5).unwrap().is_empty());
    assert!(!search.search("keep_b", 5).unwrap().is_empty());
    assert!(!search.search("extra_c", 5).unwrap().is_empty());
}
