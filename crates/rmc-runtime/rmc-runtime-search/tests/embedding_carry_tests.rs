// rmc-boundary: test-tooling
use super::*;
use crate::test_support::single_item_model;
use rmc_graph_model::{ItemKind, Node};
use rmc_graph_similarity::{EmbeddingCacheWrite, write_embedding_cache};
use rmc_graph_store::{open_current, persist_complete_synthetic_model, test_graph_store};

const VOYAGE: &str = "openrouter-voyage-code-4";

fn voyage_registry() -> (ProfileRegistry, EmbeddingBackend) {
    let mut profile = rmc_engine_embeddings::EmbeddingProfile::parse("local-gpu-small").unwrap();
    profile.name = std::sync::Arc::from(VOYAGE);
    profile.runtime = rmc_engine_embeddings::EmbeddingRuntime::OpenRouter;
    profile.model_id = std::sync::Arc::from("voyageai/voyage-code-4");
    profile.local_loader = None;
    let backend = EmbeddingBackend::from_profile(profile.clone());
    (
        ProfileRegistry::from_custom(vec![profile]).unwrap(),
        backend,
    )
}

/// A workspace and an artifact root below this repository's `target/`, never
/// the system temporary folder; both go when the guard drops.
fn roots() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/runtime-search-carry-tests");
    std::fs::create_dir_all(&base).expect("create the test base folder");
    let dir = tempfile::Builder::new()
        .prefix("carry-")
        .tempdir_in(&base)
        .expect("a fresh test folder");
    let workspace = dir.path().join("workspace");
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(
        workspace.join("src/lib.rs"),
        "pub fn answer() -> i32 { 42 }\n",
    )
    .unwrap();
    (dir, workspace, artifacts)
}

/// The one-item model of `crate::answer`, with a second item `crate::extra` when `extra` is set
/// (so the two snapshots have different graph ids while `answer` keeps its text).
fn model(workspace: &std::path::Path, extra: bool) -> rmc_graph_model::ExtractionModel {
    let answer = NodeId::from_components(&["workspace", "crate", "answer"]);
    let mut model = single_item_model(workspace, 29, answer, "answer");
    if extra {
        let module = NodeId::from_components(&["workspace", "crate", "module"]);
        let crate_id = NodeId::from_components(&["workspace", "crate"]);
        let id = NodeId::from_components(&["workspace", "crate", "extra"]);
        model.nodes.insert(
            id,
            Node {
                id,
                kind: NodeKind::Item,
                display_name: "extra".to_string(),
                qualified_name: "crate::extra".to_string(),
                crate_id: Some(crate_id),
                parent_id: Some(module),
                item_kind: Some(ItemKind::Function),
                file: Some("src/lib.rs".to_string()),
                span: Some((0, 29)),
                module_source_file: None,
                module_child_dir: None,
                visibility: Some("pub".to_string()),
                attributes: Vec::new(),
                crate_target_kind: None,
            },
        );
        model.contains.push((module, id));
    }
    model
}

#[test]
fn a_new_snapshot_gets_the_unchanged_vectors_with_no_provider_and_counts_the_missing() {
    let (_dir, workspace, artifacts) = roots();
    let store = test_graph_store(&artifacts, &workspace).unwrap();
    let fingerprint = rmc_graph_store::compute_fingerprint(&store.workspace()).unwrap();
    let (registry, backend) = voyage_registry();
    let version = backend.identity();

    // Snapshot A: `crate::answer` gets a vector, as an embedding warm-up stores it.
    persist_complete_synthetic_model(&store, &fingerprint, &model(&workspace, false)).unwrap();
    let first = open_current(&store).unwrap().expect("snapshot A");
    let answer = NodeId::from_components(&["workspace", "crate", "answer"]);
    let prepared = prepare_embeddings_for(&first, &[answer], &backend).unwrap();
    assert_eq!(
        prepared.pending.len(),
        2,
        "a new cache misses both body and summary units of the callable"
    );
    let writes: Vec<EmbeddingCacheWrite> = prepared
        .pending
        .iter()
        .map(|unit| EmbeddingCacheWrite {
            nid: unit.nid,
            unit_kind: unit.unit_kind,
            unit_ordinal: unit.unit_ordinal,
            split_part: unit.split_part,
            split_total: unit.split_total,
            truncated: unit.truncated,
            input_hash: unit.input_hash,
            vector: vec![0.25; backend.dim()],
        })
        .collect();
    write_embedding_cache(&first, &version, &writes).unwrap();
    assert_eq!(
        stored_embedder_versions(&first).unwrap(),
        BTreeSet::from([version.clone()])
    );
    let embedders = stored_embedder_versions(&first).unwrap();
    drop(first);

    // Snapshot B: a new graph id with an empty cache; `answer` kept its text, `extra` is new.
    persist_complete_synthetic_model(&store, &fingerprint, &model(&workspace, true)).unwrap();
    let second = open_current(&store).unwrap().expect("snapshot B");
    assert!(
        stored_embedder_versions(&second).unwrap().is_empty(),
        "a new graph id starts with an empty cache"
    );

    let reports = carry_embeddings_forward(&second, &embedders, &registry, &|| false);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let report = &reports[0];
    assert_eq!(report.embedding_profile.as_deref(), Some(VOYAGE));
    assert_eq!(report.total_units, 4, "{report:?}");
    assert_eq!(report.carried_over_units, 2, "{report:?}");
    assert_eq!(report.cached_units, 0, "{report:?}");
    assert_eq!(report.missing_units, 2, "{report:?}");
    assert_eq!(report.missing_items, 1, "{report:?}");

    // The carried vectors are in the new cache now: a second pass finds them
    // cached.
    let again = carry_embeddings_forward(&second, &embedders, &registry, &|| false);
    assert_eq!(again[0].cached_units, 2, "{again:?}");
    assert_eq!(again[0].carried_over_units, 0, "{again:?}");
    assert_eq!(again[0].missing_units, 2, "{again:?}");
}

#[test]
fn no_stored_embedder_or_a_cancel_carries_nothing() {
    let (_dir, workspace, artifacts) = roots();
    let store = test_graph_store(&artifacts, &workspace).unwrap();
    let fingerprint = rmc_graph_store::compute_fingerprint(&store.workspace()).unwrap();
    persist_complete_synthetic_model(&store, &fingerprint, &model(&workspace, false)).unwrap();
    let snapshot = open_current(&store).unwrap().expect("snapshot");
    let reg = ProfileRegistry::default();
    assert!(carry_embeddings_forward(&snapshot, &BTreeSet::new(), &reg, &|| false).is_empty());
    let version = voyage_registry().1.identity();
    assert!(
        carry_embeddings_forward(&snapshot, &BTreeSet::from([version]), &reg, &|| true).is_empty(),
        "a cancelled carry stops before the first embedder"
    );
    let bogus = BTreeSet::from(["not-an-identity".to_string()]);
    assert!(
        carry_embeddings_forward(&snapshot, &bogus, &reg, &|| false).is_empty(),
        "an unknown identity is skipped"
    );
}
